//! SQLite storage. Every thread opens its own connection; WAL mode lets the
//! sync thread write while the UI thread reads.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::model::*;

pub const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_init.sql")];

pub const DEFAULT_CATEGORIES: &[(&str, CategoryKind)] = &[
    ("Income", CategoryKind::Income),
    ("Transfers", CategoryKind::Transfer),
    ("Groceries", CategoryKind::Expense),
    ("Dining", CategoryKind::Expense),
    ("Gas", CategoryKind::Expense),
    ("Auto & Transport", CategoryKind::Expense),
    ("Shopping", CategoryKind::Expense),
    ("Subscriptions", CategoryKind::Expense),
    ("Utilities", CategoryKind::Expense),
    ("Rent & Mortgage", CategoryKind::Expense),
    ("Insurance", CategoryKind::Expense),
    ("Healthcare", CategoryKind::Expense),
    ("Entertainment", CategoryKind::Expense),
    ("Travel", CategoryKind::Expense),
    ("Personal Care", CategoryKind::Expense),
    ("Education", CategoryKind::Expense),
    ("Gifts & Donations", CategoryKind::Expense),
    ("Fees & Interest", CategoryKind::Expense),
    ("Home", CategoryKind::Expense),
    ("Pets", CategoryKind::Expense),
    ("Taxes", CategoryKind::Expense),
    ("Cash & ATM", CategoryKind::Expense),
    ("Other", CategoryKind::Expense),
];

/// `FINANCE_DATA_DIR`, else `$XDG_CONFIG_HOME/finance-app` (`~/.config/finance-app`).
pub fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = custom_data_dir() {
        return Ok(dir);
    }
    let config = folder(std::env::var_os("XDG_CONFIG_HOME"))
        .or_else(|| directories::BaseDirs::new().map(|b| b.home_dir().join(".config")))
        .context("could not find your home folder")?;
    Ok(config.join("finance-app"))
}

fn custom_data_dir() -> Option<PathBuf> {
    folder(std::env::var_os("FINANCE_DATA_DIR"))
}

/// The folder a variable names. Empty counts as unset.
fn folder(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Data folder before 0.1.
fn legacy_data_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "finance").map(|d| d.data_dir().to_path_buf())
}

/// Copies a pre-0.1 database into an empty `dir` (snapshot, WAL included).
/// Leaves the original. Returns the old folder if copied.
pub fn adopt_legacy_data(dir: &Path) -> Result<Option<PathBuf>> {
    if custom_data_dir().is_some() || db_path(dir).exists() {
        return Ok(None);
    }
    let Some(old_dir) = legacy_data_dir().filter(|d| d != dir) else {
        return Ok(None);
    };
    let old = db_path(&old_dir);
    if !old.exists() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir)?;
    let src = Connection::open(&old).with_context(|| format!("opening {}", old.display()))?;
    src.execute("VACUUM INTO ?1", [db_path(dir).to_string_lossy().as_ref()])
        .with_context(|| format!("copying data to {}", dir.display()))?;
    restrict_permissions(&db_path(dir));
    Ok(Some(old_dir))
}

pub fn db_path(dir: &Path) -> PathBuf {
    dir.join("finance.db")
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Before opening too: SQLite opens a read-only file without an error, then can't save.
    restrict_permissions(path);
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    restrict_permissions(path);
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    configure(&conn)?;
    migrate(&conn)?;
    Ok(conn)
}

fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(())
}

/// Makes the open database like new and deletes the backups. The file stays: another open
/// copy of the app would go on writing to a deleted one, and lose it all.
pub fn reset(conn: &mut Connection, dir: &Path, include_legacy: bool) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let blank = tempfile::NamedTempFile::new_in(dir)?;
    migrate(&Connection::open(blank.path())?)?;
    conn.restore(
        rusqlite::MAIN_DB,
        blank.path(),
        None::<fn(rusqlite::backup::Progress)>,
    )
    .context("emptying the database")?;
    // Leaves nothing of the old data in the files. Another copy can be reading them.
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
    wipe(dir, include_legacy, true)?;
    Ok(())
}

/// Deletes the database, its WAL/SHM files, and `backups/` in `dir` (and the
/// pre-0.1 folder with `include_legacy`). Other files stay. Close connections
/// first. Returns what was removed.
pub fn wipe_files(dir: &Path, include_legacy: bool) -> Result<Vec<PathBuf>> {
    wipe(dir, include_legacy, false)
}

fn wipe(dir: &Path, include_legacy: bool, keep_database: bool) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![dir.to_path_buf()];
    if include_legacy
        && custom_data_dir().is_none()
        && let Some(old) = legacy_data_dir().filter(|d| d != dir)
    {
        dirs.push(old);
    }
    let mut removed = Vec::new();
    for d in &dirs {
        for name in ["finance.db", "finance.db-wal", "finance.db-shm"] {
            let p = d.join(name);
            if p.exists() && !(keep_database && d == dir) {
                std::fs::remove_file(&p).with_context(|| format!("deleting {}", p.display()))?;
                removed.push(p);
            }
        }
        let backups = d.join("backups");
        if backups.is_dir() {
            std::fs::remove_dir_all(&backups)
                .with_context(|| format!("deleting {}", backups.display()))?;
            removed.push(backups);
        }
    }
    // Drop the old folder entirely once nothing else is in it.
    if let Some(old) = dirs.get(1) {
        let _ = std::fs::remove_dir(old);
    }
    Ok(removed)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

