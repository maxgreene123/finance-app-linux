//! File import fallback for history SimpleFIN cannot reach (it keeps ~90 days).

pub mod csv;
pub mod ofx;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{Duration, NaiveDate, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::categorize::{normalize_merchant, shares_word};
use crate::db;
use crate::model::*;
use crate::sync::post_process;

/// A row synced from the bank can be dated this far from the file's.
const DEDUPE_DAYS: i64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportResult {
    /// Comma-separated when the file had several accounts.
    pub account_id: String,
    pub added: usize,
    pub skipped: usize,
}

struct Row {
    id_hint: String,
    date: NaiveDate,
    amount_cents: Cents,
    name: String,
}

fn fnv1a(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn last4(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(char::is_ascii_digit).collect();
    (digits.len() >= 4).then(|| digits[digits.len() - 4..].to_string())
}

fn manual_account(
    conn: &Connection,
    id: &str,
    institution: &str,
    name: &str,
    mask: Option<String>,
    kind: &str,
) -> Result<()> {
    if db::account(conn, id)?.is_none() {
        db::upsert_account(
            conn,
            &Account {
                id: id.to_string(),
                item_id: None,
                institution: institution.to_string(),
                name: name.to_string(),
                mask,
                kind: kind.to_string(),
                balance_cents: 0,
                available_cents: None,
                currency: "USD".into(),
                hidden: false,
                updated_at: Some(Utc::now().to_rfc3339()),
            },
        )?;
    }
    Ok(())
}

/// Imports OFX/QFX/CSV into `target`, else each OFX account number's account,
/// else a manual account named after the file. Changes nothing on an error.
pub fn import_file(conn: &Connection, path: &Path, target: Option<&str>) -> Result<ImportResult> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Imported");
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut accounts: Vec<String> = Vec::new();
    let (mut added, mut skipped) = (0, 0);
    if ofx::looks_like_ofx(&text) {
        let mut statements = ofx::parse(&text);
        statements.retain(|st| !st.txns.is_empty());
        if target.is_some() && statements.windows(2).any(|w| w[0].acct_id != w[1].acct_id) {
            bail!(
                "{} has transactions for more than one account. Import it without choosing an account.",
                path.display()
            );
        }
        // Account number → account, so two accounts with the same last digits stay apart.
        let mut by_number: HashMap<Option<String>, String> = HashMap::new();
        for st in statements {
            let account_id = if let Some(t) = target {
                t.to_string()
            } else if let Some(id) = by_number.get(&st.acct_id) {
                id.clone()
            } else {
                ofx_account(&tx, &st, stem, by_number.values().collect())?
            };
            by_number.insert(st.acct_id, account_id.clone());
            if let (Some((bal, _)), Some(acc)) = (st.balance, db::account(&tx, &account_id)?)
                && acc.item_id.is_none()
            {
                tx.execute(
                    "UPDATE accounts SET balance_cents = ?2 WHERE id = ?1",
                    rusqlite::params![account_id, bal],
                )?;
                db::snapshot_balance(&tx, &account_id, Utc::now().date_naive(), bal)?;
            }
            let rows = st
                .txns
                .into_iter()
                .map(|t| Row {
                    id_hint: t.fitid,
                    date: t.date,
                    amount_cents: t.amount_cents,
                    name: t.name,
                })
                .collect();
            let (a, s) = import_rows(&tx, &account_id, "ofx", rows)?;
            added += a;
            skipped += s;
            if !accounts.contains(&account_id) {
                accounts.push(account_id);
            }
        }
    } else {
        let mut seen = HashMap::<String, usize>::new();
        let rows: Vec<Row> = csv::parse(&text)?
            .into_iter()
            .map(|t| {
                let key = format!("{}:{}:{}", t.date, t.amount_cents, t.name);
                let n = seen.entry(key.clone()).or_default();
                *n += 1;
                Row {
                    id_hint: fnv1a(&format!("{key}:{n}")),
                    date: t.date,
                    amount_cents: t.amount_cents,
                    name: t.name,
                }
            })
            .collect();
        if !rows.is_empty() {
            let account_id = if let Some(t) = target {
                t.to_string()
            } else {
                let id = format!("manual:{}", fnv1a(stem));
                manual_account(&tx, &id, stem, "Imported", None, "depository")?;
                id
            };
            (added, skipped) = import_rows(&tx, &account_id, "csv", rows)?;
            accounts.push(account_id);
        }
    }
    if accounts.is_empty() {
        bail!("no transactions found in {}", path.display());
    }
    tx.commit()?;
    post_process(conn)?;
    Ok(ImportResult {
        account_id: accounts.join(", "),
        added,
        skipped,
    })
}

/// The account with the statement's last four digits that is not in `taken`,
/// else a manual account for its number.
fn ofx_account(
    conn: &Connection,
    st: &ofx::OfxStatement,
    stem: &str,
    taken: Vec<&String>,
) -> Result<String> {
    let org = st.org.as_deref().unwrap_or(stem);
    let manual_id = format!("manual:{}", fnv1a(&format!("{org}:{:?}", st.acct_id)));
    let mask = st.acct_id.as_deref().and_then(last4);
    if mask.is_some() {
        let same_mask: Vec<Account> = db::accounts(conn)?
            .into_iter()
            .filter(|a| a.mask == mask && !taken.contains(&&a.id))
            .collect();
        if let Some(a) = same_mask
            .iter()
            .find(|a| a.id == manual_id)
            .or(same_mask.first())
        {
            return Ok(a.id.clone());
        }
    }
    let kind = if st.is_credit_card {
        "credit"
    } else {
        "depository"
    };
    manual_account(conn, &manual_id, org, "Imported", mask, kind)?;
    Ok(manual_id)
}

/// Adds the rows the account does not have yet. Returns (added, skipped).
fn import_rows(
    conn: &Connection,
    account_id: &str,
    source: &str,
    rows: Vec<Row>,
) -> Result<(usize, usize)> {
    if db::account(conn, account_id)?.is_none() {
        bail!("account {account_id} does not exist");
    }
    let (min, max) = rows
        .iter()
        .fold((NaiveDate::MAX, NaiveDate::MIN), |(lo, hi), r| {
            (lo.min(r.date), hi.max(r.date))
        });
    let window = Duration::days(DEDUPE_DAYS);
    let existing = db::txns_for_account_between(conn, account_id, min - window, max + window)?;
    let mut ids: HashSet<String> = existing.iter().map(|e| e.id.clone()).collect();
    // Rows from other sources, which have other ids for the same transaction.
    let mut by_amount: HashMap<Cents, Vec<&Txn>> = HashMap::new();
    for e in existing.iter().filter(|e| e.source != source) {
        by_amount.entry(e.amount_cents).or_default().push(e);
    }
    let (mut added, mut skipped) = (0, 0);
    for r in rows {
        let id = format!("{source}:{account_id}:{}", r.id_hint);
        if !ids.insert(id.clone()) {
            skipped += 1;
            continue;
        }
        if let Some(candidates) = by_amount.get_mut(&r.amount_cents) {
            let synced = candidates
                .iter()
                .enumerate()
                .map(|(i, e)| ((e.date - r.date).num_days().abs(), i))
                // Names can differ between a file and the bank, but then it must be
                // the same day with a word in common, as in `sync::apply`.
                .filter(|(gap, i)| {
                    let e = candidates[*i];
                    *gap <= DEDUPE_DAYS
                        && (same_payee(e, &r.name) || (*gap == 0 && shares_word(&e.name, &r.name)))
                })
                .map(|(gap, i)| (!same_payee(candidates[i], &r.name), gap, i))
                .min();
            if let Some((_, _, i)) = synced {
                candidates.remove(i);
                skipped += 1;
                continue;
            }
        }
        db::upsert_txn(
            conn,
            &Txn {
                id,
                account_id: account_id.to_string(),
                date: r.date,
                name: r.name,
                merchant_name: None,
                amount_cents: r.amount_cents,
                pending: false,
                category_id: None,
                category_source: CategorySource::None,
                is_transfer: false,
                notes: None,
                source: source.into(),
            },
        )?;
        added += 1;
    }
    Ok((added, skipped))
}

/// True if one cleaned name contains the other. A name with nothing left after
/// cleaning matches any.
fn same_payee(t: &Txn, name: &str) -> bool {
    let name = normalize_merchant(name);
    [Some(t.name.as_str()), t.merchant_name.as_deref()]
        .into_iter()
        .flatten()
        .map(normalize_merchant)
        .any(|other| name.contains(&other) || other.contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn ofx_matches_account_by_mask_and_reimport_is_idempotent() {
        let conn = db::open_in_memory().unwrap();
        let mut amex = db::sample_account("amex", "credit", -1);
        amex.mask = Some("1005".into());
        db::upsert_account(&conn, &amex).unwrap();
        let r = import_file(&conn, &fixture("sample.qfx"), None).unwrap();
        assert_eq!(
            r,
            ImportResult {
                account_id: "amex".into(),
                added: 3,
                skipped: 0
            }
        );
        let again = import_file(&conn, &fixture("sample.qfx"), None).unwrap();
        assert_eq!((again.added, again.skipped), (0, 3));
        let groceries = db::category_id(&conn, "Groceries").unwrap();
        let t = db::txn(&conn, "ofx:amex:320263190001").unwrap().unwrap();
        assert_eq!(t.category_id, groceries);
    }

    #[test]
    fn csv_dedupes_against_bank_sync() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &db::sample_account("wf", "depository", 0)).unwrap();
        let mut synced = db::sample_txn("sfin_1", "wf", "2026-11-16", "TRADER JOE'S", -5421);
        synced.source = "simplefin".into();
        db::upsert_txn(&conn, &synced).unwrap();
        let r = import_file(&conn, &fixture("wellsfargo.csv"), Some("wf")).unwrap();
        assert_eq!((r.added, r.skipped), (1, 1));
    }

