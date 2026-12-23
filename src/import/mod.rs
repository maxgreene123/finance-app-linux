//! File import fallback for history SimpleFIN cannot reach (it keeps ~90 days).

pub mod csv;
pub mod ofx;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{Duration, Local, NaiveDate, Utc};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::categorize::{normalize_merchant, shares_word};
use crate::db;
use crate::model::*;
use crate::sync::{post_process, replace_txn};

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
    /// Tells the rows of one file apart.
    place: usize,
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

/// `parse_money`, also with a decimal comma, such as "-12,50" or "1.234,56". A
/// thousands comma has three digits after it.
fn parse_amount(s: &str) -> Option<Cents> {
    let decimals = s
        .rsplit_once(',')
        .map_or("", |(_, d)| d.trim_end_matches([')', '-', ' ']));
    if matches!(decimals.len(), 1 | 2) && decimals.bytes().all(|b| b.is_ascii_digit()) {
        parse_money(&s.replace('.', "").replace(',', "."))
    } else {
        parse_money(s)
    }
}

/// Text of an OFX file. Most are in Windows-1252 rather than UTF-8.
fn decode_ofx(bytes: &[u8]) -> String {
    // 0x80 to 0x9f; the rest of the code page is the same as Unicode.
    const HIGH: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    std::str::from_utf8(bytes).map_or_else(
        |_| {
            let high: Vec<char> = HIGH.chars().collect();
            let char = |&b: &u8| high.get(usize::from(b.wrapping_sub(0x80)));
            bytes
                .iter()
                .map(|b| char(b).copied().unwrap_or(char::from(*b)))
                .collect()
        },
        str::to_string,
    )
}

fn ofx_rows(txns: Vec<ofx::OfxTxn>) -> Vec<Row> {
    txns.into_iter()
        .map(|t| Row {
            place: t.row,
            id_hint: t.fitid,
            date: t.date,
            amount_cents: t.amount_cents,
            name: t.name,
        })
        .collect()
}

fn csv_rows(txns: Vec<csv::CsvTxn>) -> Vec<Row> {
    let mut seen = HashMap::<String, usize>::new();
    txns.into_iter()
        .map(|t| {
            let key = format!("{}:{}:{}", t.date, t.amount_cents, t.name);
            let n = seen.entry(key.clone()).or_default();
            *n += 1;
            Row {
                place: t.row,
                id_hint: fnv1a(&format!("{key}:{n}")),
                date: t.date,
                amount_cents: t.amount_cents,
                name: t.name,
            }
        })
        .collect()
}