pub fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        tx.commit()?;
    }
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM categories", [], |r| r.get(0))?;
    if count == 0 {
        for (name, kind) in DEFAULT_CATEGORIES {
            conn.execute(
                "INSERT INTO categories (name, kind) VALUES (?1, ?2)",
                params![name, kind.as_str()],
            )?;
        }
    }
    release_cleared_choices(conn)
}

/// "Uncategorized" picked by hand used to block the rules on this computer only: the other
/// devices never saw that choice and categorized the row. Such rows go back to automatic,
/// so every device shows the same. Looks before writing, since every open runs this and a
/// write would wait for a running sync.
fn release_cleared_choices(conn: &Connection) -> Result<()> {
    const CLEARED: &str = "category_id IS NULL AND category_source = 'user'";
    let found: bool = conn.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM transactions WHERE {CLEARED})"),
        [],
        |r| r.get(0),
    )?;
    if found {
        conn.execute(
            &format!("UPDATE transactions SET category_source = 'none' WHERE {CLEARED}"),
            [],
        )?;
        crate::categorize::apply_all(conn)?;
    }
    Ok(())
}

pub fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()?)
}

pub fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn categories(conn: &Connection) -> Result<Vec<Category>> {
    let mut stmt = conn.prepare("SELECT id, name, kind FROM categories ORDER BY name")?;
    let rows = stmt.query_map([], |r| {
        Ok(Category {
            id: r.get(0)?,
            name: r.get(1)?,
            kind: CategoryKind::parse(&r.get::<_, String>(2)?),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn category_id(conn: &Connection, name: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT id FROM categories WHERE name = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?)
}

pub fn add_category(conn: &Connection, name: &str, kind: CategoryKind) -> Result<i64> {
    conn.execute(
        "INSERT INTO categories (name, kind) VALUES (?1, ?2)",
        params![name.trim(), kind.as_str()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// `add_category` for a name someone typed. Sync adds names as the other devices wrote
/// them, which can differ only in case.
pub fn create_category(conn: &Connection, name: &str, kind: CategoryKind) -> Result<i64> {
    check_category_name(conn, name, None)?;
    add_category(conn, name, kind)
}

/// Fails if a category other than `except` has this name, ignoring case.
fn check_category_name(conn: &Connection, name: &str, except: Option<i64>) -> Result<()> {
    let wanted = name.trim().to_lowercase();
    if wanted.is_empty() {
        bail!("Enter a category name first.");
    }
    if let Some(taken) = categories(conn)?
        .iter()
        .find(|c| Some(c.id) != except && c.name.to_lowercase() == wanted)
    {
        bail!("There is already a category named \"{}\".", taken.name);
    }
    Ok(())
}

/// JSON in `meta`: name → kind of custom categories that were deleted or renamed.
const META_DELETED_KINDS: &str = "deleted_kinds";

fn deleted_kinds(conn: &Connection) -> Result<BTreeMap<String, String>> {
    Ok(meta_get(conn, META_DELETED_KINDS)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

/// Call before deleting or renaming a category. Another device can still pick it, and only its name
/// comes with that choice; as another kind, the totals here would differ from there.
pub fn remember_kind(conn: &Connection, name: &str) -> Result<()> {
    if let Some(category) = categories(conn)?.into_iter().find(|c| c.name == name) {
        let mut kinds = deleted_kinds(conn)?;
        kinds.insert(category.name, category.kind.as_str().to_string());
        meta_set(conn, META_DELETED_KINDS, &serde_json::to_string(&kinds)?)?;
    }
    Ok(())
}

/// The kind for a category another device uses that isn't here: a renamed built-in or a
/// deleted one keeps its own.
pub fn missing_kind(conn: &Connection, name: &str) -> Result<CategoryKind> {
    if let Some((_, kind)) = DEFAULT_CATEGORIES.iter().find(|(n, _)| *n == name) {
        return Ok(*kind);
    }
    let kinds = deleted_kinds(conn)?;
    Ok(kinds
        .get(name)
        .map_or(CategoryKind::Expense, |kind| CategoryKind::parse(kind)))
}

/// The built-in rules find these by name, so they can't be renamed or deleted.
pub fn is_built_in_category(name: &str) -> bool {
    DEFAULT_CATEGORIES.iter().any(|(n, _)| *n == name)
}

/// Refuses built-in categories.
pub fn rename_category(conn: &Connection, id: i64, name: &str) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let old: String = tx.query_row("SELECT name FROM categories WHERE id = ?1", [id], |r| {
        r.get(0)
    })?;
    if is_built_in_category(&old) {
        bail!("\"{old}\" is a built-in category and can't be renamed. Add a new category instead.");
    }
    check_category_name(&tx, name, Some(id))?;
    remember_kind(&tx, &old)?;
    let name = name.trim();
    tx.execute(
        "UPDATE categories SET name = ?1 WHERE id = ?2",
        params![name, id],
    )?;
    let mut icons = crate::cloud_sync::category_icons(&tx)?;
    if let Some(symbol) = icons.remove(&old) {
        icons.insert(name.to_string(), symbol);
        crate::cloud_sync::set_category_icons(&tx, &icons)?;
    }
    tx.commit()?;
    Ok(())
}

pub fn upsert_item(
    conn: &Connection,
    item_id: &str,
    institution_id: Option<&str>,
    name: &str,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO items (item_id, institution_id, institution_name) VALUES (?1, ?2, ?3)
         ON CONFLICT(item_id) DO UPDATE SET institution_id = excluded.institution_id,
                                            institution_name = excluded.institution_name",
    )?
    .execute(params![item_id, institution_id, name])?;
    Ok(())
}

pub fn items(conn: &Connection) -> Result<Vec<Item>> {
    let mut stmt = conn.prepare(
        "SELECT item_id, institution_name, last_sync, status, error FROM items ORDER BY institution_name",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Item {
            item_id: r.get(0)?,
            institution_name: r.get(1)?,
            last_sync: r.get(2)?,
            status: r.get(3)?,
            error: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn upsert_account(conn: &Connection, a: &Account) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO accounts (id, item_id, institution, name, mask, type, balance_cents,
                               available_cents, currency, hidden, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET item_id = excluded.item_id, institution = excluded.institution,
             name = excluded.name, mask = excluded.mask, type = excluded.type,
             balance_cents = excluded.balance_cents, available_cents = excluded.available_cents,
             currency = excluded.currency, updated_at = excluded.updated_at",
    )?
    .execute(params![
        a.id, a.item_id, a.institution, a.name, a.mask, a.kind, a.balance_cents,
        a.available_cents, a.currency, a.hidden, a.updated_at
    ])?;
    Ok(())
}

fn account_from_row(r: &Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get(0)?,
        item_id: r.get(1)?,
        institution: r.get(2)?,
        name: r.get(3)?,
        mask: r.get(4)?,
        kind: r.get(5)?,
        balance_cents: r.get(6)?,
        available_cents: r.get(7)?,
        currency: r.get(8)?,
        hidden: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

const ACCOUNT_COLS: &str = "id, item_id, institution, name, mask, type, balance_cents,
                            available_cents, currency, hidden, updated_at";

pub fn accounts(conn: &Connection) -> Result<Vec<Account>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {ACCOUNT_COLS} FROM accounts ORDER BY institution, item_id, type, name"
    ))?;
    let rows = stmt.query_map([], account_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn account(conn: &Connection, id: &str) -> Result<Option<Account>> {
    Ok(conn
        .query_row(
            &format!("SELECT {ACCOUNT_COLS} FROM accounts WHERE id = ?1"),
            [id],
            account_from_row,
        )
        .optional()?)
}

pub fn set_account_hidden(conn: &Connection, id: &str, hidden: bool) -> Result<()> {
    conn.execute(
        "UPDATE accounts SET hidden = ?2 WHERE id = ?1",
        params![id, hidden],
    )?;
    Ok(())
}

pub fn snapshot_balance(
    conn: &Connection,
    account_id: &str,
    date: NaiveDate,
    balance: Cents,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO balance_history (account_id, date, balance_cents) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, date) DO UPDATE SET balance_cents = excluded.balance_cents",
    )?
    .execute(params![account_id, date.to_string(), balance])?;
    Ok(())
}

/// Every recorded balance, oldest first.
pub fn balance_history(conn: &Connection) -> Result<Vec<BalancePoint>> {
    let mut stmt =
        conn.prepare("SELECT account_id, date, balance_cents FROM balance_history ORDER BY date")?;
    let rows = stmt.query_map([], |r| {
        let date: String = r.get(1)?;
        Ok(BalancePoint {
            account_id: r.get(0)?,
            date: NaiveDate::parse_from_str(&date, "%Y-%m-%d").unwrap_or_default(),
            cents: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Net worth of visible accounts.
pub fn net_worth(conn: &Connection) -> Result<Cents> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(balance_cents), 0) FROM accounts WHERE hidden = 0",
        [],
        |r| r.get(0),
    )?)
}

const TXN_COLS: &str =
    "t.id, t.account_id, t.date, t.name, t.merchant_name, t.amount_cents, t.pending,
                        t.category_id, t.category_source, t.is_transfer, t.notes, t.source";
const TXN_COL_COUNT: usize = 12;

fn txn_from_row(r: &Row) -> rusqlite::Result<Txn> {
    let date: String = r.get(2)?;
    Ok(Txn {
        id: r.get(0)?,
        account_id: r.get(1)?,
        date: NaiveDate::parse_from_str(&date, "%Y-%m-%d").unwrap_or_default(),
        name: r.get(3)?,
        merchant_name: r.get(4)?,
        amount_cents: r.get(5)?,
        pending: r.get(6)?,
        category_id: r.get(7)?,
        category_source: CategorySource::parse(&r.get::<_, String>(8)?),
        is_transfer: r.get(9)?,
        notes: r.get(10)?,
        source: r.get(11)?,
    })
}

/// Inserts or updates from a data source; an update keeps category and notes.
pub fn upsert_txn(conn: &Connection, t: &Txn) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO transactions (id, account_id, date, name, merchant_name, amount_cents, pending,
                                   category_id, category_source, is_transfer, notes, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET account_id = excluded.account_id, date = excluded.date,
             name = excluded.name, merchant_name = excluded.merchant_name,
             amount_cents = excluded.amount_cents, pending = excluded.pending",
    )?
    .execute(params![
        t.id,
        t.account_id,
        t.date.to_string(),
        t.name,
        t.merchant_name,
        t.amount_cents,
        t.pending,
        t.category_id,
        t.category_source.as_str(),
        t.is_transfer,
        t.notes,
        t.source
    ])?;
    Ok(())
}

pub fn txn(conn: &Connection, id: &str) -> Result<Option<Txn>> {
    Ok(conn
        .prepare_cached(&format!(
            "SELECT {TXN_COLS} FROM transactions t WHERE t.id = ?1"
        ))?
        .query_row([id], txn_from_row)
        .optional()?)
}

pub fn delete_txn(conn: &Connection, id: &str) -> Result<()> {
    conn.prepare_cached("DELETE FROM transactions WHERE id = ?1")?
        .execute([id])?;
    Ok(())
}

pub fn all_txns(conn: &Connection) -> Result<Vec<Txn>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TXN_COLS} FROM transactions t ORDER BY t.date"
    ))?;
    let rows = stmt.query_map([], txn_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn txns_for_account_between(
    conn: &Connection,
    account_id: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<Txn>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {TXN_COLS} FROM transactions t WHERE t.account_id = ?1 AND t.date BETWEEN ?2 AND ?3"
    ))?;
    let rows = stmt.query_map(
        params![account_id, from.to_string(), to.to_string()],
        txn_from_row,
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn set_txn_category(
    conn: &Connection,
    id: &str,
    category_id: Option<i64>,
    source: CategorySource,
) -> Result<()> {
    conn.prepare_cached(
        "UPDATE transactions SET category_id = ?2, category_source = ?3, pending_txn_id = NULL
         WHERE id = ?1",
    )?
    .execute(params![id, category_id, source.as_str()])?;
    Ok(())
}

/// Gives `new_id` the category picked by hand for `old`, the hold it replaces.
/// `pending_txn_id` remembers that hold until another category is set, so syncing
/// between devices can tell that the choice wasn't made now.
pub fn move_txn_category(conn: &Connection, old: &Txn, new_id: &str) -> Result<()> {
    set_txn_category(conn, new_id, old.category_id, old.category_source)?;
    conn.prepare_cached("UPDATE transactions SET pending_txn_id = ?2 WHERE id = ?1")?
        .execute(params![new_id, old.id])?;
    Ok(())
}

/// The transaction whose category moved to `id`, unless another was set since.
pub fn moved_from(conn: &Connection, id: &str) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached("SELECT pending_txn_id FROM transactions WHERE id = ?1")?
        .query_row([id], |r| r.get(0))
        .optional()?
        .flatten())
}

/// Whether transaction `a` was stored before `b`.
pub fn added_before(conn: &Connection, a: &str, b: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM transactions a, transactions b
                            WHERE a.id = ?1 AND b.id = ?2 AND a.rowid < b.rowid)",
        )?
        .query_row([a, b], |r| r.get(0))?)
}

