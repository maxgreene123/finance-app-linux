//! SimpleFIN into SQLite, then transfer detection and categorization.

use std::collections::HashSet;

use anyhow::Result;
use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use rusqlite::Connection;

use crate::model::*;
use crate::simplefin::{self, AccountSet, Bridge, BridgeError, SAccount, STxn};
use crate::{categorize, db, secrets, transfers};

/// Days re-fetched before the last sync, for late posts and pending → posted.
const OVERLAP_DAYS: i64 = 7;
const PENDING_MATCH_DAYS: i64 = 7;
/// Same tolerance as file imports use against synced rows.
const IMPORT_MATCH_DAYS: i64 = 2;
/// A hold with the same name as its posted row can post this much later.
const PENDING_NAMED_DAYS: i64 = 30;
/// Set once rows imported before bank sync deduped them were checked.
const META_IMPORT_CLEANUP: &str = "import_cleanup";

#[derive(Debug, Default)]
pub struct SyncReport {
    pub accounts: usize,
    pub updated: usize,
    pub errors: Vec<String>,
}

impl SyncReport {
    pub fn summary(&self) -> String {
        let mut parts = vec![format!(
            "{} accounts · {} transactions updated",
            self.accounts, self.updated
        )];
        parts.extend(self.errors.iter().cloned());
        parts.join(" · ")
    }
}

fn unix_date(ts: i64) -> Option<NaiveDate> {
    (ts > 0)
        .then(|| DateTime::from_timestamp(ts, 0))
        .flatten()
        .map(|d| d.with_timezone(&Local).date_naive())
}

pub fn item_id(a: &SAccount) -> String {
    format!("sfin:{}", a.org.key())
}

pub fn account_id(a: &SAccount) -> String {
    format!("sfin:{}", a.id)
}

/// SimpleFIN has no account types: guess from names and balance sign.
pub fn guess_kind(name: &str, institution: &str, balance: Cents) -> &'static str {
    let n = name.to_lowercase();
    let inst = institution.to_lowercase();
    let brokerage = [
        "investments",
        "brokerage",
        "vanguard",
        "schwab",
        "robinhood",
        "etrade",
        "e*trade",
    ]
    .iter()
    .any(|w| inst.contains(w));
    let has = |words: &[&str]| words.iter().any(|w| n.contains(w));
    if has(&[
        "brokerage",
        "ira",
        "401k",
        "401(k)",
        "roth",
        "invest",
        "hsa",
        "529",
    ]) {
        "investment"
    } else if has(&[
        "card",
        "credit",
        "visa",
        "mastercard",
        "amex",
        "platinum",
        "sapphire",
        "quicksilver",
        "venture",
        "discover it",
        "freedom",
    ]) {
        "credit"
    } else if has(&["loan", "mortgage", "auto"]) {
        "loan"
    } else if brokerage {
        "investment"
    } else if has(&["checking", "savings"]) {
        // Overdrawn, not a card.
        "depository"
    } else if balance < 0 {
        "credit"
    } else {
        "depository"
    }
}

/// Banks put the last digits in the name: "Blue Cash Everyday® (1009)",
/// "Clear Access Banking ...2213 (2213)". Returns (clean name, mask).
pub fn split_mask(name: &str) -> (String, Option<String>) {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?:\s*(?:\.{2,}|x+|\*+)\d{3,4}|\s*\((?:\.{2,}|x+|\*+)?\d{3,4}\))+\s*$")
            .unwrap()
    });
    let digits = |s: &str| -> String {
        let d: String = s.chars().filter(char::is_ascii_digit).collect();
        d[d.len().saturating_sub(4)..].to_string()
    };
    match re.find(name) {
        Some(m) if m.start() > 0 => {
            let tail = &name[m.start()..];
            let last = tail
                .rsplit(|c: char| !c.is_ascii_digit())
                .find(|t| !t.is_empty())
                .map(digits);
            (name[..m.start()].trim_end().to_string(), last)
        }
        _ => (name.to_string(), None),
    }
}

fn to_txn(account: &str, t: &STxn, today: NaiveDate) -> Option<Txn> {
    let date = unix_date(t.posted)
        .or_else(|| t.transacted_at.and_then(unix_date))
        .unwrap_or(today);
    let payee = t.payee.clone().filter(|p| !p.trim().is_empty());
    Some(Txn {
        id: format!("{account}:{}", t.id),
        account_id: account.to_string(),
        date,
        name: if t.description.trim().is_empty() {
            payee.clone().or_else(|| t.memo.clone()).unwrap_or_default()
        } else {
            t.description.clone()
        },
        merchant_name: payee,
        amount_cents: simplefin::amount_cents(&t.amount)?,
        pending: t.pending || t.posted == 0,
        category_id: None,
        category_source: CategorySource::None,
        is_transfer: false,
        notes: None,
        source: "simplefin".into(),
    })
}

