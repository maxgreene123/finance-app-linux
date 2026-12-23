//! Encrypted `.finbak` backups of all data, optionally with the SimpleFIN key.
//! Layout: `FINBAK1\0` | salt (16) | nonce (24) | ciphertext. Argon2id key,
//! XChaCha20-Poly1305 seal: a wrong passphrase or damaged file fails cleanly.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use argon2::Argon2;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::model::count;
use crate::{db, secrets};

const MAGIC: &[u8; 8] = b"FINBAK1\0";
pub const EXTENSION: &str = "finbak";
pub const MIN_PASSPHRASE: usize = 8;

#[derive(Serialize, Deserialize)]
struct Payload {
    version: u32,
    created: String,
    simplefin_access_url: Option<String>,
    /// Whole database from `VACUUM INTO`, base64.
    database: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub accounts: i64,
    pub transactions: i64,
    pub rules: i64,
    pub includes_connection: bool,
    /// Why the imported SimpleFIN connection is not in the keyring.
    pub connection_problem: Option<String>,
}

impl Summary {
    pub fn describe(&self) -> String {
        format!(
            "{}, {}, {}{}",
            count(self.accounts, "account"),
            count(self.transactions, "transaction"),
            count(self.rules, "rule"),
            if self.includes_connection {
                ", SimpleFIN connection"
            } else {
                ""
            }
        )
    }
}

fn counts(conn: &Connection, includes_connection: bool) -> Result<Summary> {
    let n = |table: &str| -> Result<i64> {
        Ok(conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
    };
    Ok(Summary {
        accounts: n("accounts")?,
        transactions: n("transactions")?,
        rules: n("rules")?,
        includes_connection,
        connection_problem: None,
    })
}

fn check_passphrase(p: &str) -> Result<()> {
    if p.chars().count() < MIN_PASSPHRASE {
        bail!("use a passphrase of at least {MIN_PASSPHRASE} characters");
    }
    Ok(())
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<Key> {
    let mut key = [0u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow::anyhow!("deriving key: {e}"))?;
    Ok(*Key::from_slice(&key))
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("system random source: {e}"))?;
    Ok(buf)
}

/// An empty file that only this user can read, deleted when dropped.
fn private_file(dir: &Path) -> Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix(".backup-")
        .suffix(".db")
        .tempfile_in(dir)
        .with_context(|| format!("writing to {}", dir.display()))
}

/// The whole database in a private file. SQLite would make it readable by others.
fn snapshot(conn: &Connection, dir: &Path) -> Result<NamedTempFile> {
    let file = private_file(dir)?;
    conn.execute("VACUUM INTO ?1", [file.path().to_string_lossy().as_ref()])?;
    Ok(file)
}