pub fn set_txn_transfer(conn: &Connection, id: &str, is_transfer: bool) -> Result<()> {
    conn.prepare_cached("UPDATE transactions SET is_transfer = ?2 WHERE id = ?1")?
        .execute(params![id, is_transfer])?;
    Ok(())
}

/// Trimmed; an empty note clears it. False if the transaction is gone.
pub fn set_txn_note(conn: &Connection, id: &str, note: &str) -> Result<bool> {
    let note = Some(note.trim()).filter(|n| !n.is_empty());
    let rows = conn.execute(
        "UPDATE transactions SET notes = ?2 WHERE id = ?1",
        params![id, note],
    )?;
    Ok(rows > 0)
}

/// Whether a visible account has a transaction dated after `date`.
pub fn has_txns_after(conn: &Connection, date: NaiveDate) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM transactions t JOIN accounts a ON a.id = t.account_id
                        WHERE a.hidden = 0 AND t.date > ?1)",
        [date.to_string()],
        |r| r.get(0),
    )?)
}

#[derive(Debug, Default, Clone)]
pub struct TxnFilter {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub account_id: Option<String>,
    /// `Some(None)` filters to uncategorized.
    pub category_id: Option<Option<i64>>,
    /// Text in the name, category, or note, or an amount.
    pub search: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct TxnListRow {
    pub txn: Txn,
    pub account_label: String,
    pub category_name: Option<String>,
}

pub fn list_txns(conn: &Connection, f: &TxnFilter) -> Result<Vec<TxnListRow>> {
    let mut sql = format!(
        "SELECT {TXN_COLS}, a.institution, a.name, a.mask, c.name
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE a.hidden = 0"
    );
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(from) = f.from {
        args.push(Box::new(from.to_string()));
        sql += &format!(" AND t.date >= ?{}", args.len());
    }
    if let Some(to) = f.to {
        args.push(Box::new(to.to_string()));
        sql += &format!(" AND t.date <= ?{}", args.len());
    }
    if let Some(acc) = &f.account_id {
        args.push(Box::new(acc.clone()));
        sql += &format!(" AND t.account_id = ?{}", args.len());
    }
    match f.category_id {
        Some(Some(cid)) => {
            args.push(Box::new(cid));
            sql += &format!(" AND t.category_id = ?{}", args.len());
        }
        Some(None) => sql += " AND t.category_id IS NULL",
        None => {}
    }
    sql += " ORDER BY t.date DESC, t.pending DESC, t.id";
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
        let txn = txn_from_row(r)?;
        let institution: String = r.get(TXN_COL_COUNT)?;
        let name: String = r.get(TXN_COL_COUNT + 1)?;
        let mask: Option<String> = r.get(TXN_COL_COUNT + 2)?;
        let account_label = match mask {
            Some(m) if !m.is_empty() => format!("{} •{m}", short_institution(&institution)),
            _ => format!("{} {name}", short_institution(&institution)),
        };
        Ok(TxnListRow {
            txn,
            account_label,
            category_name: r.get(TXN_COL_COUNT + 3)?,
        })
    })?;
    let search = f.search.as_deref().map_or("", str::trim).to_lowercase();
    rows.filter(|r| {
        search.is_empty() || r.as_ref().map_or(true, |row| matches_search(row, &search))
    })
    .take(f.limit.unwrap_or(usize::MAX))
    .map(|r| Ok(r?))
    .collect()
}