fn same_merchant(a: &Txn, b: &Txn) -> bool {
    let names = |t: &Txn| -> Vec<String> {
        [Some(&t.name), t.merchant_name.as_ref()]
            .into_iter()
            .flatten()
            .map(|n| categorize::normalize_merchant(n))
            .filter(|n| !n.is_empty())
            .collect()
    };
    let b = names(b);
    names(a).iter().any(|x| {
        b.iter()
            .any(|y| x.contains(y.as_str()) || y.contains(x.as_str()))
    })
}

/// Pairs rows of equal amount within `days`, each used once: name matches
/// first, then nearest date. Returns indexes into `old` and `new`. `allow`
/// decides if a pair with different names may match, given its indexes and
/// days apart.
fn pair_up(
    old: &[Txn],
    new: &[Txn],
    days: i64,
    allow: impl Fn(usize, usize, i64) -> bool,
) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    for (i, o) in old.iter().enumerate() {
        for (j, n) in new.iter().enumerate() {
            let apart = (n.date - o.date).num_days().abs();
            let other_name = !same_merchant(o, n);
            if n.amount_cents == o.amount_cents
                && apart <= days
                && (!other_name || allow(i, j, apart))
            {
                pairs.push((other_name, apart, i, j));
            }
        }
    }
    pairs.sort_unstable();
    let (mut used_old, mut used_new) = (HashSet::new(), HashSet::new());
    pairs.retain(|&(_, _, i, j)| {
        let free = !used_old.contains(&i) && !used_new.contains(&j);
        if free {
            used_old.insert(i);
            used_new.insert(j);
        }
        free
    });
    pairs.into_iter().map(|(_, _, i, j)| (i, j)).collect()
}

/// Deletes `old`, moving its user category and notes to `new_id`.
fn replace_txn(conn: &Connection, old: &Txn, new_id: &str) -> Result<()> {
    if old.category_source == CategorySource::User {
        db::set_txn_category(conn, new_id, old.category_id, CategorySource::User)?;
    }
    if old.notes.is_some() {
        conn.execute(
            "UPDATE transactions SET notes = ?2 WHERE id = ?1",
            rusqlite::params![new_id, old.notes],
        )?;
    }
    db::delete_txn(conn, &old.id)
}