    #[test]
    fn csv_without_target_creates_manual_account() {
        let conn = db::open_in_memory().unwrap();
        let r = import_file(&conn, &fixture("discover.csv"), None).unwrap();
        assert!(r.account_id.starts_with("manual:"));
        assert_eq!(r.added, 2);
        assert_eq!(
            db::account(&conn, &r.account_id)
                .unwrap()
                .unwrap()
                .institution,
            "discover"
        );
    }
    /// Imports `text` as a file called `name`.
    fn import_text(
        conn: &Connection,
        name: &str,
        text: &str,
        target: Option<&str>,
    ) -> Result<ImportResult> {
        // A folder per file, because tests run at the same time.
        let dir =
            std::env::temp_dir().join(format!("finance-import-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        let result = import_file(conn, &path, target);
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn statement(tag: &str, number: &str, balance: &str, txns: &str) -> String {
        format!(
            "<{tag}><ACCTID>{number}<BANKTRANLIST>{txns}</BANKTRANLIST>
             <LEDGERBAL><BALAMT>{balance}<DTASOF>20261117</LEDGERBAL></{tag}>"
        )
    }

    fn ofx_row(name: &str, amount: &str) -> String {
        format!("<STMTTRN><DTPOSTED>20261115<TRNAMT>{amount}<NAME>{name}</STMTTRN>")
    }

    #[test]
    fn two_statements_stay_separate() {
        let conn = db::open_in_memory().unwrap();
        // Same last four digits, so only the full number tells them apart.
        let text = format!(
            "<OFX><FI><ORG>BANK</FI>{}{}{}</OFX>",
            statement("STMTRS", "1111234", "10.00", &ofx_row("KROGER", "-5.00")),
            statement("CCSTMTRS", "2221234", "-20.00", &ofx_row("SHELL", "-6.00")),
            statement("STMTRS", "3335678", "30.00", ""),
        );
        let r = import_text(&conn, "two.qfx", &text, None).unwrap();
        assert_eq!((r.added, r.skipped), (2, 0));
        let ids: Vec<&str> = r.account_id.split(", ").collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(db::accounts(&conn).unwrap().len(), 2);
        let txns = db::all_txns(&conn).unwrap();
        for (id, kind, balance, name) in [
            (ids[0], "depository", 1000, "KROGER"),
            (ids[1], "credit", -2000, "SHELL"),
        ] {
            let a = db::account(&conn, id).unwrap().unwrap();
            assert_eq!((a.kind.as_str(), a.balance_cents), (kind, balance));
            let names: Vec<&str> = txns
                .iter()
                .filter(|t| t.account_id == id)
                .map(|t| t.name.as_str())
                .collect();
            assert_eq!(names, [name]);
        }
        let again = import_text(&conn, "two.qfx", &text, None).unwrap();
        assert_eq!((again.added, again.skipped), (0, 2));

        let err = import_text(&conn, "two-target.qfx", &text, Some(ids[0])).unwrap_err();
        assert!(err.to_string().contains("more than one account"));
        assert_eq!(db::all_txns(&conn).unwrap().len(), 2);
    }

    #[test]
    fn identical_rows_without_fitid_are_both_kept() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &db::sample_account("chk", "depository", 0)).unwrap();
        let row = ofx_row("MTA", "-2.90");
        let one = format!("<OFX>{}</OFX>", statement("STMTRS", "1", "0", &row));
        let r = import_text(&conn, "one.ofx", &one, Some("chk")).unwrap();
        assert_eq!((r.added, r.skipped), (1, 0));
        assert!(
            db::txn(&conn, "ofx:chk:2026-11-15:-290:MTA")
                .unwrap()
                .is_some()
        );
        let two = format!(
            "<OFX>{}</OFX>",
            statement("STMTRS", "1", "0", &row.repeat(2))
        );
        let r = import_text(&conn, "repeat.ofx", &two, Some("chk")).unwrap();
        assert_eq!((r.added, r.skipped), (1, 1));
        assert_eq!(db::all_txns(&conn).unwrap().len(), 2);
    }

    #[test]
    fn repeated_fitid_is_counted_once() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &db::sample_account("chk", "depository", 0)).unwrap();
        let row = ofx_row("MTA", "-2.90").replace("<NAME>", "<FITID>7<NAME>");
        let text = format!(
            "<OFX>{}</OFX>",
            statement("STMTRS", "1", "0", &row.repeat(2))
        );
        let r = import_text(&conn, "fitid.ofx", &text, Some("chk")).unwrap();
        assert_eq!((r.added, r.skipped), (1, 1));
    }

    #[test]
    fn different_merchant_same_amount_is_kept() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &db::sample_account("chk", "depository", 0)).unwrap();
        for (id, date, name) in [
            ("s1", "2026-11-14", "COFFEE CART"),
            ("s2", "2026-11-16", "MTA NYCT"),
        ] {
            let mut t = db::sample_txn(id, "chk", date, name, -290);
            t.source = "simplefin".into();
            db::upsert_txn(&conn, &t).unwrap();
        }
        let csv = "Date,Description,Amount\n\
                   11/14/2026,NJ TRANSIT,-2.90\n\
                   11/15/2026,MTA NYCT PAYGO,-2.90\n";
        let r = import_text(&conn, "fares.csv", csv, Some("chk")).unwrap();
        assert_eq!((r.added, r.skipped), (1, 1));
        let added: Vec<String> = db::all_txns(&conn)
            .unwrap()
            .into_iter()
            .filter(|t| t.source == "csv")
            .map(|t| t.name)
            .collect();
        assert_eq!(added, ["NJ TRANSIT"]);
    }

    #[test]
    fn failed_import_leaves_no_account() {
        let conn = db::open_in_memory().unwrap();
        let csv = "Date,Description,Amount\n15.11.2026,KROGER,-5.00\n";
        assert!(import_text(&conn, "dates.csv", csv, None).is_err());
        assert!(db::accounts(&conn).unwrap().is_empty());

        db::upsert_account(&conn, &db::sample_account("chk", "depository", 700)).unwrap();
        let empty = format!("<OFX>{}</OFX>", statement("STMTRS", "1", "9.00", ""));
        assert!(import_text(&conn, "empty.ofx", &empty, Some("chk")).is_err());
        assert_eq!(
            db::account(&conn, "chk").unwrap().unwrap().balance_cents,
            700
        );

        // The first statement is written before the second one fails.
        let rows = statement("STMTRS", "1", "9.00", &ofx_row("KROGER", "-5.00"));
        conn.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON transactions WHEN NEW.name = 'BOOM'
             BEGIN SELECT RAISE(ABORT, 'boom'); END",
        )
        .unwrap();
        let bad = statement("STMTRS", "2", "9.00", &ofx_row("BOOM", "-5.00"));
        assert!(import_text(&conn, "bad.ofx", &format!("<OFX>{rows}{bad}</OFX>"), None).is_err());
        assert_eq!(db::accounts(&conn).unwrap().len(), 1);
        assert!(db::all_txns(&conn).unwrap().is_empty());
    }
}