/// Searches what the list shows (name, category, note, amount) and the bank's own text.
/// `search` is trimmed and lowercase.
fn matches_search(r: &TxnListRow, search: &str) -> bool {
    let t = &r.txn;
    let has = |text: &str| text.to_lowercase().contains(search);
    // As the list shows it.
    let uncategorized = String::from("Uncategorized");
    [
        Some(&t.name),
        t.merchant_name.as_ref(),
        r.category_name.as_ref().or(Some(&uncategorized)),
        t.notes.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|text| has(text))
        || matches_amount(t.amount_cents, search)
        // Last, as it is the slowest: the cleaned name, "TRADER JOES" for "TRADER JOE'S".
        || has(&crate::categorize::display_name(t))
}

/// "42.17", "1,234.56", "1234.56", "$1,234.56", or a part of one. A "$" or "-" counts only
/// where the amount has it, so "$42" doesn't find $142.00.
fn matches_amount(cents: Cents, search: &str) -> bool {
    if !search.contains(|c: char| c.is_ascii_digit())
        || !search
            .chars()
            .all(|c| c.is_ascii_digit() || "$,.-".contains(c))
    {
        return false;
    }
    let mut amount = format_money(cents);
    for optional in [',', '$'] {
        if !search.contains(optional) {
            amount = amount.replace(optional, "");
        }
    }
    amount.contains(search)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CategoryTotal {
    pub category_id: Option<i64>,
    pub name: String,
    pub spent_cents: Cents,
}

/// Spending per expense category, dates inclusive. Refunds net out; uncategorized
/// outflows are their own row. Skips income, hidden accounts, and transfers the
/// user has not put in a category by hand or by rule.
pub fn spending_by_category(
    conn: &Connection,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<CategoryTotal>> {
    let mut stmt = conn.prepare(
        "SELECT t.category_id, COALESCE(c.name, 'Uncategorized'),
                -SUM(t.amount_cents) AS spent
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE a.hidden = 0 AND (t.is_transfer = 0 OR (t.category_source IN ('user', 'rule') AND t.category_id IS NOT NULL))
           AND t.date BETWEEN ?1 AND ?2
           AND ((c.kind = 'expense') OR (t.category_id IS NULL AND t.amount_cents < 0))
         GROUP BY t.category_id
         HAVING spent > 0
         ORDER BY spent DESC, 2",
    )?;
    let rows = stmt.query_map(params![from.to_string(), to.to_string()], |r| {
        Ok(CategoryTotal {
            category_id: r.get(0)?,
            name: r.get(1)?,
            spent_cents: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cashflow {
    pub income: Cents,
    pub spending: Cents,
}

/// Income and net spending, counting the same rows as `spending_by_category`.
/// A category with more refunds than purchases lowers spending.
pub fn cashflow(conn: &Connection, from: NaiveDate, to: NaiveDate) -> Result<Cashflow> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(t.amount_cents) FILTER (
                    WHERE c.kind = 'income' OR (t.category_id IS NULL AND t.amount_cents > 0)), 0),
                COALESCE(-SUM(t.amount_cents) FILTER (
                    WHERE c.kind = 'expense' OR (t.category_id IS NULL AND t.amount_cents < 0)), 0)
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE a.hidden = 0 AND (t.is_transfer = 0 OR (t.category_source IN ('user', 'rule') AND t.category_id IS NOT NULL))
           AND t.date BETWEEN ?1 AND ?2",
        params![from.to_string(), to.to_string()],
        |r| {
            Ok(Cashflow {
                income: r.get(0)?,
                spending: r.get(1)?,
            })
        },
    )?)
}

pub fn rules(conn: &Connection) -> Result<Vec<Rule>> {
    let mut stmt = conn.prepare(
        "SELECT id, field, match_type, pattern, account_id, min_cents, max_cents, category_id, priority
         FROM rules ORDER BY priority DESC, id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Rule {
            id: r.get(0)?,
            field: RuleField::parse(&r.get::<_, String>(1)?),
            match_type: MatchType::parse(&r.get::<_, String>(2)?),
            pattern: r.get(3)?,
            account_id: r.get(4)?,
            min_cents: r.get(5)?,
            max_cents: r.get(6)?,
            category_id: r.get(7)?,
            priority: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn add_rule(conn: &Connection, r: &Rule) -> Result<i64> {
    conn.execute(
        "INSERT INTO rules (field, match_type, pattern, account_id, min_cents, max_cents, category_id, priority)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            r.field.as_str(),
            r.match_type.as_str(),
            r.pattern,
            r.account_id,
            r.min_cents,
            r.max_cents,
            r.category_id,
            r.priority
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

pub fn delete_rule(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("DELETE FROM rules WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
pub use tests::{sample_account, sample_txn};

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample_account(id: &str, kind: &str, balance: Cents) -> Account {
        Account {
            id: id.into(),
            item_id: None,
            institution: "Test Bank".into(),
            name: format!("{kind} account"),
            mask: Some("1234".into()),
            kind: kind.into(),
            balance_cents: balance,
            available_cents: None,
            currency: "USD".into(),
            hidden: false,
            updated_at: None,
        }
    }

    pub fn sample_txn(id: &str, account: &str, date: &str, name: &str, amount: Cents) -> Txn {
        Txn {
            id: id.into(),
            account_id: account.into(),
            date: NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            name: name.into(),
            merchant_name: None,
            amount_cents: amount,
            pending: false,
            category_id: None,
            category_source: CategorySource::None,
            is_transfer: false,
            notes: None,
            source: "test".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_only_file_can_be_changed_after_opening() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("finance.db");
        drop(open(&path).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        meta_set(&open(&path).unwrap(), "a", "1").unwrap();
        assert_eq!(
            meta_get(&open(&path).unwrap(), "a").unwrap().as_deref(),
            Some("1")
        );
    }

    #[test]
    fn wipe_removes_only_finance_files() {
        let dir = std::env::temp_dir().join(format!("finance-wipe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let conn = open(&db_path(&dir)).unwrap();
            upsert_account(&conn, &sample_account("a1", "depository", 1)).unwrap();
        }
        std::fs::create_dir_all(dir.join("backups")).unwrap();
        std::fs::write(dir.join("backups/before-import.db"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"keep me").unwrap();
        let removed = wipe_files(&dir, false).unwrap();
        assert!(removed.iter().any(|p| p.ends_with("finance.db")));
        assert!(!db_path(&dir).exists() && !dir.join("backups").exists());
        assert!(dir.join("notes.txt").exists());
        let fresh = open(&db_path(&dir)).unwrap();
        assert!(accounts(&fresh).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reset_reaches_another_open_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = db_path(dir.path());
        let mut one = open(&path).unwrap();
        upsert_account(&one, &sample_account("a1", "depository", 1)).unwrap();
        std::fs::create_dir_all(dir.path().join("backups")).unwrap();
        let other = open(&path).unwrap();
        assert_eq!(accounts(&other).unwrap().len(), 1);

        reset(&mut one, dir.path(), false).unwrap();
        assert!(!dir.path().join("backups").exists());
        assert!(accounts(&other).unwrap().is_empty());
        assert_eq!(categories(&one).unwrap().len(), DEFAULT_CATEGORIES.len());
        // What the other copy saves next is in the file that the next start opens.
        upsert_account(&other, &sample_account("a2", "depository", 1)).unwrap();
        assert_eq!(accounts(&one).unwrap().len(), 1);
        drop((one, other));
        assert_eq!(accounts(&open(&path).unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn migrates_and_seeds_categories() {
        let conn = open_in_memory().unwrap();
        let cats = categories(&conn).unwrap();
        assert_eq!(cats.len(), DEFAULT_CATEGORIES.len());
        assert!(category_id(&conn, "Groceries").unwrap().is_some());
        // Re-running migrations is a no-op.
        migrate(&conn).unwrap();
        assert_eq!(categories(&conn).unwrap().len(), DEFAULT_CATEGORIES.len());
    }

    #[test]
    fn upsert_preserves_user_category() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 1000)).unwrap();
        let mut t = sample_txn("t1", "a1", "2026-11-01", "TRADER JOE S", -5421);
        upsert_txn(&conn, &t).unwrap();
        let groceries = category_id(&conn, "Groceries").unwrap();
        set_txn_category(&conn, "t1", groceries, CategorySource::User).unwrap();
        t.name = "TRADER JOE'S #123".into();
        upsert_txn(&conn, &t).unwrap();
        let back = txn(&conn, "t1").unwrap().unwrap();
        assert_eq!(back.name, "TRADER JOE'S #123");
        assert_eq!(back.category_id, groceries);
        assert_eq!(back.category_source, CategorySource::User);
    }

    #[test]
    fn spending_excludes_transfers_income_and_hidden() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 1000)).unwrap();
        let mut hidden = sample_account("a2", "depository", 50);
        hidden.hidden = true;
        upsert_account(&conn, &hidden).unwrap();
        let groceries = category_id(&conn, "Groceries").unwrap();
        let income = category_id(&conn, "Income").unwrap();
        let transfers = category_id(&conn, "Transfers").unwrap();
        let rows = [
            ("t1", "a1", -5000, groceries),
            ("t2", "a1", 1000, groceries), // refund
            ("t3", "a1", 300000, income),
            ("t4", "a1", -20000, transfers),
            ("t5", "a2", -9999, groceries), // hidden account
            ("t6", "a1", -700, None),
        ];
        for (id, acc, amt, cat) in rows {
            let mut t = sample_txn(id, acc, "2026-11-05", "X", amt);
            t.category_id = cat;
            upsert_txn(&conn, &t).unwrap();
        }
        let from = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let spend = spending_by_category(&conn, from, to).unwrap();
        assert_eq!(spend.len(), 2);
        assert_eq!(spend[0].name, "Groceries");
        assert_eq!(spend[0].spent_cents, 4000);
        assert_eq!(spend[1].name, "Uncategorized");
        assert_eq!(spend[1].spent_cents, 700);
        let cf = cashflow(&conn, from, to).unwrap();
        assert_eq!(
            cf,
            Cashflow {
                income: 300000,
                spending: 4700
            }
        );
        assert_eq!(net_worth(&conn).unwrap(), 1000);

        // A category set by hand or by rule beats a transfer flag, except Transfers itself.
        let flagged = [
            ("f1", -100, groceries, CategorySource::User),
            ("f2", -20, groceries, CategorySource::Rule),
            ("f3", 3, income, CategorySource::User),
            ("f4", -5000, groceries, CategorySource::Default),
            ("f5", -5000, transfers, CategorySource::User),
            ("f6", -5000, None, CategorySource::None),
            // "Uncategorized" picked by hand is not a category.
            ("f7", -5000, None, CategorySource::User),
        ];
        for (id, amt, cat, source) in flagged {
            let mut t = sample_txn(id, "a1", "2026-11-05", "X", amt);
            t.category_id = cat;
            t.category_source = source;
            t.is_transfer = true;
            upsert_txn(&conn, &t).unwrap();
        }
        let spend = spending_by_category(&conn, from, to).unwrap();
        assert_eq!(spend.len(), 2);
        assert_eq!(spend[0].spent_cents, 4120);
        assert_eq!(
            cashflow(&conn, from, to).unwrap(),
            Cashflow {
                income: 300003,
                spending: 4820
            }
        );
    }

    #[test]
    fn cashflow_nets_refund_only_category() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        for (id, category, amt) in [("t1", "Groceries", -30000), ("t2", "Shopping", 20000)] {
            let mut t = sample_txn(id, "a1", "2026-11-05", "X", amt);
            t.category_id = category_id(&conn, category).unwrap();
            upsert_txn(&conn, &t).unwrap();
        }
        let from = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let to = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        assert_eq!(cashflow(&conn, from, to).unwrap().spending, 10000);
        assert_eq!(spending_by_category(&conn, from, to).unwrap().len(), 1);
    }

    #[test]
    fn renaming_builtin_is_refused() {
        let conn = open_in_memory().unwrap();
        let dining = category_id(&conn, "Dining").unwrap().unwrap();
        let err = rename_category(&conn, dining, "Food").unwrap_err();
        assert!(
            err.to_string()
                .contains("\"Dining\" is a built-in category")
        );
        assert_eq!(category_id(&conn, "Dining").unwrap(), Some(dining));
        let custom = add_category(&conn, "Coffee", CategoryKind::Expense).unwrap();
        rename_category(&conn, custom, "Cafe").unwrap();
        assert_eq!(category_id(&conn, "Cafe").unwrap(), Some(custom));
    }

    #[test]
    fn filters_transactions() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        upsert_txn(
            &conn,
            &sample_txn("t1", "a1", "2026-10-31", "NETFLIX", -1599),
        )
        .unwrap();
        upsert_txn(
            &conn,
            &sample_txn("t2", "a1", "2026-11-02", "SHELL OIL", -4000),
        )
        .unwrap();
        let f = TxnFilter {
            search: Some("shell".into()),
            ..Default::default()
        };
        let rows = list_txns(&conn, &f).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].account_label, "Test Bank •1234");
        let f = TxnFilter {
            from: NaiveDate::from_ymd_opt(2026, 11, 1),
            category_id: Some(None),
            ..Default::default()
        };
        assert_eq!(list_txns(&conn, &f).unwrap().len(), 1);

        upsert_txn(
            &conn,
            &sample_txn("t3", "a1", "2026-11-03", "SAVE 10% A_B \\", -100),
        )
        .unwrap();
        for wildcard in ["%", "_", "\\", "0% a_b"] {
            let f = TxnFilter {
                search: Some(wildcard.into()),
                ..Default::default()
            };
            let rows = list_txns(&conn, &f).unwrap();
            assert_eq!(rows.len(), 1, "{wildcard}");
            assert_eq!(rows[0].txn.id, "t3");
        }
    }

    #[test]
    fn empty_folder_variable_counts_as_unset() {
        assert_eq!(folder(Some("".into())), None);
        assert_eq!(folder(None), None);
        assert_eq!(folder(Some("/x".into())), Some("/x".into()));
    }

    fn found(conn: &Connection, search: &str) -> Vec<String> {
        let f = TxnFilter {
            search: Some(search.into()),
            ..Default::default()
        };
        let rows = list_txns(conn, &f).unwrap();
        rows.into_iter().map(|r| r.txn.id).collect()
    }

    #[test]
    fn searches_amounts() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        for (id, name, amount) in [
            ("a", "X", -4217),
            ("b", "X", 123456),
            ("c", "X", -14200),
            ("d", "ROOM 42", -1),
        ] {
            upsert_txn(&conn, &sample_txn(id, "a1", "2026-11-01", name, amount)).unwrap();
        }
        assert_eq!(found(&conn, "42.17"), ["a"]);
        assert_eq!(found(&conn, " $42.17 "), ["a"]);
        assert_eq!(found(&conn, "-42.17"), ["a"]);
        assert_eq!(found(&conn, "-$42"), ["a"]);
        for whole in ["$1,234.56", "1,234.56", "1234.56", "$1234.56", "1,234"] {
            assert_eq!(found(&conn, whole), ["b"], "{whole}");
        }
        // Part of an amount or of a name.
        assert_eq!(found(&conn, "42"), ["a", "c", "d"]);
        // "$" marks the start of the amount.
        assert_eq!(found(&conn, "$42"), ["a"]);
        // Punctuation alone is not an amount.
        assert!(found(&conn, "-").is_empty() && found(&conn, "$").is_empty());
        assert!(found(&conn, "1.234").is_empty());
    }

    #[test]
    fn searches_what_the_list_shows() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        let mut t = sample_txn("t1", "a1", "2026-11-01", "SQ *TRADER JOE'S #552 CA", -100);
        t.category_id = category_id(&conn, "Groceries").unwrap();
        upsert_txn(&conn, &t).unwrap();
        set_txn_note(&conn, "t1", "Dinner for ÉMILE").unwrap();
        // Shown as "TRADER JOES"; the bank's own text works too.
        for text in ["trader joes", "Joe's #552", "grocer", "émile"] {
            assert_eq!(found(&conn, text), ["t1"], "{text}");
        }
        upsert_txn(&conn, &sample_txn("t2", "a1", "2026-11-02", "SHOP", -100)).unwrap();
        assert_eq!(found(&conn, "uncategorized"), ["t2"]);
        let f = TxnFilter {
            search: Some("trader".into()),
            limit: Some(0),
            ..Default::default()
        };
        assert!(list_txns(&conn, &f).unwrap().is_empty());
    }

    #[test]
    fn notes_are_trimmed_and_empty_is_null() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        let mut t = sample_txn("t1", "a1", "2026-11-01", "SHOP", -100);
        upsert_txn(&conn, &t).unwrap();
        let note = || txn(&conn, "t1").unwrap().unwrap().notes;
        assert!(set_txn_note(&conn, "t1", "  split with Sam \n").unwrap());
        assert_eq!(note().as_deref(), Some("split with Sam"));
        // A sync that updates the row keeps it.
        t.amount_cents = -200;
        upsert_txn(&conn, &t).unwrap();
        assert_eq!(note().as_deref(), Some("split with Sam"));
        assert!(set_txn_note(&conn, "t1", "   ").unwrap());
        assert_eq!(note(), None);
        assert!(!set_txn_note(&conn, "gone", "text").unwrap());
    }

    #[test]
    fn category_names_are_unique_ignoring_case() {
        let conn = open_in_memory().unwrap();
        let error = |r: Result<()>| r.unwrap_err().to_string();
        let coffee = create_category(&conn, " Coffee ", CategoryKind::Expense).unwrap();
        for name in ["Coffee", "coffee", " COFFEE "] {
            let result = create_category(&conn, name, CategoryKind::Income).map(|_| ());
            assert_eq!(
                error(result),
                "There is already a category named \"Coffee\"."
            );
        }
        let tea = create_category(&conn, "Tea", CategoryKind::Expense).unwrap();
        for (name, taken) in [("coffee", "Coffee"), ("dining", "Dining")] {
            assert_eq!(
                error(rename_category(&conn, tea, name)),
                format!("There is already a category named \"{taken}\".")
            );
        }
        assert!(rename_category(&conn, tea, "  ").is_err());
        assert_eq!(category_id(&conn, "Tea").unwrap(), Some(tea));
        // Only its own case changes.
        rename_category(&conn, coffee, "COFFEE").unwrap();
        assert_eq!(category_id(&conn, "COFFEE").unwrap(), Some(coffee));
        assert_eq!(category_id(&conn, "Coffee").unwrap(), None);
    }

    #[test]
    fn later_transactions_ignore_hidden_accounts() {
        let conn = open_in_memory().unwrap();
        upsert_account(&conn, &sample_account("a1", "depository", 0)).unwrap();
        upsert_txn(&conn, &sample_txn("t1", "a1", "2026-12-01", "X", -1)).unwrap();
        let after = |date: &str| has_txns_after(&conn, date.parse().unwrap()).unwrap();
        assert!(after("2026-11-30"));
        assert!(!after("2026-12-01"));
        set_account_hidden(&conn, "a1", true).unwrap();
        assert!(!after("2026-11-30"));
    }
}
