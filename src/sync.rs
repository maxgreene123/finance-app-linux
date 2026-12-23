//! SimpleFIN into SQLite, then transfer detection and categorization.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};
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
/// JSON: the id of each hold → the last day the bank listed it.
const META_HOLDS_LISTED: &str = "holds_listed";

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
    // "Sapphire Checking" and "Platinum Savings" are named like cards but aren't.
    let deposit = has(&["checking", "savings"]);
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
    } else if has(&["card", "credit", "visa", "mastercard", "amex"])
        || !deposit
            && has(&[
                "platinum",
                "sapphire",
                "quicksilver",
                "venture",
                "discover it",
                "freedom",
            ])
    {
        "credit"
    } else if has(&["loan", "mortgage"]) || !deposit && has(&["auto"]) {
        "loan"
    } else if brokerage {
        "investment"
    } else if deposit {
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

/// `undated` is the day for a transaction the bank gave none.
fn to_txn(account: &str, t: &STxn, undated: NaiveDate) -> Option<Txn> {
    if t.id.is_empty() {
        return None;
    }
    let date = unix_date(t.posted)
        .or_else(|| t.transacted_at.and_then(unix_date))
        .unwrap_or(undated);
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

/// Pairs rows of equal amount, each used once: name matches first, then nearest
/// date. Returns indexes into `old` and `new`. `gap` gives the days between a
/// pair, or `None` if it can't match. `allow` decides if a pair with different
/// names may match, given its indexes and that gap.
fn pair_up(
    old: &[Txn],
    new: &[Txn],
    gap: impl Fn(&Txn, &Txn) -> Option<i64>,
    allow: impl Fn(usize, usize, i64) -> bool,
) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    for (i, o) in old.iter().enumerate() {
        for (j, n) in new.iter().enumerate() {
            // Names last: cleaning them for every pair takes seconds after a large import.
            if n.amount_cents != o.amount_cents {
                continue;
            }
            let Some(apart) = gap(o, n) else { continue };
            let other_name = !same_merchant(o, n);
            if !other_name || allow(i, j, apart) {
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

/// Days `date` lies outside `from..=to`, negative before it.
fn days_outside(date: NaiveDate, from: NaiveDate, to: NaiveDate) -> i64 {
    (date - from).num_days().min(0) + (date - to).num_days().max(0)
}

/// Pairs a hold with a posted row of another amount: a tip was added, or a gas pump
/// held a fixed amount. Only if nothing else fits either row, since the amounts no
/// longer tell two visits apart. Returns indexes into `holds` and `posted`.
/// `days_after` gives the days from a hold to a posted row.
fn pair_changed(
    holds: &[Txn],
    posted: &[Txn],
    days_after: impl Fn(&Txn, &Txn) -> i64,
) -> Vec<(usize, usize)> {
    let fits = |o: &Txn, n: &Txn| {
        let days = days_after(o, n);
        let (held, amount) = (o.amount_cents, n.amount_cents);
        if held == amount {
            return days.abs() <= PENDING_NAMED_DAYS;
        }
        // Up to 35% over for a tip, 5% under for an exchange rate. For money in, which
        // has no tips, the range is empty.
        let tip = (held * 135 / 100..=held * 95 / 100).contains(&amount);
        // Pumps hold whole dollars, such as $1 or $175, whatever is bought.
        let pump = || held < 0 && amount < 0 && held % 100 == 0 && categorize::is_gas_station(o);
        // Not before the hold, but a time zone can put it a day early.
        (-1..=PENDING_MATCH_DAYS).contains(&days) && (tip || pump()) && same_merchant(o, n)
    };
    let mut pairs = Vec::new();
    for (i, o) in holds.iter().enumerate() {
        for (j, n) in posted.iter().enumerate() {
            if fits(o, n) {
                pairs.push((i, j));
            }
        }
    }
    let alone = |i, j| pairs.iter().filter(|p| p.0 == i || p.1 == j).count() == 1;
    let changed = |i: usize, j: usize| holds[i].amount_cents != posted[j].amount_cents;
    pairs
        .iter()
        .copied()
        .filter(|&(i, j)| alone(i, j) && changed(i, j))
        .collect()
}

/// True if a category was picked by hand or a note added.
fn edited(t: &Txn) -> bool {
    t.category_source == CategorySource::User || t.notes.is_some()
}

/// True if both have a category picked by hand, or both a note: moving one would lose
/// the other.
fn both_edited(a: &Txn, b: &Txn) -> bool {
    let by_hand = |t: &Txn| t.category_source == CategorySource::User;
    by_hand(a) && by_hand(b) || a.notes.is_some() && b.notes.is_some()
}

/// Deletes `old`, moving its user category and notes to `new` where that has none.
pub(crate) fn replace_txn(conn: &Connection, old: &Txn, new: &Txn) -> Result<()> {
    if old.category_source == CategorySource::User && new.category_source != CategorySource::User {
        db::move_txn_category(conn, old, &new.id)?;
    }
    if let (Some(note), None) = (&old.notes, &new.notes) {
        db::set_txn_note(conn, &new.id, note)?;
    }
    db::delete_txn(conn, &old.id)
}

/// Writes one `/accounts` response. Pending rows the Bridge dropped are
/// deleted; their user category and notes move to the posted replacement.
/// Without one, a row carrying either waits `PENDING_MATCH_DAYS` for it, or longer
/// while an error names no bank. An account without a transaction list keeps its rows.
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
    let listed = db::meta_get(&tx, META_HOLDS_LISTED)?.unwrap_or_default();
    let mut last_listed: BTreeMap<String, String> =
        serde_json::from_str(&listed).unwrap_or_default();

    let known = db::items(&tx)?;
    let mut institutions: Vec<String> = known
        .iter()
        .map(|i| i.institution_name.clone())
        .chain(set.accounts.iter().map(|a| a.org.display_name()))
        // Every message contains an empty name.
        .filter(|name| !name.trim().is_empty())
        .collect();
    institutions
        .iter_mut()
        .for_each(|name| *name = name.to_lowercase());
    // An error that names no bank could be about any of them.
    let unattributed = messages.iter().any(|e| {
        let e = e.to_lowercase();
        !institutions.iter().any(|name| e.contains(name.as_str()))
    });
    let problem_at = |institution: &str| {
        let name = institution.to_lowercase();
        messages
            .iter()
            .find(|e| !name.trim().is_empty() && e.to_lowercase().contains(&name))
    };

    for a in &set.accounts {
        let item = item_id(a);
        let institution = a.org.display_name();
        db::upsert_item(&tx, &item, a.org.domain.as_deref(), &institution)?;
        let problem = problem_at(&institution);
        // A bank that sent no list for an account must be asked for these days again.
        let complete = !set
            .accounts
            .iter()
            .any(|b| item_id(b) == item && b.transactions.is_none());
        tx.execute(
            "UPDATE items SET last_sync = COALESCE(?2, last_sync), status = ?3, error = ?4 WHERE item_id = ?1",
            rusqlite::params![
                item,
                (problem.is_none() && !unattributed && complete).then_some(&now),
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
        let mut kind = guess_kind(&a.name, &institution, balance).to_string();
        let (mut name, mut mask) = split_mask(&a.name);
        if name.is_empty() {
            // The bank left it out this time, or always does.
            name = "Account".into();
            if let Some(known) = db::account(&tx, &id)? {
                (name, mask, kind) = (known.name, known.mask, known.kind);
            }
        }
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
        let mut posted_new = HashSet::new();
        // Holds that posted under their own id, as they were before.
        let mut own_holds: HashMap<String, Txn> = HashMap::new();
        let mut unreadable = 0;
        for t in a.transactions.iter().flatten() {
            let txn_id = format!("{id}:{}", t.id);
            let stored = db::txn(&tx, &txn_id)?;
            seen.insert(txn_id);
            // Without a date, the day it was first seen.
            let undated = stored.as_ref().map_or(today, |s| s.date);
            let Some(txn) = to_txn(&id, t, undated) else {
                unreadable += 1;
                continue;
            };
            if txn.pending {
                last_listed.insert(txn.id.clone(), today.to_string());
            } else {
                match stored {
                    None => {
                        posted_new.insert(txn.id.clone());
                    }
                    Some(hold) if hold.pending => {
                        own_holds.insert(txn.id.clone(), hold);
                    }
                    Some(_) => {}
                }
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

        let stored_rows = || {
            let last = today + Duration::days(IMPORT_MATCH_DAYS);
            db::txns_for_account_between(&tx, &id, NaiveDate::default(), last)
        };
        let rows = stored_rows()?;
        let imported: Vec<Txn> = rows
            .iter()
            .filter(|t| t.source == "ofx" || t.source == "csv")
            .cloned()
            .collect();
        // A file and the bank can name one purchase differently, but then it must
        // be the same day with a word in common: an equal amount is often another
        // purchase, such as two fares.
        let mut had_copy = HashSet::new();
        let targets: Vec<Txn> = rows
            .iter()
            .filter(|t| !t.pending && t.source == "simplefin")
            .filter(|t| cleanup || own_holds.contains_key(&t.id) || posted_new.contains(&t.id))
            .cloned()
            .collect();
        let near = |copy: &Txn, kept: &Txn| match own_holds.get(&kept.id) {
            // A copy has the day of the hold or of the posting. The import compared one
            // added after a hold like it with that hold already: it is another purchase.
            Some(hold) => {
                let compared = hold.amount_cents == copy.amount_cents
                    && (hold.date - copy.date).num_days().abs() <= IMPORT_MATCH_DAYS
                    && same_merchant(hold, copy);
                ((copy.date == hold.date || copy.date == kept.date)
                    && (!compared || db::added_before(&tx, &copy.id, &hold.id).unwrap_or(false)))
                .then_some(0)
            }
            None => Some((kept.date - copy.date).num_days().abs())
                .filter(|apart| *apart <= IMPORT_MATCH_DAYS),
        };
        let same_day = |i: usize, j: usize, apart: i64| {
            apart == 0 && categorize::shares_word(&imported[i].name, &targets[j].name)
        };
        for (i, j) in pair_up(&imported, &targets, near, same_day) {
            let (copy, kept) = (&imported[i], &targets[j]);
            replace_txn(&tx, copy, kept)?;
            had_copy.insert(kept.id.clone());
        }

        // A bank that reported an error sent no pending rows; that is not news.
        if problem.is_some() || a.transactions.is_none() {
            continue;
        }
        // With what the copies passed on.
        let rows = if had_copy.is_empty() {
            rows
        } else {
            stored_rows()?
        };
        // The posted row can arrive a sync before the pending one is dropped, so
        // rows already stored count too, if nothing was set on them and the name fits.
        let (mut posted, older): (Vec<Txn>, Vec<Txn>) = rows
            .iter()
            .filter(|t| !t.pending && t.source == "simplefin" && seen.contains(&t.id))
            .filter(|t| posted_new.contains(&t.id) || !edited(t))
            .cloned()
            .partition(|t| posted_new.contains(&t.id));
        let fresh = posted.len();
        posted.extend(older);
        let holds: Vec<Txn> = rows
            .iter()
            .filter(|t| t.pending && t.source == "simplefin")
            .cloned()
            .collect();
        let (kept, plain): (Vec<Txn>, Vec<Txn>) = rows
            .into_iter()
            .filter(|t| t.pending && t.source == "simplefin" && !seen.contains(&t.id))
            // Rows before `earliest` can no longer be requested.
            .filter(|t| t.date >= window_start || t.date < earliest)
            .partition(edited);
        for old in plain {
            db::delete_txn(&tx, &old.id)?;
        }
        // A hold can post on any day the bank listed it, or later.
        let last_day = |hold: &Txn| {
            let day = last_listed.get(&hold.id).and_then(|day| day.parse().ok());
            day.unwrap_or(hold.date)
        };
        let days_after = |hold: &Txn, t: &Txn| days_outside(t.date, hold.date, last_day(hold));
        let near = |hold: &Txn, t: &Txn| {
            Some(days_after(hold, t).abs())
                .filter(|apart| *apart <= PENDING_NAMED_DAYS && !both_edited(hold, t))
                // The row that takes the place of a hold mostly comes as the hold goes.
                .map(|apart| apart + if posted_new.contains(&t.id) { 0 } else { 100 })
        };
        // A row that had a copy stood beside the hold, so with another name it is
        // another purchase.
        let mut pairs = pair_up(&kept, &posted, near, |_, j, apart| {
            j < fresh && apart <= PENDING_MATCH_DAYS && !had_copy.contains(&posted[j].id)
        });
        // After an error that names no bank, a missing hold can still be pending.
        if !unattributed {
            for (i, j) in pair_changed(&holds, &posted, days_after) {
                if j < fresh
                    && !both_edited(&holds[i], &posted[j])
                    && let Some(i) = kept.iter().position(|t| t.id == holds[i].id)
                {
                    pairs.push((i, j));
                }
            }
        }
        for &(i, j) in &pairs {
            replace_txn(&tx, &kept[i], &posted[j])?;
        }
        for (i, old) in kept.iter().enumerate() {
            let expired = (today - last_day(old)).num_days() > PENDING_MATCH_DAYS;
            if expired && !unattributed && !pairs.iter().any(|p| p.0 == i) {
                db::delete_txn(&tx, &old.id)?;
            }
        }
    }
    // A bank without accounts here has the error the Bridge names it in, or, when
    // it was removed there, none: an old one would hold the window open for good.
    for i in &known {
        let problem = problem_at(&i.institution_name);
        let absent = !set.accounts.iter().any(|a| item_id(a) == i.item_id);
        if absent && (problem.is_some() || !unattributed) {
            tx.execute(
                "UPDATE items SET status = ?2, error = ?3 WHERE item_id = ?1",
                rusqlite::params![
                    i.item_id,
                    if problem.is_some() { "error" } else { "ok" },
                    problem
                ],
            )?;
        }
    }
    if cleanup {
        db::meta_set(&tx, META_IMPORT_CLEANUP, "1")?;
    }
    let mut still_held = BTreeMap::new();
    for (id, day) in last_listed {
        if db::txn(&tx, &id)?.is_some_and(|t| t.pending) {
            still_held.insert(id, day);
        }
    }
    let now_listed = serde_json::to_string(&still_held)?;
    if now_listed != listed {
        db::meta_set(&tx, META_HOLDS_LISTED, &now_listed)?;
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
    // A token works once, so first see that the keyring can save its key.
    secrets::check()?;
    let access = simplefin::claim(token)?;
    secrets::set(secrets::SIMPLEFIN_ACCESS_URL, &access)?;
    let bridge = Bridge::from_access_url(&access)?;
    // The token is used up, so this must not read as if it could be tried again.
    let report = sync_all(conn, &bridge)
        .context("SimpleFIN is connected, but the first sync failed; sync again later")?;
    Ok(format!("SimpleFIN connected · {}", report.summary()))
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
        set.accounts[2].transactions = Some(vec![
            serde_json::from_value(hold("P", d(15), "-12.00", "CAFE")).unwrap(),
        ]);
        apply(&conn, &set, d(1), d(17)).unwrap();
        apply(&conn, &failed, d(1), d(17)).unwrap();
        assert!(db::txn(&conn, "sfin:ACT-disc:P").unwrap().is_some());

        set.accounts[2].transactions = Some(vec![]);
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

    #[test]
    fn account_nicknames_do_not_make_a_checking_account_a_card() {
        for (name, bank) in [
            ("Chase Sapphire Checking", "Chase"),
            ("PLATINUM SAVINGS", "Wells Fargo"),
            ("Auto-Save Savings", "Bank"),
        ] {
            assert_eq!(guess_kind(name, bank, 100), "depository", "{name}");
        }
        assert_eq!(guess_kind("Sapphire Preferred", "Chase", 0), "credit");
        assert_eq!(guess_kind("Savings Secured Card", "Bank", 0), "credit");
    }

    #[test]
    fn hold_posting_under_its_own_id_replaces_the_imported_copy() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(14)).unwrap();
        let mut copy = db::sample_txn("copy", "sfin:A", "2026-11-15", "TRADER JOES", -5421);
        copy.source = "csv".into();
        db::upsert_txn(&conn, &copy).unwrap();
        let dining = categorize_by_hand(&conn, "copy");
        let held = bank(serde_json::json!([hold(
            "T",
            d(15),
            "-54.21",
            "TRADER JOES"
        )]));
        apply(&conn, &held, d(1), d(15)).unwrap();
        let posted = bank(serde_json::json!([row(
            "T",
            d(16),
            "-54.21",
            "TRADER JOES"
        )]));
        apply(&conn, &posted, d(1), d(16)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T"), (dining, CategorySource::User));
    }

    #[test]
    fn hold_with_an_imported_copy_of_its_posted_row_passes_on_the_category() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(10), "-80.00", "HOTEL")]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        let travel = categorize_by_hand(&conn, "sfin:A:P");
        // Dated too far from the hold to be skipped by the import.
        let mut copy = db::sample_txn("copy", "sfin:A", "2026-11-14", "HOTEL", -8000);
        copy.source = "csv".into();
        db::upsert_txn(&conn, &copy).unwrap();
        let posted = bank(serde_json::json!([row("T", d(14), "-80.00", "HOTEL")]));
        apply(&conn, &posted, d(1), d(14)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T"), (travel, CategorySource::User));
    }

    #[test]
    fn error_of_a_bank_without_accounts_follows_the_bridge() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(10)).unwrap();
        db::upsert_item(&conn, "gone", None, "Gone Bank").unwrap();
        set_item_syncs(&conn, "2026-11-10T12:00:00+00:00");
        conn.execute("UPDATE items SET status = 'relink', error = 'revoked'", [])
            .unwrap();
        let gone = |conn: &Connection| {
            let items = db::items(conn).unwrap();
            let item = items.into_iter().find(|i| i.item_id == "gone").unwrap();
            (item.status, item.error)
        };

        // An error that names no bank can be about this one.
        let mut set = bank(serde_json::json!([]));
        set.errors = vec!["Something went wrong".into()];
        apply(&conn, &set, d(1), d(17)).unwrap();
        assert_eq!(gone(&conn).0, "relink");
        set.errors = vec!["Connection to Gone Bank may need attention".into()];
        apply(&conn, &set, d(1), d(17)).unwrap();
        assert_eq!(gone(&conn).0, "error");

        // Removed on the Bridge: no accounts, and no error about it.
        set.errors.clear();
        apply(&conn, &set, d(1), d(17)).unwrap();
        assert_eq!(gone(&conn), ("ok".into(), None));
        conn.execute(
            "UPDATE items SET last_sync = '2026-11-16T12:00:00+00:00' WHERE item_id != 'gone'",
            [],
        )
        .unwrap();
        assert_eq!(window_start(&conn, d(17)).unwrap(), d(9));
    }

    #[test]
    fn bank_with_an_empty_name_is_not_blamed_for_every_error() {
        let conn = db::open_in_memory().unwrap();
        let mut set = bank(serde_json::json!([]));
        set.accounts[0].org.name = Some(" ".into());
        set.accounts[0].org.domain = Some("bank.example".into());
        // Stored by an older version.
        db::upsert_item(&conn, "old", None, "").unwrap();
        set.errors = vec!["Connection to Other Bank may need attention".into()];
        apply(&conn, &set, d(1), d(10)).unwrap();
        let items = db::items(&conn).unwrap();
        assert!(items.iter().all(|i| i.status == "ok"), "{items:?}");
        assert!(items.iter().any(|i| i.institution_name == "bank.example"));
        // The error names neither, so nothing counts as synced.
        assert!(items.iter().all(|i| i.last_sync.is_none()), "{items:?}");
    }

    #[test]
    fn hold_without_a_date_keeps_the_day_it_was_first_seen() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([
            {"id": "P", "posted": 0, "amount": "-5.00", "description": "CAFE", "pending": true}
        ]));
        for day in [d(15), d(17)] {
            apply(&conn, &held, d(1), day).unwrap();
            assert_eq!(db::txn(&conn, "sfin:A:P").unwrap().unwrap().date, d(15));
        }
    }

    #[test]
    fn connect_needs_a_keyring_that_saves_before_it_uses_up_the_token() {
        use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi};

        /// Like a locked keyring whose prompt is dismissed: it reads as empty.
        struct Locked;
        impl CredentialApi for Locked {
            fn set_secret(&self, _: &[u8]) -> keyring::Result<()> {
                Err(keyring::Error::NoStorageAccess("prompt dismissed".into()))
            }

            fn get_secret(&self) -> keyring::Result<Vec<u8>> {
                Err(keyring::Error::NoEntry)
            }

            fn delete_credential(&self) -> keyring::Result<()> {
                Err(keyring::Error::NoEntry)
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        struct Builder;
        impl CredentialBuilderApi for Builder {
            fn build(&self, _: Option<&str>, _: &str, _: &str) -> keyring::Result<Box<Credential>> {
                Ok(Box::new(Locked))
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        keyring::set_default_credential_builder(Box::new(Builder));
        let conn = db::open_in_memory().unwrap();
        // `claim` would refuse this token, so its error shows which came first.
        let e = connect(&conn, "not a token").unwrap_err();
        assert!(!format!("{e:#}").contains("setup token"), "{e:#}");
    }

    #[test]
    fn hold_posting_with_another_amount_passes_on_its_edits() {
        for (name, held, posted) in [
            ("TST* JOES PIZZA", "-50.00", "-60.00"),
            // Paid abroad: the exchange rate moved.
            ("BISTRO PARIS", "-54.21", "-53.90"),
            // What a gas pump holds before it knows the price.
            ("SHELL OIL 57444", "-175.00", "-45.12"),
            ("SHELL OIL 57444", "-1.00", "-45.12"),
        ] {
            let conn = db::open_in_memory().unwrap();
            let set = bank(serde_json::json!([hold("P", d(10), held, name)]));
            apply(&conn, &set, d(1), d(10)).unwrap();
            let picked = categorize_by_hand(&conn, "sfin:A:P");
            conn.execute("UPDATE transactions SET notes = 'team lunch'", [])
                .unwrap();
            let set = bank(serde_json::json!([row("T", d(12), posted, name)]));
            apply(&conn, &set, d(1), d(12)).unwrap();
            assert_eq!(ids(&conn), ["sfin:A:T"], "{name} {held}");
            let t = db::txn(&conn, "sfin:A:T").unwrap().unwrap();
            assert_eq!(t.category_id, picked);
            assert_eq!(t.notes.as_deref(), Some("team lunch"));
            assert_eq!(Some(t.amount_cents), crate::model::parse_money(posted));
        }
    }

    #[test]
    fn hold_is_not_merged_with_another_visit() {
        let cafe = "CAFE";
        // The edited hold, other holds of the same sync, those still held in the next
        // one, and what posted by then.
        type Rows<'a> = &'a [(&'a str, u32, &'a str)];
        let cases: [(&str, &str, Rows, Rows, Rows); 10] = [
            (
                "two posted rows fit",
                "-50.00",
                &[],
                &[],
                &[(cafe, 11, "-60.00"), (cafe, 11, "-58.00")],
            ),
            (
                "the other hold fits too",
                "-50.00",
                &[(cafe, 10, "-48.00")],
                &[],
                &[(cafe, 11, "-57.60")],
            ),
            (
                "the other hold is still held",
                "-50.00",
                &[(cafe, 10, "-48.00")],
                &[(cafe, 10, "-48.00")],
                &[(cafe, 11, "-57.60")],
            ),
            (
                "the other hold has the amount",
                "-50.00",
                &[(cafe, 10, "-60.00")],
                &[],
                &[(cafe, 11, "-60.00")],
            ),
            (
                "too much for a tip",
                "-50.00",
                &[],
                &[],
                &[(cafe, 11, "-70.00")],
            ),
            ("much less", "-50.00", &[], &[], &[(cafe, 11, "-20.00")]),
            ("another shop", "-50.00", &[], &[], &[("BAR", 11, "-60.00")]),
            (
                "posted before the hold",
                "-50.00",
                &[],
                &[],
                &[(cafe, 7, "-60.00")],
            ),
            (
                "too long after",
                "-50.00",
                &[],
                &[],
                &[(cafe, 18, "-60.00")],
            ),
            ("a refund", "-50.00", &[], &[], &[(cafe, 11, "60.00")]),
        ];
        for (case, amount, others, still, posted) in cases {
            let conn = db::open_in_memory().unwrap();
            let held = |rows: Rows| -> Vec<serde_json::Value> {
                let rows = rows.iter().enumerate();
                rows.map(|(i, (name, day, amount))| hold(&format!("H{i}"), d(*day), amount, name))
                    .collect()
            };
            let mut first = held(others);
            first.push(hold("P", d(10), amount, cafe));
            apply(&conn, &bank(first.into()), d(1), d(10)).unwrap();
            categorize_by_hand(&conn, "sfin:A:P");
            let mut second = held(still);
            for (i, (name, day, amount)) in posted.iter().enumerate() {
                second.push(row(&format!("T{i}"), d(*day), amount, name));
            }
            apply(&conn, &bank(second.into()), d(1), d(11)).unwrap();
            assert!(ids(&conn).contains(&"sfin:A:P".to_string()), "{case}");
            for t in db::all_txns(&conn).unwrap() {
                let edited = t.category_source == CategorySource::User;
                assert_eq!(edited, t.id == "sfin:A:P", "{case}");
            }
        }
    }

    #[test]
    fn only_a_gas_pumps_hold_posts_with_any_amount() {
        for (name, held) in [("VENMO PAYMENT", "-100.00"), ("SHELL OIL", "-5.40")] {
            let conn = db::open_in_memory().unwrap();
            let set = bank(serde_json::json!([hold("P", d(10), held, name)]));
            apply(&conn, &set, d(1), d(10)).unwrap();
            categorize_by_hand(&conn, "sfin:A:P");
            let set = bank(serde_json::json!([row("T", d(11), "-20.00", name)]));
            apply(&conn, &set, d(1), d(11)).unwrap();
            assert_eq!(ids(&conn), ["sfin:A:P", "sfin:A:T"], "{name}");
        }
    }

    #[test]
    fn error_naming_no_bank_keeps_edited_holds() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(10), "-50.00", "CAFE")]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        categorize_by_hand(&conn, "sfin:A:P");
        // The hold can be missing because of the error, and the new row be another visit.
        let mut set = bank(serde_json::json!([row("T", d(12), "-60.00", "CAFE")]));
        set.errors = vec!["Something went wrong".into()];
        apply(&conn, &set, d(1), d(20)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P", "sfin:A:T"]);
        set.errors.clear();
        apply(&conn, &set, d(1), d(20)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T").1, CategorySource::None);
    }

    fn file_copy(conn: &Connection, id: &str, date: &str, name: &str, amount: Cents) {
        let mut copy = db::sample_txn(id, "sfin:A", date, name, amount);
        copy.source = "csv".into();
        db::upsert_txn(conn, &copy).unwrap();
    }

    fn total(conn: &Connection) -> Cents {
        let txns = db::all_txns(conn).unwrap();
        txns.iter().map(|t| t.amount_cents).sum()
    }

    fn set_note(conn: &Connection, id: &str) {
        assert!(db::set_txn_note(conn, id, "split").unwrap());
    }

    #[test]
    fn posting_hold_keeps_a_second_purchase_the_import_added() {
        for other_day in [14, 15, 16] {
            let conn = db::open_in_memory().unwrap();
            let held = bank(serde_json::json!([hold(
                "H",
                d(15),
                "-4.50",
                "BLUE BOTTLE"
            )]));
            apply(&conn, &held, d(1), d(15)).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.csv");
            let rows = [other_day, 15].map(|day| format!("11/{day}/2026,BLUE BOTTLE,-4.50\n"));
            std::fs::write(&file, format!("Date,Description,Amount\n{}", rows.concat())).unwrap();
            let r = crate::import::import_file(&conn, &file, Some("sfin:A")).unwrap();
            assert_eq!((r.added, r.skipped), (1, 1));
            let posted = bank(serde_json::json!([row("H", d(15), "-4.50", "BLUE BOTTLE")]));
            apply(&conn, &posted, d(1), d(16)).unwrap();
            assert_eq!(total(&conn), -900, "the other on the {other_day}th");
        }
    }

    #[test]
    fn posting_hold_keeps_the_same_purchase_of_another_day() {
        // The copy's day; the hold is from the 15th and posts on the 16th.
        for (day, left) in [(13, -580), (14, -580), (15, -290), (16, -290), (17, -580)] {
            let conn = db::open_in_memory().unwrap();
            apply(&conn, &bank(serde_json::json!([])), d(1), d(14)).unwrap();
            file_copy(&conn, "csv1", &d(day).to_string(), "MTA FARE", -290);
            let held = bank(serde_json::json!([hold("H", d(15), "-2.90", "MTA FARE")]));
            apply(&conn, &held, d(1), d(15)).unwrap();
            let posted = bank(serde_json::json!([row("H", d(16), "-2.90", "MTA FARE")]));
            apply(&conn, &posted, d(1), d(16)).unwrap();
            assert_eq!(total(&conn), left, "copy of the {day}th");
        }
    }

    #[test]
    fn undated_hold_listed_for_long_passes_on_its_category() {
        let undated = |name: &str| {
            bank(serde_json::json!([
                {"id": "P", "posted": 0, "amount": "-80.00", "description": name, "pending": true}
            ]))
        };
        let listed_until_the_11th = |name: &str| {
            let conn = db::open_in_memory().unwrap();
            for day in [d(1), d(6), d(11)] {
                apply(&conn, &undated(name), d(1), day).unwrap();
                categorize_by_hand(&conn, "sfin:A:P");
            }
            conn
        };
        // Under another name, on the day it was made or the day after it was last listed.
        for day in [d(1), d(12)] {
            let conn = listed_until_the_11th("HTL AUTH 991");
            let posted = bank(serde_json::json!([row("T", day, "-80.00", "MARRIOTT")]));
            apply(&conn, &posted, d(1), d(12)).unwrap();
            assert_eq!(ids(&conn), ["sfin:A:T"]);
            assert_eq!(category(&conn, "sfin:A:T").1, CategorySource::User);
        }
        // With a day between the hold going and its row arriving.
        let conn = listed_until_the_11th("MARRIOTT");
        apply(&conn, &bank(serde_json::json!([])), d(1), d(12)).unwrap();
        let posted = bank(serde_json::json!([row("T", d(13), "-80.00", "MARRIOTT")]));
        apply(&conn, &posted, d(1), d(13)).unwrap();
        assert_eq!(category(&conn, "sfin:A:T").1, CategorySource::User);
        // Never posted: it goes a week after it was last listed.
        let conn = listed_until_the_11th("MARRIOTT");
        apply(&conn, &bank(serde_json::json!([])), d(1), d(18)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P"]);
        assert!(
            db::meta_get(&conn, META_HOLDS_LISTED)
                .unwrap()
                .unwrap()
                .contains("sfin:A:P")
        );
        apply(&conn, &bank(serde_json::json!([])), d(1), d(19)).unwrap();
        assert!(ids(&conn).is_empty());
        let listed = db::meta_get(&conn, META_HOLDS_LISTED).unwrap();
        assert_eq!(listed.as_deref(), Some("{}"));
    }

    #[test]
    fn dated_hold_listed_for_long_waits_for_its_posted_row() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(5), "-300.00", "HOTEL")]));
        for day in [d(5), d(10), d(16)] {
            apply(&conn, &held, d(1), day).unwrap();
        }
        let dining = categorize_by_hand(&conn, "sfin:A:P");
        // Gone a day before its row comes.
        apply(&conn, &bank(serde_json::json!([])), d(1), d(17)).unwrap();
        let posted = bank(serde_json::json!([row("T", d(18), "-300.00", "HOTEL")]));
        apply(&conn, &posted, d(1), d(18)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T"), (dining, CategorySource::User));
    }

    #[test]
    fn note_of_the_copy_does_not_cost_the_holds_category() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(9)).unwrap();
        let held = bank(serde_json::json!([hold("P", d(10), "-80.00", "HOTEL")]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        let dining = categorize_by_hand(&conn, "sfin:A:P");
        file_copy(&conn, "copy", "2026-11-14", "HOTEL", -8000);
        set_note(&conn, "copy");
        let posted = bank(serde_json::json!([row("T", d(14), "-80.00", "HOTEL")]));
        apply(&conn, &posted, d(1), d(14)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T"), (dining, CategorySource::User));
        let kept = db::txn(&conn, "sfin:A:T").unwrap().unwrap();
        assert_eq!(kept.notes.as_deref(), Some("split"));

        // With a category on both, the hold keeps its own until its row comes.
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &held, d(1), d(10)).unwrap();
        file_copy(&conn, "copy", "2026-11-14", "HOTEL", -8000);
        for id in ["sfin:A:P", "copy"] {
            categorize_by_hand(&conn, id);
        }
        apply(&conn, &posted, d(1), d(14)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P", "sfin:A:T"]);
    }

    #[test]
    fn row_with_a_file_copy_does_not_take_another_shops_category() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(10), "-40.00", "SHELL OIL")]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        categorize_by_hand(&conn, "sfin:A:P");
        file_copy(&conn, "copy", "2026-11-14", "KROGER", -4000);
        let posted = bank(serde_json::json!([row("T", d(14), "-40.00", "KROGER")]));
        apply(&conn, &posted, d(1), d(14)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P", "sfin:A:T"]);
        assert_ne!(category(&conn, "sfin:A:T").1, CategorySource::User);
    }

    #[test]
    fn category_of_the_copy_and_note_of_the_hold_are_both_kept() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(14)).unwrap();
        file_copy(&conn, "copy", "2026-11-15", "TRADER JOES", -5421);
        let dining = categorize_by_hand(&conn, "copy");
        let held = bank(serde_json::json!([hold(
            "T",
            d(15),
            "-54.21",
            "TRADER JOES"
        )]));
        apply(&conn, &held, d(1), d(15)).unwrap();
        set_note(&conn, "sfin:A:T");
        let posted = bank(serde_json::json!([row(
            "T",
            d(16),
            "-54.21",
            "TRADER JOES"
        )]));
        apply(&conn, &posted, d(1), d(16)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        assert_eq!(category(&conn, "sfin:A:T"), (dining, CategorySource::User));
        let kept = db::txn(&conn, "sfin:A:T").unwrap().unwrap();
        assert_eq!(kept.notes.as_deref(), Some("split"));
    }

    #[test]
    fn account_without_a_transaction_list_keeps_its_holds() {
        let conn = db::open_in_memory().unwrap();
        let held = bank(serde_json::json!([hold("P", d(1), "-300.00", "HOTEL")]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        apply(&conn, &bank(serde_json::Value::Null), d(1), d(11)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:P"]);
        apply(&conn, &bank(serde_json::json!([])), d(1), d(11)).unwrap();
        assert!(ids(&conn).is_empty());
    }

    #[test]
    fn category_moved_from_a_hold_keeps_the_time_it_was_picked() {
        use crate::cloud_sync::{Config, sync_with};
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        let mut share = || {
            let (file, _) = sync_with(&conn, &mut config, &[], |_| Ok(())).unwrap();
            file.unwrap().entries
        };
        let held = bank(serde_json::json!([hold("P", d(10), "-80.00", "HOTEL")]));
        apply(&conn, &held, d(1), d(10)).unwrap();
        categorize_by_hand(&conn, "sfin:A:P");
        let picked = share()["txn:sfin:A:P"].time;
        let posted = bank(serde_json::json!([row("T", d(12), "-80.00", "HOTEL")]));
        apply(&conn, &posted, d(1), d(12)).unwrap();
        assert_eq!(share()["txn:sfin:A:T"].time, picked);
    }

    /// Imports a statement from 1 November up to its rows into `sfin:A`.
    fn import_statement(conn: &Connection, rows: &str) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("statement.csv");
        std::fs::write(&file, format!("Date,Description,Amount\n{rows}")).unwrap();
        crate::import::import_file(conn, &file, Some("sfin:A")).unwrap();
    }

    #[test]
    fn statement_imported_while_an_undated_hold_was_listed_is_not_kept_twice() {
        let conn = db::open_in_memory().unwrap();
        let mut undated = hold("H", d(10), "-33.74", "KROGER");
        undated["posted"] = 0.into();
        for day in 10..=14 {
            apply(&conn, &bank(serde_json::json!([undated])), d(1), d(day)).unwrap();
        }
        import_statement(&conn, "11/14/2026,KROGER,-33.74\n");
        let posted = bank(serde_json::json!([row("H", d(14), "-33.74", "KROGER")]));
        apply(&conn, &posted, d(1), d(15)).unwrap();
        assert_eq!(ids(&conn), ["sfin:A:H"]);
    }

    #[test]
    fn statement_with_the_posted_day_or_amount_of_a_hold_is_not_kept_twice() {
        // (hold: day, amount, name), (posted: day, amount, name)
        for (held, posted) in [
            ((10, "-33.74", "KROGER"), (13, "-33.74", "KROGER")),
            ((10, "-40.00", "LUIGIS"), (11, "-48.00", "LUIGIS")),
            ((10, "-33.74", "POS AUTH 0099"), (11, "-33.74", "KROGER")),
        ] {
            let conn = db::open_in_memory().unwrap();
            let listed = hold("H", d(held.0), held.1, held.2);
            apply(&conn, &bank(serde_json::json!([listed])), d(1), d(10)).unwrap();
            import_statement(
                &conn,
                &format!("11/{}/2026,{},{}\n", posted.0, posted.2, posted.1),
            );
            let row = row("H", d(posted.0), posted.1, posted.2);
            apply(&conn, &bank(serde_json::json!([row])), d(1), d(posted.0)).unwrap();
            assert_eq!(ids(&conn), ["sfin:A:H"], "{held:?} {posted:?}");
        }
    }

    #[test]
    fn missing_field_costs_only_its_own_row() {
        let mut set = bank(serde_json::json!([
            row("T", d(5), "-1.00", "KROGER"),
            {"id": "no amount", "posted": 1},
            {"posted": 1, "amount": "-2.00"}
        ]));
        let odd = serde_json::json!({"id": "B", "name": null, "balance-date": "today"});
        set.accounts.push(serde_json::from_value(odd).unwrap());
        let conn = db::open_in_memory().unwrap();
        let report = apply(&conn, &set, d(1), d(10)).unwrap();
        assert_eq!((report.accounts, report.updated), (2, 1));
        assert_eq!(report.errors.len(), 2, "{:?}", report.errors);
        assert_eq!(ids(&conn), ["sfin:A:T"]);
        let name = |id: &str| db::account(&conn, id).unwrap().unwrap().name;
        assert_eq!(
            (name("sfin:A"), name("sfin:B")),
            ("Checking".into(), "Account".into())
        );

        // A name left out later does not blank the known one.
        set.accounts[0].name = String::new();
        apply(&conn, &set, d(1), d(10)).unwrap();
        assert_eq!(name("sfin:A"), "Checking");
    }

    #[test]
    fn list_that_is_missing_does_not_close_the_window() {
        let conn = db::open_in_memory().unwrap();
        apply(&conn, &bank(serde_json::json!([])), d(1), d(1)).unwrap();
        set_item_syncs(&conn, "2026-11-01T12:00:00Z");
        apply(&conn, &bank(serde_json::Value::Null), d(1), d(20)).unwrap();
        // Days 1 to 20 were never sent.
        assert!(window_start(&conn, d(20)).unwrap() <= d(1));

        // Nor does another account of the bank close it.
        let mut two = bank(serde_json::Value::Null);
        let mut savings = bank(serde_json::json!([])).accounts.remove(0);
        savings.id = "B".into();
        two.accounts.push(savings);
        apply(&conn, &two, d(1), d(20)).unwrap();
        assert!(window_start(&conn, d(20)).unwrap() <= d(1));
    }

    #[test]
    fn choice_on_an_undated_hold_goes_to_the_row_that_replaced_it() {
        let conn = db::open_in_memory().unwrap();
        let mut undated = hold("H", d(17), "-4.50", "BLUE BOTTLE");
        undated["posted"] = 0.into();
        let other = row("T0", d(18), "-4.50", "BLUE BOTTLE");
        apply(&conn, &bank(serde_json::json!([undated])), d(1), d(17)).unwrap();
        let picked = categorize_by_hand(&conn, "sfin:A:H");
        for day in 18..=20 {
            apply(
                &conn,
                &bank(serde_json::json!([undated, other])),
                d(1),
                d(day),
            )
            .unwrap();
        }
        let posted = row("T", d(21), "-4.50", "BLUE BOTTLE");
        apply(
            &conn,
            &bank(serde_json::json!([other, posted])),
            d(1),
            d(21),
        )
        .unwrap();
        assert_eq!(category(&conn, "sfin:A:T"), (picked, CategorySource::User));
    }
}