pub fn encrypt(plaintext: &[u8], passphrase: &str) -> Result<Vec<u8>> {
    let salt = random::<16>()?;
    let nonce = random::<24>()?;
    let cipher = XChaCha20Poly1305::new(&derive_key(passphrase, &salt)?);
    let sealed = cipher
        .encrypt(XNonce::from_slice(&nonce), plaintext)
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;
    let mut out = Vec::with_capacity(MAGIC.len() + salt.len() + nonce.len() + sealed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

pub fn decrypt(file: &[u8], passphrase: &str) -> Result<Vec<u8>> {
    let header = MAGIC.len() + 16 + 24;
    if file.len() <= header || &file[..MAGIC.len()] != MAGIC {
        bail!("this is not a Finance backup file");
    }
    let salt = &file[MAGIC.len()..MAGIC.len() + 16];
    let nonce = &file[MAGIC.len() + 16..header];
    let cipher = XChaCha20Poly1305::new(&derive_key(passphrase, salt)?);
    cipher
        .decrypt(XNonce::from_slice(nonce), &file[header..])
        .map_err(|_| anyhow::anyhow!("wrong passphrase, or the backup file is damaged"))
}

pub fn export(
    conn: &Connection,
    scratch_dir: &Path,
    out: &Path,
    passphrase: &str,
    include_connection: bool,
) -> Result<Summary> {
    check_passphrase(passphrase)?;
    std::fs::create_dir_all(scratch_dir)?;
    let bytes = {
        let copy = snapshot(conn, scratch_dir).context("snapshotting the database")?;
        std::fs::read(copy.path())?
    };
    let access = if include_connection {
        secrets::get(secrets::SIMPLEFIN_ACCESS_URL)?
    } else {
        None
    };
    let summary = counts(conn, access.is_some())?;
    let payload = Payload {
        version: 1,
        created: Utc::now().to_rfc3339(),
        simplefin_access_url: access,
        database: base64::engine::general_purpose::STANDARD.encode(bytes),
    };
    let sealed = encrypt(&serde_json::to_vec(&payload)?, passphrase)?;
    write_whole(out, &sealed).with_context(|| format!("writing {}", out.display()))?;
    Ok(summary)
}

/// Through a temporary file, so a full disk does not cost an older backup under
/// the same name.
fn write_whole(out: &Path, data: &[u8]) -> Result<()> {
    // Replaces the file a link points to, not the link.
    let target = out.canonicalize().unwrap_or(out.to_path_buf());
    let dir = target.parent().filter(|p| !p.as_os_str().is_empty());
    // `fs::write` below makes the file when the link points to one that is not there.
    if !target.is_symlink()
        && let Ok(mut file) = private_file(dir.unwrap_or(Path::new(".")))
    {
        file.write_all(data)?;
        if file.persist(&target).is_ok() {
            return Ok(());
        }
    }
    // The folder may allow this one file only.
    std::fs::write(out, data)?;
    restrict_permissions(out);
    Ok(())
}

/// Replaces all data with the backup. Current data is saved first to
/// `backups/before-import-<time>.db`; returns that path.
pub fn import(
    conn: &mut Connection,
    data_dir: &Path,
    file: &Path,
    passphrase: &str,
) -> Result<(Summary, PathBuf)> {
    let sealed = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let payload: Payload = serde_json::from_slice(&decrypt(&sealed, passphrase)?)
        .context("backup contents are unreadable")?;
    if payload.version != 1 {
        bail!("this backup was made by a newer version of Finance; update this copy first");
    }
    let database = base64::engine::general_purpose::STANDARD
        .decode(payload.database)
        .context("backup database is damaged")?;

    std::fs::create_dir_all(data_dir)?;
    let mut incoming = private_file(data_dir)?;
    incoming.write_all(&database)?;
    // Validate, and update to this version, before touching anything.
    let mut summary = {
        let probe = Connection::open(incoming.path()).context("backup database is damaged")?;
        let version: i64 = probe.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version as usize > db::MIGRATIONS.len() {
            bail!("this backup was made by a newer version of Finance; update this copy first");
        }
        counts(&probe, false).context("backup database is missing tables")?;
        db::migrate(&probe).context("backup database is damaged")?;
        counts(&probe, false)?
    };
    let backups = data_dir.join("backups");
    std::fs::create_dir_all(&backups)?;
    let safety = backups.join(format!(
        "before-import-{}.db",
        Utc::now().format("%Y%m%d-%H%M%S")
    ));
    snapshot(conn, &backups)
        .and_then(|copy| Ok(copy.persist_noclobber(&safety)?))
        .context("saving a copy of the current data")?;

    conn.restore(
        rusqlite::MAIN_DB,
        incoming.path(),
        None::<fn(rusqlite::backup::Progress)>,
    )
    .context("restoring the backup")?;
    // The data is already replaced, so a keyring failure must not report a failed import.
    if let Some(access) = payload.simplefin_access_url.as_deref() {
        match secrets::set(secrets::SIMPLEFIN_ACCESS_URL, access) {
            Ok(()) => summary.includes_connection = true,
            Err(e) => {
                summary.connection_problem = Some(format!(
                    "The bank connection in the backup was not saved. \
                     Unlock the system keyring, then import the backup again: {e:#}"
                ));
            }
        }
    }
    Ok((summary, safety))
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CategorySource;

    #[test]
    fn summaries_count_right() {
        let mut summary = Summary {
            accounts: 1,
            transactions: 1,
            rules: 0,
            includes_connection: false,
            connection_problem: None,
        };
        assert_eq!(summary.describe(), "1 account, 1 transaction, 0 rules");
        (summary.accounts, summary.rules) = (2, 1);
        summary.includes_connection = true;
        assert_eq!(
            summary.describe(),
            "2 accounts, 1 transaction, 1 rule, SimpleFIN connection"
        );
    }

    #[test]
    fn encryption_round_trips_and_rejects_wrong_passphrase() {
        let sealed = encrypt(b"hello finance", "correct horse").unwrap();
        assert_eq!(decrypt(&sealed, "correct horse").unwrap(), b"hello finance");
        assert!(
            decrypt(&sealed, "wrong horse!")
                .unwrap_err()
                .to_string()
                .contains("wrong passphrase")
        );
        let mut damaged = sealed.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(decrypt(&damaged, "correct horse").is_err());
        assert!(decrypt(b"not a backup", "correct horse").is_err());
    }

    #[test]
    fn export_then_import_replaces_data_and_keeps_safety_copy() {
        let dir = std::env::temp_dir().join(format!("finance-backup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (src_dir, dst_dir) = (dir.join("mac"), dir.join("linux"));

        // "Mac": one account, a hand-categorized transaction, and a rule.
        let src = db::open(&db::db_path(&src_dir)).unwrap();
        db::upsert_account(&src, &db::sample_account("a1", "depository", 1000)).unwrap();
        db::upsert_txn(
            &src,
            &db::sample_txn("t1", "a1", "2026-11-01", "JIMBOS", -1200),
        )
        .unwrap();
        let dining = db::category_id(&src, "Dining").unwrap();
        db::set_txn_category(&src, "t1", dining, CategorySource::User).unwrap();
        db::add_category(&src, "Climbing", crate::model::CategoryKind::Expense).unwrap();
        let file = dir.join("move.finbak");
        assert!(export(&src, &src_dir, &file, "short", false).is_err());
        let exported = export(&src, &src_dir, &file, "long enough pass", false).unwrap();
        assert_eq!((exported.accounts, exported.transactions), (1, 1));

        // "Linux": existing unrelated data gets replaced.
        let mut dst = db::open(&db::db_path(&dst_dir)).unwrap();
        db::upsert_account(&dst, &db::sample_account("other", "credit", -5)).unwrap();
        assert!(import(&mut dst, &dst_dir, &file, "not the pass").is_err());
        assert!(
            db::account(&dst, "other").unwrap().is_some(),
            "failed import must not change data"
        );

        let (restored, safety) = import(&mut dst, &dst_dir, &file, "long enough pass").unwrap();
        assert_eq!((restored.accounts, restored.transactions), (1, 1));
        assert!(db::account(&dst, "other").unwrap().is_none());
        let t = db::txn(&dst, "t1").unwrap().unwrap();
        assert_eq!(
            (t.category_id, t.category_source),
            (dining, CategorySource::User)
        );
        assert!(db::category_id(&dst, "Climbing").unwrap().is_some());

        let old = Connection::open(&safety).unwrap();
        assert!(db::account(&old, "other").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn copies_of_the_database_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let conn = db::open(&db::db_path(dir.path())).unwrap();
        let copy = snapshot(&conn, dir.path()).unwrap();
        let mode = copy.as_file().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(counts(&Connection::open(copy.path()).unwrap(), false).is_ok());
        let path = copy.path().to_path_buf();
        drop(copy);
        assert!(!path.exists());
    }

    #[test]
    fn export_replaces_an_older_backup_whole() {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open(&db::db_path(dir.path())).unwrap();
        let file = dir.path().join("move.finbak");
        export(&conn, dir.path(), &file, "long enough pass", false).unwrap();
        // Another name for the first backup, which writing into the file would change.
        let first = dir.path().join("first");
        std::fs::hard_link(&file, &first).unwrap();
        let before = std::fs::read(&first).unwrap();
        export(&conn, dir.path(), &file, "long enough pass", false).unwrap();
        assert!(std::fs::read(&first).unwrap() == before);
        assert!(std::fs::read(&file).unwrap() != before);
    }

    #[cfg(unix)]
    #[test]
    fn export_follows_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open(&db::db_path(dir.path())).unwrap();
        let disk = dir.path().join("usb");
        std::fs::create_dir(&disk).unwrap();
        let (real, link) = (disk.join("finance.finbak"), dir.path().join("link.finbak"));
        std::fs::write(&real, b"older backup").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let export = || export(&conn, dir.path(), &link, "long enough pass", false);
        export().unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_ne!(std::fs::read(&real).unwrap(), b"older backup");
        // To a file that is not there yet.
        std::fs::remove_file(&real).unwrap();
        export().unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert!(real.exists());
        // To a disk that is not there.
        std::fs::remove_dir_all(&disk).unwrap();
        assert!(export().is_err());
        assert!(link.symlink_metadata().unwrap().is_symlink());
    }

    #[test]
    fn backup_that_cannot_be_updated_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = db::open(&db::db_path(dir.path())).unwrap();
        db::upsert_account(&conn, &db::sample_account("mine", "credit", -5)).unwrap();
        // Says it is from an older version, but already has the tables of this one.
        let odd = db::open_in_memory().unwrap();
        odd.pragma_update(None, "user_version", 0).unwrap();
        let file = dir.path().join("odd.finbak");
        export(&odd, dir.path(), &file, "long enough pass", false).unwrap();
        assert!(import(&mut conn, dir.path(), &file, "long enough pass").is_err());
        assert!(db::account(&conn, "mine").unwrap().is_some());
    }
}