/// Writes one `/accounts` response. Pending rows the Bridge dropped are
/// deleted; their user category and notes move to the posted replacement.
/// Without one, a row carrying either waits `PENDING_MATCH_DAYS` for it.
/// New posted rows replace the same transaction imported from a file.
pub fn apply(
    conn: &Connection,
    set: &AccountSet,
    window_start: NaiveDate,
    today: NaiveDate,
) -> Result<SyncReport> {
    let messages = set.messages();
    let mut report = SyncReport {
        errors: messages.clone(),
        ..Default::default()
    };
    let now = Utc::now().to_rfc3339();
    let earliest = earliest_start(today);
    // Immediate: a read that later writes fails at once if another connection wrote.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // Older versions kept a file's copy of a transaction the bank sent later.
    let cleanup = db::meta_get(&tx, META_IMPORT_CLEANUP)?.is_none();

    let mut institutions: Vec<String> = db::items(&tx)?
        .into_iter()
        .map(|i| i.institution_name)
        .chain(set.accounts.iter().map(|a| a.org.display_name()))
        .collect();
    institutions
        .iter_mut()
        .for_each(|name| *name = name.to_lowercase());
    // An error that names no bank could be about any of them.
    let unattributed = messages.iter().any(|e| {
        let e = e.to_lowercase();
        !institutions.iter().any(|name| e.contains(name.as_str()))
    });

    for a in &set.accounts {
        let item = item_id(a);
        let institution = a.org.display_name();
        db::upsert_item(&tx, &item, a.org.domain.as_deref(), &institution)?;
        let problem = messages
            .iter()
            .find(|e| e.to_lowercase().contains(&institution.to_lowercase()))
            .cloned();
        tx.execute(
            "UPDATE items SET last_sync = COALESCE(?2, last_sync), status = ?3, error = ?4 WHERE item_id = ?1",
            rusqlite::params![
                item,
                (problem.is_none() && !unattributed).then_some(&now),
                if problem.is_some() { "error" } else { "ok" },
                problem
            ],
        )?;

        let id = account_id(a);
        let parsed_balance = simplefin::amount_cents(&a.balance);
        let balance = match parsed_balance {
            Some(b) => b,
            None => {
                report.errors.push(format!(
                    "{institution} {}: balance not updated, could not read it",
                    a.name
                ));
                db::account(&tx, &id)?.map_or(0, |old| old.balance_cents)
            }
        };
        let kind = guess_kind(&a.name, &institution, balance).to_string();
        let (name, mask) = split_mask(&a.name);
        db::upsert_account(
            &tx,
            &Account {
                id: id.clone(),
                item_id: Some(item.clone()),
                institution: institution.clone(),
                name,
                mask,
                kind,
                balance_cents: balance,
                available_cents: a
                    .available_balance
                    .as_ref()
                    .and_then(simplefin::amount_cents),
                currency: a
                    .currency
                    .clone()
                    .filter(|c| c.len() == 3)
                    .unwrap_or_else(|| "USD".into()),
                hidden: false,
                updated_at: Some(now.clone()),
            },
        )?;
        if parsed_balance.is_some() {
            db::snapshot_balance(&tx, &id, today, balance)?;
        }
        report.accounts += 1;

        let mut seen = HashSet::new();
        let mut posted_new = Vec::new();
        let mut unreadable = 0;
        for t in &a.transactions {
            seen.insert(format!("{id}:{}", t.id));
            let Some(txn) = to_txn(&id, t, today) else {
                unreadable += 1;
                continue;
            };
            if !txn.pending && db::txn(&tx, &txn.id)?.is_none() {
                posted_new.push(txn.clone());
            }
            db::upsert_txn(&tx, &txn)?;
            report.updated += 1;
        }

        if unreadable > 0 {
            report.errors.push(format!(
                "{institution} {}: skipped {unreadable} transactions with unreadable amounts",
                a.name
            ));
        }

        let rows = db::txns_for_account_between(
            &tx,
            &id,
            NaiveDate::default(),
            today + Duration::days(IMPORT_MATCH_DAYS),
        )?;
        let imported: Vec<Txn> = rows
            .iter()
            .filter(|t| t.source == "ofx" || t.source == "csv")
            .cloned()
            .collect();
        // A file and the bank can name one purchase differently, but then it must
        // be the same day with a word in common: an equal amount is often another
        // purchase, such as two fares.
        let mut taken = HashSet::new();
        let targets: Vec<Txn> = if cleanup {
            rows.iter()
                .filter(|t| !t.pending && t.source == "simplefin")
                .cloned()
                .collect()
        } else {
            posted_new.clone()
        };
        let same_day = |i: usize, j: usize, apart: i64| {
            apart == 0 && categorize::shares_word(&imported[i].name, &targets[j].name)
        };
        for (i, j) in pair_up(&imported, &targets, IMPORT_MATCH_DAYS, same_day) {
            let kept = &targets[j];
            // What was set on the bank's row stays.
            if kept.category_source == CategorySource::User || kept.notes.is_some() {
                db::delete_txn(&tx, &imported[i].id)?;
            } else {
                replace_txn(&tx, &imported[i], &kept.id)?;
            }
            taken.insert(kept.id.clone());
        }

        // A bank that reported an error sent no pending rows; that is not news.
        if problem.is_some() {
            continue;
        }
        // The posted row can arrive a sync before the pending one is dropped, so
        // rows already stored count too, if nothing was set on them and the name fits.
        let mut posted: Vec<Txn> = posted_new
            .iter()
            .filter(|t| !taken.contains(&t.id))
            .cloned()
            .collect();
        let fresh = posted.len();
        posted.extend(
            rows.iter()
                .filter(|t| {
                    !t.pending
                        && t.source == "simplefin"
                        && t.category_source != CategorySource::User
                        && t.notes.is_none()
                        && seen.contains(&t.id)
                        && !taken.contains(&t.id)
                        && !posted_new.iter().any(|p| p.id == t.id)
                })
                .cloned(),
        );
        let (edited, plain): (Vec<Txn>, Vec<Txn>) = rows
            .into_iter()
            .filter(|t| t.pending && t.source == "simplefin" && !seen.contains(&t.id))
            // Rows before `earliest` can no longer be requested.
            .filter(|t| t.date >= window_start || t.date < earliest)
            .partition(|t| t.category_source == CategorySource::User || t.notes.is_some());
        for old in plain {
            db::delete_txn(&tx, &old.id)?;
        }
        let pairs = pair_up(&edited, &posted, PENDING_NAMED_DAYS, |_, j, apart| {
            j < fresh && apart <= PENDING_MATCH_DAYS
        });
        for &(i, j) in &pairs {
            replace_txn(&tx, &edited[i], &posted[j].id)?;
        }
        for (i, old) in edited.iter().enumerate() {
            let expired = (today - old.date).num_days() > PENDING_MATCH_DAYS;
            if expired && !pairs.iter().any(|p| p.0 == i) {
                db::delete_txn(&tx, &old.id)?;
            }
        }
    }
    if cleanup {
        db::meta_set(&tx, META_IMPORT_CLEANUP, "1")?;
    }
    tx.commit()?;
    Ok(report)
}

fn earliest_start(today: NaiveDate) -> NaiveDate {
    today - Duration::days(simplefin::MAX_WINDOW_DAYS)
}

/// Day a sync time falls on here.
fn synced_on(time: Option<&str>) -> Option<NaiveDate> {
    let time = DateTime::parse_from_rfc3339(time?).ok()?;
    Some(time.with_timezone(&Local).date_naive())
}

/// First day to request for a bank last synced at `time`; never synced is `earliest`.
fn start_after(time: Option<&str>, earliest: NaiveDate) -> NaiveDate {
    synced_on(time).map_or(earliest, |day| day - Duration::days(OVERLAP_DAYS))
}

