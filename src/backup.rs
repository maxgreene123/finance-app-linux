//! Encrypted `.finbak` backups of all data, optionally with the SimpleFIN key.
//! Layout: `FINBAK1\0` | salt (16) | nonce (24) | ciphertext. Argon2id key,
//! XChaCha20-Poly1305 seal: a wrong passphrase or damaged file fails cleanly.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use argon2::Argon2;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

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
}

impl Summary {
    pub fn describe(&self) -> String {
        format!(
            "{} accounts, {} transactions, {} rules{}",
            self.accounts,
            self.transactions,
            self.rules,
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

fn temp_path(dir: &Path, label: &str) -> PathBuf {
    let n: u64 = u64::from_le_bytes(random::<8>().unwrap_or_default());
    dir.join(format!(".{label}-{n:016x}.db"))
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
    let snapshot = temp_path(scratch_dir, "export");
    conn.execute("VACUUM INTO ?1", [snapshot.to_string_lossy().as_ref()])
        .context("snapshotting the database")?;
    let bytes = std::fs::read(&snapshot);
    let _ = std::fs::remove_file(&snapshot);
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
        database: base64::engine::general_purpose::STANDARD.encode(bytes?),
    };
    let sealed = encrypt(&serde_json::to_vec(&payload)?, passphrase)?;
    std::fs::write(out, sealed).with_context(|| format!("writing {}", out.display()))?;
    restrict_permissions(out);
    Ok(summary)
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
    let incoming = temp_path(data_dir, "import");
    std::fs::write(&incoming, &database)?;
    let result = (|| -> Result<(Summary, PathBuf)> {
        // Validate before touching anything.
        {
            let probe = Connection::open(&incoming).context("backup database is damaged")?;
            let version: i64 = probe.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if version as usize > db::MIGRATIONS.len() {
                bail!("this backup was made by a newer version of Finance; update this copy first");
            }
            counts(&probe, false).context("backup database is missing tables")?;
        }
        let backups = data_dir.join("backups");
        std::fs::create_dir_all(&backups)?;
        let safety = backups.join(format!(
            "before-import-{}.db",
            Utc::now().format("%Y%m%d-%H%M%S")
        ));
        conn.execute("VACUUM INTO ?1", [safety.to_string_lossy().as_ref()])
            .context("saving a copy of the current data")?;
        restrict_permissions(&safety);

        conn.restore(
            rusqlite::MAIN_DB,
            &incoming,
            None::<fn(rusqlite::backup::Progress)>,
        )
        .context("restoring the backup")?;
        db::migrate(conn)?;
        // The data is already replaced, so a keyring failure must not report a failed import.
        let connected = payload
            .simplefin_access_url
            .as_deref()
            .is_some_and(|access| secrets::set(secrets::SIMPLEFIN_ACCESS_URL, access).is_ok());
        Ok((counts(conn, connected)?, safety))
    })();
    let _ = std::fs::remove_file(&incoming);
    result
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
}