fn by_place(rows: Vec<Row>) -> HashMap<usize, Row> {
    rows.into_iter().map(|r| (r.place, r)).collect()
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
        .map_or("Imported".into(), |s| s.to_string_lossy());
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut accounts: Vec<String> = Vec::new();
    let (mut added, mut skipped) = (0, 0);
    if ofx::looks_like_ofx(&text) {
        let old = ofx::parse_as_0_3_1(&text);
        let old_org = old.first().and_then(|st| st.org.clone());
        let old_balances: HashMap<_, _> = old
            .iter()
            .filter_map(|st| Some((st.acct_id.clone(), st.balance?.0)))
            .collect();
        let old = by_place(ofx_rows(old.into_iter().flat_map(|st| st.txns).collect()));
        let mut statements = ofx::parse(&decode_ofx(&bytes));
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
                let taken = by_number.values().collect();
                ofx_account(&tx, &st, &stem, old_org.as_deref(), taken)?
            };
            let old_balance = old_balances.get(&st.acct_id).copied();
            by_number.insert(st.acct_id, account_id.clone());
            if let (Some((bal, day)), Some(acc)) = (st.balance, db::account(&tx, &account_id)?)
                && acc.item_id.is_none()
            {
                let today = Local::now().date_naive();
                let day = day.map_or(today, |d| d.min(today));
                db::snapshot_balance(&tx, &account_id, day, bal)?;
                // Day of the balance shown, since older files can be imported later.
                let key = format!("balance_date:{account_id}");
                let shown = db::meta_get(&tx, &key)?.and_then(|d| d.parse::<NaiveDate>().ok());
                // 0.3.1 did not store the day. Rows after this statement come from a newer one.
                let newest = match shown {
                    Some(shown) => day >= shown,
                    None => !tx.query_row(
                        "SELECT EXISTS (SELECT 1 FROM transactions WHERE account_id = ?1 AND date > ?2)",
                        rusqlite::params![account_id, day.to_string()],
                        |r| r.get::<_, bool>(0),
                    )?,
                };
                if newest {
                    db::meta_set(&tx, &key, &day.to_string())?;
                    tx.execute(
                        "UPDATE accounts SET balance_cents = ?2 WHERE id = ?1",
                        rusqlite::params![account_id, bal],
                    )?;
                }
                // 0.3.1 kept balances under the day of the import, where they would hide
                // this one in the net worth chart, and read "100,00" as 10000.
                tx.execute(
                    "DELETE FROM balance_history
                     WHERE account_id = ?1 AND date > ?2 AND (?3 OR balance_cents = ?4)",
                    rusqlite::params![
                        account_id,
                        day.to_string(),
                        newest,
                        old_balance.filter(|old| *old != bal)
                    ],
                )?;
            }
            let (a, s) = import_rows(&tx, &account_id, "ofx", ofx_rows(st.txns), &old)?;
            added += a;
            skipped += s;
            if !accounts.contains(&account_id) {
                accounts.push(account_id);
            }
        }
    } else {
        let rows = csv_rows(csv::parse(&text)?);
        // 0.3.1 stored a purchase and its refund as equal rows. Counted purchases first,
        // each keeps its id whatever else the file has.
        let right: HashMap<usize, Cents> = rows.iter().map(|r| (r.place, r.amount_cents)).collect();
        let mut old = csv::parse_as_0_3_1(&text)?;
        old.sort_by_key(|t| right.get(&t.row).copied());
        let old = by_place(csv_rows(old));
        if !rows.is_empty() {
            let account_id = if let Some(t) = target {
                t.to_string()
            } else {
                let id = format!("manual:{}", fnv1a(&stem));
                manual_account(&tx, &id, &stem, "Imported", None, "depository")?;
                id
            };
            (added, skipped) = import_rows(&tx, &account_id, "csv", rows, &old)?;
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
/// else a manual account for its number. `old_org` is the bank's name as 0.3.1 read it.
fn ofx_account(
    conn: &Connection,
    st: &ofx::OfxStatement,
    stem: &str,
    old_org: Option<&str>,
    taken: Vec<&String>,
) -> Result<String> {
    let org = st.org.as_deref().unwrap_or(stem);
    let id_org = old_org.unwrap_or(stem);
    let manual_id = format!("manual:{}", fnv1a(&format!("{id_org}:{:?}", st.acct_id)));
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
///
/// `old` has the rows as 0.3.1 read them. Ids stay the ones that reading gives, since
/// it takes each row by itself: the order of the dates, for one, now depends on the rest
/// of the file. A stored row that still has a misread value gets the right one.
fn import_rows(
    conn: &Connection,
    account_id: &str,
    source: &str,
    rows: Vec<Row>,
    old: &HashMap<usize, Row>,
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
    // Rows from other sources, which have other ids for the same transaction.
    let mut by_amount: HashMap<Cents, Vec<&Txn>> = HashMap::new();
    for e in existing.iter().filter(|e| e.source != source) {
        by_amount.entry(e.amount_cents).or_default().push(e);
    }
    let id_of = |r: &Row| format!("{source}:{account_id}:{}", r.id_hint);
    let ids: HashSet<String> = rows
        .iter()
        .map(|r| id_of(old.get(&r.place).unwrap_or(r)))
        .collect();
    // Rows added with the right values beside the misread ones, from a corrected file.
    let values = |t: &Txn| (t.date, t.amount_cents, t.name.clone());
    let mut twins = Vec::new();
    for r in &rows {
        let twin = db::txn(conn, &id_of(r))?;
        twins.push(twin.filter(|t| values(t) == (r.date, r.amount_cents, r.name.clone())));
    }
    let all_there = twins.iter().all(Option::is_some);

    let (mut added, mut skipped) = (0, 0);
    let mut seen = HashSet::new();
    for (r, twin) in rows.into_iter().zip(twins) {
        let old = old.get(&r.place).unwrap_or(&r);
        let id = id_of(old);
        if !seen.insert(id.clone()) {
            skipped += 1;
            continue;
        }
        let stored = db::txn(conn, &id)?;
        let mut txn = stored.clone().unwrap_or_else(|| Txn {
            id,
            account_id: account_id.to_string(),
            date: r.date,
            name: r.name.clone(),
            merchant_name: None,
            amount_cents: r.amount_cents,
            pending: false,
            category_id: None,
            category_source: CategorySource::None,
            is_transfer: false,
            notes: None,
            source: source.into(),
        });
        if txn.date == old.date {
            txn.date = r.date;
        }
        if txn.amount_cents == old.amount_cents {
            txn.amount_cents = r.amount_cents;
        }
        if txn.name == old.name {
            txn.name.clone_from(&r.name);
        }
        if stored.as_ref().map(values) == Some(values(&txn)) {
            skipped += 1;
            continue;
        }
        // Another date can be another purchase, unless the whole file was added again.
        let mut same = twin.filter(|t| !ids.contains(&t.id) && (all_there || old.date == r.date));
        if same.is_none()
            && let Some(candidates) = by_amount.get_mut(&txn.amount_cents)
        {
            let synced = candidates
                .iter()
                .enumerate()
                .map(|(i, e)| ((e.date - txn.date).num_days().abs(), i))
                // Names can differ between a file and the bank, but then it must be
                // the same day with a word in common, as in `sync::apply`.
                .filter(|(gap, i)| {
                    let e = candidates[*i];
                    *gap <= DEDUPE_DAYS
                        && (same_payee(e, &txn.name)
                            || (*gap == 0 && shares_word(&e.name, &txn.name)))
                })
                .map(|(gap, i)| (!same_payee(candidates[i], &txn.name), gap, i))
                .min();
            same = synced.map(|(_, _, i)| candidates.remove(i).clone());
        }
        if stored.is_none() && same.is_none() {
            added += 1;
        } else {
            skipped += 1;
        }
        match (&stored, same) {
            (Some(stored), Some(same)) => replace_txn(conn, stored, &same)?,
            (None, Some(_)) => {}
            (_, None) => db::upsert_txn(conn, &txn)?,
        }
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
        import_bytes(conn, name, text.as_bytes(), target)
    }

    fn import_bytes(
        conn: &Connection,
        name: &str,
        text: &[u8],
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

    #[test]
    fn decimal_comma_is_not_a_thousands_separator() {
        for (text, cents) in [
            ("-12,50", -1250),
            ("1.234,56", 123456),
            ("(3,5)", -350),
            ("1,234", 123400),
            ("-1,234,567.89", -123456789),
            ("$12", 1200),
        ] {
            assert_eq!(parse_amount(text), Some(cents), "{text}");
        }
        assert_eq!(parse_amount("a,50"), None);

        // Both are legal in OFX.
        let conn = db::open_in_memory().unwrap();
        let text = format!(
            "<OFX>{}</OFX>",
            statement("STMTRS", "1", "100,00", &ofx_row("KROGER", "-12,50"))
        );
        let r = import_text(&conn, "comma.ofx", &text, None).unwrap();
        assert_eq!(db::all_txns(&conn).unwrap()[0].amount_cents, -1250);
        let account = db::account(&conn, &r.account_id).unwrap().unwrap();
        assert_eq!(account.balance_cents, 10000);

        let csv = "Date,Description,Amount\n11/15/2026,KROGER,\"-12,50\"\n";
        assert_eq!(csv::parse(csv).unwrap()[0].amount_cents, -1250);
    }

    #[test]
    fn older_statement_does_not_replace_the_balance() {
        let conn = db::open_in_memory().unwrap();
        let file = |day: &str, balance: &str, row: &str| {
            let text = statement("STMTRS", "1111234", balance, &ofx_row(row, "-5.00"));
            format!("<OFX>{text}</OFX>").replace("20261117", day)
        };
        let import = |name: &str, text: &str| import_text(&conn, name, text, None).unwrap();
        let id = import("nov.qfx", &file("20261117", "10.00", "NOV")).account_id;
        import("oct.qfx", &file("20261017", "99.00", "OCT"));
        let balance = || db::account(&conn, &id).unwrap().unwrap().balance_cents;
        assert_eq!(balance(), 1000);
        import("dec.qfx", &file("20261217", "20.00", "DEC"));
        assert_eq!(balance(), 2000);

        let mut stmt = conn
            .prepare("SELECT date, balance_cents FROM balance_history ORDER BY date")
            .unwrap();
        let history: Vec<(String, Cents)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            history,
            [
                ("2026-10-17".to_string(), 9900),
                ("2026-11-17".to_string(), 1000),
                ("2026-12-17".to_string(), 2000)
            ]
        );
    }

    #[test]
    fn newer_statement_replaces_a_balance_imported_by_0_3_1() {
        let conn = db::open_in_memory().unwrap();
        let file = |day: &str, balance: &str, row: &str| {
            let text = statement("STMTRS", "1111234", balance, &ofx_row(row, "-5.00"));
            format!("<OFX>{text}</OFX>").replace("20261117", day)
        };
        let import = |name: &str, text: &str| import_text(&conn, name, text, None).unwrap();
        let day = |s: &str| s.parse::<NaiveDate>().unwrap();
        let id = import("oct-0.3.1.qfx", &file("20261031", "1000.00", "OCT")).account_id;
        // What 0.3.1 left when October was imported on 20 December.
        conn.execute_batch("DELETE FROM balance_history; DELETE FROM meta")
            .unwrap();
        db::snapshot_balance(&conn, &id, day("2026-12-20"), 100000).unwrap();

        let balance = || db::account(&conn, &id).unwrap().unwrap().balance_cents;
        let net_worth = |on: &str| {
            let accounts = db::accounts(&conn).unwrap();
            let history = db::balance_history(&conn).unwrap();
            let (from, today) = (day("2026-10-01"), day("2026-12-23"));
            let series = crate::reports::net_worth_series(&accounts, &[], &history, from, today);
            series.iter().find(|p| p.date == day(on)).unwrap().cents
        };
        import("nov-0.3.1.qfx", &file("20261130", "2000.00", "NOV"));
        assert_eq!(balance(), 200000);
        for on in ["2026-11-30", "2026-12-20", "2026-12-22", "2026-12-23"] {
            assert_eq!(net_worth(on), 200000, "{on}");
        }
        import("oct-0.3.1.qfx", &file("20261031", "1000.00", "OCT"));
        assert_eq!(balance(), 200000);
        assert_eq!(net_worth("2026-11-29"), 100000);
        assert_eq!(net_worth("2026-12-22"), 200000);
    }

    #[test]
    fn misread_balance_leaves_the_history() {
        let conn = db::open_in_memory().unwrap();
        let file = |day: &str, balance: &str, row: &str| {
            let text = statement("STMTRS", "1111234", balance, &ofx_row(row, "-5,00"));
            format!("<OFX>{text}</OFX>").replace("20261117", day)
        };
        let import = |name: &str, text: &str| import_text(&conn, name, text, None).unwrap();
        let (oct, nov) = (
            file("20261031", "1000,00", "OCT"),
            file("20261130", "2000,00", "NOV"),
        );
        let id = import("oct-comma.qfx", &oct).account_id;
        // 0.3.1 imported each a few days after it was made.
        conn.execute_batch("DELETE FROM balance_history; DELETE FROM meta")
            .unwrap();
        for (day, cents) in [("2026-11-05", 10000000), ("2026-12-05", 20000000)] {
            db::snapshot_balance(&conn, &id, day.parse().unwrap(), cents).unwrap();
        }
        import("nov-comma.qfx", &nov);
        import("oct-comma.qfx", &oct);
        let history: Vec<(String, Cents)> = db::balance_history(&conn)
            .unwrap()
            .into_iter()
            .map(|p| (p.date.to_string(), p.cents))
            .collect();
        assert_eq!(
            history,
            [
                ("2026-10-31".to_string(), 100000),
                ("2026-11-30".to_string(), 200000)
            ]
        );
    }

    /// Adds a row as Finance 0.3.1 did, with a category and a note set on it. `key` is
    /// what it made the id of.
    fn row_of_0_3_1(
        conn: &Connection,
        source: &str,
        key: &str,
        date: &str,
        name: &str,
        amt: Cents,
    ) {
        let hint = if source == "csv" {
            fnv1a(key)
        } else {
            key.to_string()
        };
        let mut t = db::sample_txn(&format!("{source}:chk:{hint}"), "chk", date, name, amt);
        t.source = source.into();
        db::upsert_txn(conn, &t).unwrap();
        let category = db::category_id(conn, "Pets").unwrap();
        db::set_txn_category(conn, &t.id, category, CategorySource::User).unwrap();
        db::set_txn_note(conn, &t.id, &format!("note on {key}")).unwrap();
    }

    fn checking() -> Connection {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &db::sample_account("chk", "depository", 0)).unwrap();
        conn
    }

    /// Date, amount, name and note of every row, in order.
    fn listed(conn: &Connection) -> Vec<(String, Cents, String, String)> {
        let mut rows: Vec<_> = db::all_txns(conn)
            .unwrap()
            .into_iter()
            .map(|t| {
                let note = t.notes.unwrap_or_default();
                // The category and the note stay together.
                assert_eq!(!note.is_empty(), t.category_source == CategorySource::User);
                (t.date.to_string(), t.amount_cents, t.name, note)
            })
            .collect();
        rows.sort();
        rows
    }

    fn row(date: &str, amt: Cents, name: &str, note: &str) -> (String, Cents, String, String) {
        (date.into(), amt, name.into(), note.into())
    }

    const MINT: &str = "Date,Description,Amount,Transaction Type\n\
                        11/15/2026,KROGER,54.21,debit\n\
                        11/15/2026,KROGER,54.21,credit\n\
                        11/16/2026,KROGER,9.00,debit\n";

    #[test]
    fn rows_0_3_1_misread_are_corrected_in_place() {
        // Mint: 0.3.1 had no use for the type, so the purchase and its refund were equal.
        let conn = checking();
        for (key, date, amt) in [
            ("2026-11-15:5421:KROGER:1", "2026-11-15", 5421),
            ("2026-11-15:5421:KROGER:2", "2026-11-15", 5421),
            ("2026-11-16:900:KROGER:1", "2026-11-16", 900),
        ] {
            row_of_0_3_1(&conn, "csv", key, date, "KROGER", amt);
        }
        let mint = [
            row(
                "2026-11-15",
                -5421,
                "KROGER",
                "note on 2026-11-15:5421:KROGER:1",
            ),
            row(
                "2026-11-15",
                5421,
                "KROGER",
                "note on 2026-11-15:5421:KROGER:2",
            ),
            row(
                "2026-11-16",
                -900,
                "KROGER",
                "note on 2026-11-16:900:KROGER:1",
            ),
        ];
        for _ in 0..2 {
            let r = import_text(&conn, "mint.csv", MINT, Some("chk")).unwrap();
            assert_eq!((r.added, r.skipped), (0, 3));
            assert_eq!(listed(&conn), mint);
        }

        // Decimal comma. The first two were 1250.00 and 125000.00 to 0.3.1, and the last
        // one was unreadable.
        let conn = checking();
        let key = "2026-11-15:-125000:RENT:1";
        row_of_0_3_1(&conn, "csv", key, "2026-11-15", "RENT", -125000);
        let key = "2026-11-15:-12500000:RENT:1";
        row_of_0_3_1(&conn, "csv", key, "2026-11-15", "RENT", -12500000);
        let comma = "Date,Description,Amount\n11/15/2026,RENT,\"-12,50\"\n\
                     11/15/2026,RENT,\"-1250,00\"\n11/15/2026,RENT,\"-1.234.567,89\"\n";
        for added in [1, 0] {
            let r = import_text(&conn, "comma.csv", comma, Some("chk")).unwrap();
            assert_eq!((r.added, r.skipped), (added, 3 - added));
            assert_eq!(
                listed(&conn),
                [
                    row("2026-11-15", -123456789, "RENT", ""),
                    row(
                        "2026-11-15",
                        -125000,
                        "RENT",
                        "note on 2026-11-15:-12500000:RENT:1"
                    ),
                    row(
                        "2026-11-15",
                        -1250,
                        "RENT",
                        "note on 2026-11-15:-125000:RENT:1"
                    ),
                ]
            );
        }

        // OFX, without and with a FITID.
        let conn = checking();
        for (key, name, amt) in [
            ("2026-11-15:-500:MCDONALD&#39;S", "MCDONALD&#39;S", -500),
            ("2026-11-15:-500:MCDONALD&#39;S:2", "MCDONALD&#39;S", -500),
            ("2026-11-15:-600:CAF\u{FFFD}", "CAF\u{FFFD}", -600),
            ("F1", "KROGER", -125000),
        ] {
            row_of_0_3_1(&conn, "ofx", key, "2026-11-15", name, amt);
        }
        let rows = ofx_row("MCDONALD&#39;S", "-5.00").repeat(2)
            + &ofx_row("CAF~", "-6.00")
            + &ofx_row("KROGER", "-12,50").replace("<NAME>", "<FITID>F1<NAME>");
        let text = format!("<OFX>{}</OFX>", statement("STMTRS", "1", "0", &rows));
        let bytes: Vec<u8> = text
            .bytes()
            .map(|b| if b == b'~' { 0xc9 } else { b })
            .collect();
        for _ in 0..2 {
            let r = import_bytes(&conn, "names.ofx", &bytes, Some("chk")).unwrap();
            assert_eq!((r.added, r.skipped), (0, 4));
            assert_eq!(
                listed(&conn),
                [
                    row("2026-11-15", -1250, "KROGER", "note on F1"),
                    row(
                        "2026-11-15",
                        -600,
                        "CAFÉ",
                        "note on 2026-11-15:-600:CAF\u{FFFD}"
                    ),
                    row(
                        "2026-11-15",
                        -500,
                        "MCDONALD'S",
                        "note on 2026-11-15:-500:MCDONALD&#39;S"
                    ),
                    row(
                        "2026-11-15",
                        -500,
                        "MCDONALD'S",
                        "note on 2026-11-15:-500:MCDONALD&#39;S:2"
                    ),
                ]
            );
        }
    }

    #[test]
    fn day_first_files_overlap_without_duplicates() {
        let file = |days: &[&str]| {
            let rows = days.iter().map(|d| format!("{d},SHOP,-3.50\n"));
            format!("Date,Description,Amount\n{}", rows.collect::<String>())
        };
        let dates = |conn: &Connection| -> Vec<(String, String)> {
            listed(conn).into_iter().map(|r| (r.0, r.3)).collect()
        };
        let import = |conn: &Connection, days: &[&str]| {
            let r = import_text(conn, "days.csv", &file(days), Some("chk")).unwrap();
            (r.added, r.skipped)
        };
        let old = |conn: &Connection, date: &str| {
            row_of_0_3_1(
                conn,
                "csv",
                &format!("{date}:-350:SHOP:1"),
                date,
                "SHOP",
                -350,
            );
        };
        let pair = |date: &str, note: &str| (date.to_string(), note.to_string());
        let (may, nov) = (["11/05/2026", "13/05/2026"], ["05/11/2026", "15/11/2026"]);

        // 0.3.1 left out 15 November and dated the 5th 11 May, where May has a row too,
        // which it dated 5 November.
        for had_may in [false, true] {
            let conn = checking();
            old(&conn, "2026-05-11");
            let mut note = "";
            if had_may {
                old(&conn, "2026-11-05");
                note = "note on 2026-11-05:-350:SHOP:1";
            }
            let had = usize::from(had_may);
            assert_eq!(import(&conn, &may), (2 - had, had));
            assert_eq!(import(&conn, &nov), (1, 1));
            let all = [
                pair("2026-05-11", note),
                pair("2026-05-13", ""),
                pair("2026-11-05", "note on 2026-05-11:-350:SHOP:1"),
                pair("2026-11-15", ""),
            ];
            for _ in 0..2 {
                assert_eq!(dates(&conn), all);
                assert_eq!(import(&conn, &may), (0, 2));
                assert_eq!(import(&conn, &nov), (0, 2));
            }
            // The first days of a month alone can't show that the day is first.
            assert_eq!(import(&conn, &nov[..1]), (0, 1));
            assert_eq!(dates(&conn), all);
        }

        // Both in one file, which 0.3.1 read the other way round.
        let conn = checking();
        old(&conn, "2026-05-11");
        old(&conn, "2026-11-05");
        for added in [2, 0] {
            assert_eq!(import(&conn, &[may, nov].concat()), (added, 4 - added));
            assert_eq!(
                dates(&conn),
                [
                    pair("2026-05-11", "note on 2026-11-05:-350:SHOP:1"),
                    pair("2026-05-13", ""),
                    pair("2026-11-05", "note on 2026-05-11:-350:SHOP:1"),
                    pair("2026-11-15", ""),
                ]
            );
        }

        // Two digits for the year, last and first. 0.3.1 read a day in the year 15 or 26.
        for (days, old_date) in [
            (["05-11-26", "15-11-26"], "0015-11-26"),
            (["26-11-05", "26-11-15"], "0026-11-15"),
        ] {
            let conn = checking();
            old(&conn, old_date);
            import(&conn, &days);
            assert_eq!(import(&conn, &days), (0, 2));
            let note = format!("note on {old_date}:-350:SHOP:1");
            let expected = [pair("2026-11-05", ""), pair("2026-11-15", &note)];
            assert_eq!(dates(&conn), expected, "{days:?}");
        }
    }

    #[test]
    fn row_already_added_beside_the_misread_one_is_kept_once() {
        // The purchase was added again with the right amount, the refund was not.
        let conn = checking();
        for (key, amt) in [
            ("2026-11-15:5421:KROGER:1", 5421),
            ("2026-11-15:5421:KROGER:2", 5421),
            ("2026-11-16:900:KROGER:1", 900),
        ] {
            row_of_0_3_1(&conn, "csv", key, &key[..10], "KROGER", amt);
        }
        for (key, amt) in [
            ("2026-11-15:-5421:KROGER:1", -5421),
            ("2026-11-16:-900:KROGER:1", -900),
        ] {
            let id = format!("csv:chk:{}", fnv1a(key));
            let mut t = db::sample_txn(&id, "chk", &key[..10], "KROGER", amt);
            t.source = "csv".into();
            db::upsert_txn(&conn, &t).unwrap();
        }
        for _ in 0..2 {
            let r = import_text(&conn, "beside.csv", MINT, Some("chk")).unwrap();
            assert_eq!((r.added, r.skipped), (0, 3));
            assert_eq!(
                listed(&conn),
                [
                    row(
                        "2026-11-15",
                        -5421,
                        "KROGER",
                        "note on 2026-11-15:5421:KROGER:1"
                    ),
                    row(
                        "2026-11-15",
                        5421,
                        "KROGER",
                        "note on 2026-11-15:5421:KROGER:2"
                    ),
                    row(
                        "2026-11-16",
                        -900,
                        "KROGER",
                        "note on 2026-11-16:900:KROGER:1"
                    ),
                ]
            );
        }

        // Every row of a day-first file.
        let conn = checking();
        row_of_0_3_1(
            &conn,
            "csv",
            "2026-05-11:-350:SHOP:1",
            "2026-05-11",
            "SHOP",
            -350,
        );
        for date in ["2026-11-05", "2026-11-15"] {
            let id = format!("csv:chk:{}", fnv1a(&format!("{date}:-350:SHOP:1")));
            let mut t = db::sample_txn(&id, "chk", date, "SHOP", -350);
            t.source = "csv".into();
            db::upsert_txn(&conn, &t).unwrap();
        }
        let text = "Date,Description,Amount\n05/11/2026,SHOP,-3.50\n15/11/2026,SHOP,-3.50\n";
        for _ in 0..2 {
            let r = import_text(&conn, "beside-days.csv", text, Some("chk")).unwrap();
            assert_eq!((r.added, r.skipped), (0, 2));
            assert_eq!(
                listed(&conn),
                [
                    row("2026-11-05", -350, "SHOP", "note on 2026-05-11:-350:SHOP:1"),
                    row("2026-11-15", -350, "SHOP", ""),
                ]
            );
        }
    }

    #[test]
    fn corrected_row_the_bank_also_sent_goes() {
        let conn = checking();
        let mut synced = db::sample_txn("sfin_1", "chk", "2026-11-15", "KROGER #12", -5421);
        synced.source = "simplefin".into();
        db::upsert_txn(&conn, &synced).unwrap();
        // The wrong sign kept 0.3.1 from seeing that they are the same.
        let key = "2026-11-15:5421:KROGER:1";
        row_of_0_3_1(&conn, "csv", key, "2026-11-15", "KROGER", 5421);
        for _ in 0..2 {
            let mint = MINT.lines().take(2).collect::<Vec<_>>().join("\n");
            let r = import_text(&conn, "bank.csv", &mint, Some("chk")).unwrap();
            assert_eq!((r.added, r.skipped), (0, 1));
            let note = "note on 2026-11-15:5421:KROGER:1";
            assert_eq!(
                listed(&conn),
                [row("2026-11-15", -5421, "KROGER #12", note)]
            );
        }
    }

    #[test]
    fn ofx_in_windows_1252_keeps_its_letters() {
        assert_eq!(decode_ofx(b"CAF\xc9 JOE\x92S \x80"), "CAFÉ JOE’S €");
        assert_eq!(decode_ofx("CAFÉ".as_bytes()), "CAFÉ");
    }

    #[test]
    fn older_statement_after_an_update_leaves_the_balances_of_0_3_1() {
        let conn = db::open_in_memory().unwrap();
        let file = |day: &str, balance: &str, row: &str| {
            let text = statement("STMTRS", "1111234", balance, &ofx_row(row, "-5.00"));
            format!("<OFX>{text}</OFX>")
                .replace("20261117", day)
                .replace("20261115", day)
        };
        let import = |name: &str, text: &str| import_text(&conn, name, text, None).unwrap();
        let id = import("oct-old.qfx", &file("20261031", "2000.00", "OCT")).account_id;
        import("nov-old.qfx", &file("20261130", "3000.00", "NOV"));
        // 0.3.1 did not store the day of the balance.
        conn.execute_batch("DELETE FROM meta").unwrap();
        import("aug-old.qfx", &file("20260831", "500.00", "AUG"));
        assert_eq!(
            db::account(&conn, &id).unwrap().unwrap().balance_cents,
            300000
        );
        let history: Vec<Cents> = db::balance_history(&conn)
            .unwrap()
            .iter()
            .map(|p| p.cents)
            .collect();
        assert_eq!(history, [50000, 200000, 300000]);
    }

    #[test]
    fn refund_of_the_same_day_in_a_later_export_is_kept() {
        let conn = checking();
        let head = "Date,Description,Amount,Transaction Type\n";
        let (buy, refund) = (
            "11/15/2026,KROGER,54.21,debit\n",
            "11/15/2026,KROGER,54.21,credit\n",
        );
        import_text(&conn, "noon.csv", &format!("{head}{buy}"), Some("chk")).unwrap();
        import_text(
            &conn,
            "night.csv",
            &format!("{head}{refund}{buy}"),
            Some("chk"),
        )
        .unwrap();
        let mut amounts: Vec<Cents> = db::all_txns(&conn)
            .unwrap()
            .iter()
            .map(|t| t.amount_cents)
            .collect();
        amounts.sort();
        assert_eq!(amounts, [-5421, 5421]);
    }
}