/// First day to request: `OVERLAP_DAYS` before the bank that synced longest
/// ago, or the oldest pending row if earlier, within `MAX_WINDOW_DAYS`. A bank
/// without an error that the others have left behind was removed on the Bridge
/// and does not count; `sync_with` fetches again if it comes back.
pub fn window_start(conn: &Connection, today: NaiveDate) -> Result<NaiveDate> {
    let earliest = earliest_start(today);
    let items = db::items(conn)?;
    let newest = items
        .iter()
        .filter_map(|i| synced_on(i.last_sync.as_deref()))
        .max();
    let removed = |i: &Item| {
        i.status == "ok"
            && synced_on(i.last_sync.as_deref())
                .zip(newest)
                .is_some_and(|(day, newest)| (newest - day).num_days() > 1)
    };
    let last = match items
        .iter()
        .filter(|i| !removed(i))
        .map(|i| start_after(i.last_sync.as_deref(), earliest))
        .min()
    {
        Some(oldest) => oldest,
        None => start_after(db::meta_get(conn, "last_sync")?.as_deref(), earliest),
    };
    let pending = conn
        .query_row(
            "SELECT MIN(date) FROM transactions WHERE pending = 1 AND source = 'simplefin'",
            [],
            |r| r.get::<_, Option<String>>(0),
        )?
        .and_then(|d| d.parse::<NaiveDate>().ok());
    Ok(pending.map_or(last, |d| d.min(last)).max(earliest))
}

fn midnight_ts(date: NaiveDate) -> i64 {
    let midnight = date.and_time(chrono::NaiveTime::MIN);
    midnight
        .and_local_timezone(Local)
        .earliest()
        .map_or_else(|| midnight.and_utc().timestamp(), |d| d.timestamp())
}

/// Syncs every bank connected on the Bridge, then recomputes transfers and categories.
pub fn sync_all(conn: &Connection, bridge: &Bridge) -> Result<SyncReport> {
    sync_with(conn, Local::now().date_naive(), |start| {
        bridge.accounts(start)
    })
}

/// `sync_all` with `fetch` returning the data since a unix time. An account
/// not seen before is fetched again from the earliest day, and a bank that
/// came back from the day it needs.
fn sync_with(
    conn: &Connection,
    today: NaiveDate,
    fetch: impl Fn(i64) -> Result<AccountSet, BridgeError>,
) -> Result<SyncReport> {
    let request = |start: NaiveDate| -> Result<AccountSet> {
        fetch(midnight_ts(start)).or_else(|e| {
            if matches!(e, BridgeError::Revoked | BridgeError::PaymentRequired) {
                conn.execute(
                    "UPDATE items SET status = 'relink', error = ?1",
                    [e.to_string()],
                )?;
            }
            Err(e.into())
        })
    };
    let mut start = window_start(conn, today)?;
    let mut set = request(start)?;
    let earliest = earliest_start(today);
    if start > earliest {
        let known: HashSet<String> = db::accounts(conn)?.into_iter().map(|a| a.id).collect();
        let items = db::items(conn)?;
        let needed = set
            .accounts
            .iter()
            .map(|a| {
                let item = item_id(a);
                match items.iter().find(|i| i.item_id == item) {
                    Some(i) if known.contains(&account_id(a)) => {
                        start_after(i.last_sync.as_deref(), earliest)
                    }
                    _ => earliest,
                }
            })
            .min();
        if let Some(needed) = needed.map(|day| day.max(earliest))
            && needed < start
        {
            start = needed;
            set = request(start)?;
        }
    }
    let report = apply(conn, &set, start, today)?;
    db::meta_set(conn, "last_sync", &Utc::now().to_rfc3339())?;
    post_process(conn)?;
    Ok(report)
}

/// Claims a setup token, saves the access URL to the keychain, and syncs.
pub fn connect(conn: &Connection, token: &str) -> Result<String> {
    let access = simplefin::claim(token)?;
    secrets::set(secrets::SIMPLEFIN_ACCESS_URL, &access)?;
    let bridge = Bridge::from_access_url(&access)?;
    Ok(format!(
        "SimpleFIN connected · {}",
        sync_all(conn, &bridge)?.summary()
    ))
}

/// Run after any data change: transfer detection, then categorization.
pub fn post_process(conn: &Connection) -> Result<()> {
    transfers::detect(conn)?;
    categorize::apply_all(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, day).unwrap()
    }

    fn fixture_1() -> AccountSet {
        serde_json::from_str(include_str!("../tests/fixtures/simplefin_1.json")).unwrap()
    }

    /// One "Test Bank" checking account, `sfin:A`.
    fn bank(transactions: serde_json::Value) -> AccountSet {
        serde_json::from_value(serde_json::json!({
            "accounts": [{
                "id": "A", "name": "Checking", "balance": "100.00",
                "org": {"id": "test", "name": "Test Bank"},
                "transactions": transactions
            }]
        }))
        .unwrap()
    }

    fn row(id: &str, date: NaiveDate, amount: &str, name: &str) -> serde_json::Value {
        let ts = date.and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp();
        serde_json::json!({"id": id, "posted": ts, "amount": amount, "description": name})
    }

    fn hold(id: &str, date: NaiveDate, amount: &str, name: &str) -> serde_json::Value {
        let mut t = row(id, date, amount, name);
        t["pending"] = true.into();
        t
    }

    fn categorize_by_hand(conn: &Connection, id: &str) -> Option<i64> {
        let dining = db::category_id(conn, "Dining").unwrap();
        db::set_txn_category(conn, id, dining, CategorySource::User).unwrap();
        dining
    }

    fn ids(conn: &Connection) -> Vec<String> {
        let mut ids: Vec<String> = db::all_txns(conn)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        ids.sort();
        ids
    }

    fn category(conn: &Connection, id: &str) -> (Option<i64>, CategorySource) {
        let t = db::txn(conn, id).unwrap().unwrap();
        (t.category_id, t.category_source)
    }

    fn set_item_syncs(conn: &Connection, at: &str) {
        conn.execute("UPDATE items SET last_sync = ?1", [at])
            .unwrap();
    }

    #[test]
    fn applies_bridge_data_and_moves_user_category_to_posted() {
        let conn = db::open_in_memory().unwrap();
        let first: AccountSet =
            serde_json::from_str(include_str!("../tests/fixtures/simplefin_1.json")).unwrap();
        let r = apply(&conn, &first, d(1), d(17)).unwrap();
        assert_eq!((r.accounts, r.updated), (3, 4));

        let amex = db::account(&conn, "sfin:ACT-amex").unwrap().unwrap();
        assert_eq!(
            (
                amex.kind.as_str(),
                amex.balance_cents,
                amex.institution.as_str()
            ),
            ("credit", -84210, "American Express")
        );
        assert_eq!(
            db::account(&conn, "sfin:ACT-wf").unwrap().unwrap().kind,
            "depository"
        );
        let items = db::items(&conn).unwrap();
        let disc = items
            .iter()
            .find(|i| i.institution_name == "Discover")
            .unwrap();
        assert_eq!(disc.status, "error");
        assert_eq!(items.iter().filter(|i| i.status == "ok").count(), 2);

        let pending = db::txn(&conn, "sfin:ACT-amex:P-1").unwrap().unwrap();
        assert!(pending.pending);
        assert_eq!(pending.amount_cents, -5421);
        let dining = db::category_id(&conn, "Dining").unwrap();
        db::set_txn_category(&conn, &pending.id, dining, CategorySource::User).unwrap();

        let second: AccountSet =
            serde_json::from_str(include_str!("../tests/fixtures/simplefin_2.json")).unwrap();
        apply(&conn, &second, d(1), d(17)).unwrap();
        assert!(db::txn(&conn, "sfin:ACT-amex:P-1").unwrap().is_none());
        let posted = db::txn(&conn, "sfin:ACT-amex:TRN-9").unwrap().unwrap();
        assert!(!posted.pending);
        assert_eq!(posted.merchant_name.as_deref(), Some("Trader Joe's"));
        assert_eq!(
            (posted.category_id, posted.category_source),
            (dining, CategorySource::User)
        );
        assert!(db::items(&conn).unwrap().iter().all(|i| i.status == "ok"));

        post_process(&conn).unwrap();
        let is_transfer = |id: &str| db::txn(&conn, id).unwrap().unwrap().is_transfer;
        assert!(is_transfer("sfin:ACT-wf:TRN-2") && is_transfer("sfin:ACT-amex:TRN-3"));
        let income = db::category_id(&conn, "Income").unwrap();
        assert_eq!(
            db::txn(&conn, "sfin:ACT-wf:TRN-1")
                .unwrap()
                .unwrap()
                .category_id,
            income
        );
        assert_eq!(
            db::txn(&conn, &posted.id).unwrap().unwrap().category_id,
            dining
        );
    }

    #[test]
    fn window_is_capped() {
        let conn = db::open_in_memory().unwrap();
        assert_eq!(
            window_start(&conn, d(17)).unwrap(),
            d(17) - Duration::days(simplefin::MAX_WINDOW_DAYS)
        );
        db::meta_set(&conn, "last_sync", "2026-11-10T12:00:00+00:00").unwrap();
        assert_eq!(window_start(&conn, d(17)).unwrap(), d(3));

        // Banks override the last run: the oldest one decides.
        db::upsert_item(&conn, "a", None, "A").unwrap();
        set_item_syncs(&conn, "2026-11-12T12:00:00+00:00");
        assert_eq!(window_start(&conn, d(17)).unwrap(), d(5));
        db::upsert_item(&conn, "b", None, "B").unwrap();
        assert_eq!(
            window_start(&conn, d(17)).unwrap(),
            d(17) - Duration::days(simplefin::MAX_WINDOW_DAYS)
        );
        set_item_syncs(&conn, "2026-01-01T12:00:00+00:00");
        assert_eq!(
            window_start(&conn, d(17)).unwrap(),
            d(17) - Duration::days(simplefin::MAX_WINDOW_DAYS)
        );
    }

    #[test]
    fn errored_item_holds_the_window_open() {
        let conn = db::open_in_memory().unwrap();
        let old = "2026-11-10T12:00:00+00:00";
        let mut set = fixture_1();
        apply(&conn, &set, d(1), d(17)).unwrap();
        let held = |conn: &Connection| -> Vec<String> {
            db::items(conn)
                .unwrap()
                .into_iter()
                .filter(|i| i.last_sync.as_deref() == Some(old))
                .map(|i| i.institution_name)
                .collect()
        };
        set_item_syncs(&conn, old);
        apply(&conn, &set, d(1), d(17)).unwrap();
        assert_eq!(held(&conn), ["Discover"]);
        assert_eq!(window_start(&conn, d(17)).unwrap(), d(3));

        // An error naming no bank holds all of them.
        set.errlist.clear();
        set.errors = vec!["Something went wrong".into()];
        set_item_syncs(&conn, old);
        apply(&conn, &set, d(1), d(17)).unwrap();
        assert_eq!(held(&conn).len(), 3);
    }

    #[test]
    fn new_account_uses_the_full_window() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(16)).unwrap();
        set_item_syncs(&conn, "2026-11-16T12:00:00+00:00");
        let starts = std::cell::RefCell::new(Vec::new());
        let run = || {
            starts.borrow_mut().clear();
            sync_with(&conn, d(17), |start| {
                starts.borrow_mut().push(start);
                let mut set = bank(serde_json::json!([]));
                set.accounts.extend(fixture_1().accounts);
                Ok(set)
            })
            .unwrap();
        };
        run();
        assert_eq!(
            *starts.borrow(),
            [midnight_ts(d(9)), midnight_ts(earliest_start(d(17)))]
        );
        set_item_syncs(&conn, "2026-11-16T12:00:00+00:00");
        run();
        assert_eq!(*starts.borrow(), [midnight_ts(d(9))]);
    }

    #[test]
    fn pending_longer_than_7_days_is_replaced() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(1), "-80.00", "HOTEL")]));
        apply(&conn, &held, d(1), d(1)).unwrap();
        set_item_syncs(&conn, "2026-11-10T12:00:00+00:00");
        let start = window_start(&conn, d(11)).unwrap();
        assert_eq!(start, d(1));
        let posted = bank(serde_json::json!([row("T", d(10), "-80.00", "HOTEL")]));
        apply(&conn, &posted, start, d(11)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);

        // Too old to request again.
        apply(&conn, &held, d(1), d(1)).unwrap();
        let later = d(1) + Duration::days(60);
        let start = window_start(&conn, later).unwrap();
        assert_eq!(start, earliest_start(later));
        apply(&conn, &bank(serde_json::json!([])), start, later).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
    }

    #[test]
    fn bank_sync_dedupes_against_file_imports() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(17)).unwrap();
        for (id, source, date) in [("i1", "csv", "2026-11-14"), ("i2", "ofx", "2026-11-16")] {
            let mut t = db::sample_txn(id, "sfin:A", date, "TRADER JOE'S", -5421);
            t.source = source.into();
            t.notes = Some(id.into());
            db::upsert_txn(&conn, &t).unwrap();
        }
        let dining = categorize_by_hand(&conn, "i2");

        // One purchase replaces only the nearest imported row.
        let one = serde_json::json!([row("T1", d(16), "-54.21", "TRADER JOE S #552")]);
        apply(&conn, &bank(one.clone()), d(1), d(17)).unwrap();
        assert_eq!(ids(&conn), ["i1", "sfin:A:T1"]);
        assert_eq!(category(&conn, "sfin:A:T1"), (dining, CategorySource::User));
        let notes = db::txn(&conn, "sfin:A:T1").unwrap().unwrap().notes;
        assert_eq!(notes.as_deref(), Some("i2"));

        // A row already synced is not matched again.
        apply(&conn, &bank(one), d(1), d(17)).unwrap();
        assert_eq!(ids(&conn), ["i1", "sfin:A:T1"]);
    }

    #[test]
    fn imported_row_with_another_name_is_kept() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(17)).unwrap();
        for (id, date, name) in [
            ("i1", "2026-11-14", "NJ TRANSIT"),
            ("i2", "2026-11-15", "CHECKCARD 1115 TRADER JOES"),
            ("i3", "2026-11-15", "MTA NYCT"),
        ] {
            let mut t = db::sample_txn(id, "sfin:A", date, name, -290);
            t.source = "csv".into();
            db::upsert_txn(&conn, &t).unwrap();
        }
        let posted = bank(serde_json::json!([
            row("T1", d(15), "-2.90", "CORNER DELI"),
            row("T2", d(15), "-2.90", "TRADER JOE S #552"),
        ]));
        apply(&conn, &posted, d(1), d(17)).unwrap();
        // Only the row that names the same shop on the same day is the bank's copy.
        assert_eq!(ids(&conn), ["i1", "i3", "sfin:A:T1", "sfin:A:T2"]);
    }

    #[test]
    fn hold_dropped_after_its_posted_row_passes_on_the_category() {
        let conn = db::open_in_memory().unwrap();
        let both = bank(serde_json::json!([
            hold("P", d(10), "-5.00", "CAFE"),
            row("T", d(11), "-5.00", "CAFE #2"),
            row("U", d(11), "-5.00", "PARKING"),
        ]));
        apply(&conn, &both, d(1), d(11)).unwrap();
        let dining = categorize_by_hand(&conn, "sfin:A:P");
        let posted = bank(serde_json::json!([
            row("T", d(11), "-5.00", "CAFE #2"),
            row("U", d(11), "-5.00", "PARKING"),
        ]));
        apply(&conn, &posted, d(1), d(12)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T", "sfin:A:U"]);
        assert_eq!(category(&conn, "sfin:A:T"), (dining, CategorySource::User));
        assert_eq!(category(&conn, "sfin:A:U").1, CategorySource::None);
    }

    #[test]
    fn named_hold_posting_weeks_later_keeps_its_category() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold(
            "P",
            d(1),
            "-180.00",
            "GRAND HOTEL"
        )]));
        apply(&conn, &held, d(1), d(1)).unwrap();
        let travel = categorize_by_hand(&conn, "sfin:A:P");
        let posted = bank(serde_json::json!([
            row("T", d(10), "-180.00", "GRAND HOTEL NYC"),
            row("U", d(10), "-180.00", "SHOE STORE"),
        ]));
        apply(&conn, &posted, d(1), d(10)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T", "sfin:A:U"]);
        assert_eq!(category(&conn, "sfin:A:T"), (travel, CategorySource::User));
        assert_eq!(category(&conn, "sfin:A:U").1, CategorySource::None);
    }

    #[test]
    fn first_sync_after_upgrade_removes_file_copies_of_synced_rows() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(17)).unwrap();
        let synced = bank(serde_json::json!([row(
            "T",
            d(15),
            "-54.21",
            "TRADER JOE S #552"
        )]));
        apply(&conn, &synced, d(1), d(17)).unwrap();
        for (id, date, name) in [
            ("copy", "2026-11-15", "CHECKCARD TRADER JOES"),
            ("other", "2026-11-15", "CORNER DELI"),
        ] {
            let mut t = db::sample_txn(id, "sfin:A", date, name, -5421);
            t.source = "csv".into();
            db::upsert_txn(&conn, &t).unwrap();
        }
        // Not a new bank row, so only the one-time check sees the pair.
        apply(&conn, &synced, d(1), d(17)).unwrap();
        assert_eq!(ids(&conn).len(), 3);
        conn.execute("DELETE FROM meta WHERE key = ?1", [META_IMPORT_CLEANUP])
            .unwrap();
        apply(&conn, &synced, d(1), d(17)).unwrap();
        assert_eq!(ids(&conn), ["other", "sfin:A:T"]);
    }

    #[test]
    fn removed_bank_does_not_hold_the_window_open() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_item(&conn, "gone", None, "Gone").unwrap();
        db::upsert_item(&conn, "here", None, "Here").unwrap();
        let at = |id: &str, time: &str| {
            conn.execute(
                "UPDATE items SET last_sync = ?2 WHERE item_id = ?1",
                [id, time],
            )
            .unwrap();
        };
        at("gone", "2026-10-01T12:00:00+00:00");
        at("here", "2026-11-15T12:00:00+00:00");
        assert_eq!(window_start(&conn, d(17)).unwrap(), d(8));
        // With an error it is a bank waiting for a new sign-in.
        conn.execute(
            "UPDATE items SET status = 'error' WHERE item_id = 'gone'",
            [],
        )
        .unwrap();
        assert_eq!(
            window_start(&conn, d(17)).unwrap(),
            d(17) - Duration::days(simplefin::MAX_WINDOW_DAYS)
        );
    }

    #[test]
    fn posted_match_prefers_name_then_nearest_date() {
        let conn = db::open_in_memory().unwrap();
        let pending = bank(serde_json::json!([
            hold("P1", d(10), "-5.00", "BLUE BOTTLE"),
            hold("P2", d(12), "-5.00", "PEETS COFFEE"),
            hold("P3", d(12), "-9.00", "PARKING"),
        ]));
        apply(&conn, &pending, d(1), d(13)).unwrap();
        let dining = categorize_by_hand(&conn, "sfin:A:P2");
        categorize_by_hand(&conn, "sfin:A:P3");
        let posted = bank(serde_json::json!([
            row("T1", d(12), "-5.00", "BLUE BOTTLE #12"),
            row("T2", d(14), "-5.00", "PEETS COFFEE #4"),
            row("T3", d(9), "-9.00", "PARKING"),
            row("T4", d(13), "-9.00", "PARKING"),
        ]));
        apply(&conn, &posted, d(1), d(14)).unwrap();
        let none = (None, CategorySource::None);
        let user = (dining, CategorySource::User);
        assert_eq!(category(&conn, "sfin:A:T1"), none);
        assert_eq!(category(&conn, "sfin:A:T2"), user);
        assert_eq!(category(&conn, "sfin:A:T3"), none);
        assert_eq!(category(&conn, "sfin:A:T4"), user);
        assert_eq!(ids(&conn).len(), 4);
    }

    #[test]
    fn error_with_empty_transactions_keeps_pending_rows() {
        let conn = db::open_in_memory().unwrap();
        let mut set = fixture_1();
        let failed = fixture_1();
        set.errors.clear();
        set.errlist.clear();
        set.accounts[2].transactions =
            vec![serde_json::from_value(hold("P", d(15), "-12.00", "CAFE")).unwrap()];
        apply(&conn, &set, d(1), d(17)).unwrap();
        apply(&conn, &failed, d(1), d(17)).unwrap();
        assert!(db::txn(&conn, "sfin:ACT-disc:P").unwrap().is_some());

        set.accounts[2].transactions.clear();
        apply(&conn, &set, d(1), d(17)).unwrap();
        assert!(db::txn(&conn, "sfin:ACT-disc:P").unwrap().is_none());
    }

    #[test]
    fn posted_row_arriving_one_sync_later_inherits_the_category() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([
            hold("P1", d(10), "-5.00", "CAFE"),
            hold("P2", d(10), "-7.00", "BAR"),
        ]));
        let empty = bank(serde_json::json!([]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        let dining = categorize_by_hand(&conn, "sfin:A:P1");
        categorize_by_hand(&conn, "sfin:A:P2");
        apply(&conn, &empty, d(1), d(11)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P1", "sfin:A:P2"]);

        let posted = bank(serde_json::json!([row("T", d(12), "-5.00", "CAFE")]));
        apply(&conn, &posted, d(1), d(12)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P2", "sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T"), (dining, CategorySource::User));

        // A hold that never posts is dropped after a week.
        apply(&conn, &empty, d(1), d(17)).unwrap();
        assert_eq!(ids(&conn).len(), 2);
        apply(&conn, &empty, d(1), d(18)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
    }

    #[test]
    fn unreadable_balance_keeps_the_previous_one() {
        let conn = db::open_in_memory().unwrap();
        let mut set = bank(serde_json::json!([]));
        apply(&conn, &set, d(1), d(16)).unwrap();
        set.accounts[0].balance = "n/a".into();
        let r = apply(&conn, &set, d(1), d(17)).unwrap();
        let account = db::account(&conn, "sfin:A").unwrap().unwrap();
        assert_eq!(account.balance_cents, 10000);
        assert_eq!(r.errors.len(), 1);
        let snapshots: i64 = conn
            .query_row("SELECT COUNT(*) FROM balance_history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(snapshots, 1);
        // The connection itself is fine.
        assert_eq!(db::items(&conn).unwrap()[0].status, "ok");
    }

    #[test]
    fn unreadable_amount_is_reported() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(16), "-5.00", "CAFE")]));
        apply(&conn, &held, d(1), d(16)).unwrap();
        let set = bank(serde_json::json!([
            hold("P", d(16), "n/a", "CAFE"),
            row("T", d(16), "-7.00", "BAR"),
        ]));
        let r = apply(&conn, &set, d(1), d(17)).unwrap();
        assert_eq!(r.updated, 1);
        assert_eq!(
            r.errors,
            ["Test Bank Checking: skipped 1 transactions with unreadable amounts"]
        );
        assert_eq!(ids(&conn), ["sfin:A:P", "sfin:A:T"]);
    }

    #[test]
    fn splits_mask_from_name() {
        assert_eq!(
            split_mask("Blue Cash Everyday® (1009)"),
            ("Blue Cash Everyday®".into(), Some("1009".into()))
        );
        assert_eq!(
            split_mask("Clear Access Banking ...2213 (2213)"),
            ("Clear Access Banking".into(), Some("2213".into()))
        );
        assert_eq!(split_mask("ROTH IRA"), ("ROTH IRA".into(), None));
        assert_eq!(split_mask("(1234)"), ("(1234)".into(), None));
    }

    #[test]
    fn guesses_account_types() {
        assert_eq!(
            guess_kind("Individual Brokerage", "Bank", 100),
            "investment"
        );
        assert_eq!(
            guess_kind("Individual (1940)", "Fidelity Investments", 100),
            "investment"
        );
        assert_eq!(
            guess_kind("Visa Signature® Card (8327)", "Fidelity Credit Card", 0),
            "credit"
        );
        assert_eq!(guess_kind("Quicksilver", "Capital One", -100), "credit");
        assert_eq!(
            guess_kind("Everyday Checking", "Wells Fargo", 100),
            "depository"
        );
        assert_eq!(
            guess_kind("Everyday Checking", "Wells Fargo", -100),
            "depository"
        );
        assert_eq!(guess_kind("Mystery", "Bank", -5), "credit");
    }
}
