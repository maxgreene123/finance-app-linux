//! Net worth over time and the totals of a transaction list. The series is the same as
//! `netWorthSeries` in Finance for iPhone and Mac, so both apps show the same numbers.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use chrono::{Datelike, Duration, Months, NaiveDate};

use crate::db::Cashflow;
use crate::model::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetWorthPoint {
    pub date: NaiveDate,
    pub cents: Cents,
}

/// How far back the net worth chart goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartRange {
    Week,
    Month,
    Quarter,
    YearToDate,
    Year,
}

impl ChartRange {
    /// In the order of the buttons.
    pub const ALL: [ChartRange; 5] = [
        ChartRange::Week,
        ChartRange::Month,
        ChartRange::Quarter,
        ChartRange::YearToDate,
        ChartRange::Year,
    ];

    pub fn start(self, today: NaiveDate) -> NaiveDate {
        match self {
            ChartRange::Week => today - Duration::days(7),
            ChartRange::Month => today - Months::new(1),
            ChartRange::Quarter => today - Months::new(3),
            ChartRange::YearToDate => today.with_day(1).unwrap().with_month(1).unwrap(),
            ChartRange::Year => today - Months::new(12),
        }
    }
}

/// Daily net worth of the visible accounts, carrying each account's last recorded balance
/// forward. Before the first record, balances are walked back through transactions. The
/// last point is today's; it is the only one when nothing is older.
pub fn net_worth_series(
    accounts: &[Account],
    txns: &[Txn],
    history: &[BalancePoint],
    from: NaiveDate,
    today: NaiveDate,
) -> Vec<NetWorthPoint> {
    let visible: HashSet<&str> = accounts
        .iter()
        .filter(|a| !a.hidden)
        .map(|a| a.id.as_str())
        .collect();
    let mut points: Vec<&BalancePoint> = history
        .iter()
        .filter(|p| visible.contains(p.account_id.as_str()))
        .collect();
    points.sort_by_key(|p| p.date);
    let now = NetWorthPoint {
        date: today,
        cents: accounts
            .iter()
            .filter(|a| !a.hidden)
            .map(|a| a.balance_cents)
            .sum(),
    };
    let posted = || {
        txns.iter()
            .filter(|t| !t.pending && visible.contains(t.account_id.as_str()))
    };
    let first_txn = posted().map(|t| t.date).min();
    let earliest = points
        .first()
        .map(|p| p.date)
        .into_iter()
        .chain(first_txn.map(|d| d - Duration::days(1)))
        .min();
    let Some(start) = earliest.map(|d| d.max(from)).filter(|d| *d < today) else {
        return vec![now];
    };

    // Where each account's walk back starts: its first record, else today's balance.
    let mut anchor: HashMap<&str, (NaiveDate, Cents)> = HashMap::new();
    for p in &points {
        anchor.entry(&p.account_id).or_insert((p.date, p.cents));
    }
    for a in accounts.iter().filter(|a| !a.hidden) {
        anchor.entry(&a.id).or_insert((today, a.balance_cents));
    }
    let mut flows: HashMap<(&str, NaiveDate), Cents> = HashMap::new();
    for t in posted().filter(|t| t.date > start) {
        *flows.entry((&t.account_id, t.date)).or_default() += t.amount_cents;
    }
    let days = (today - start).num_days() as usize;
    let mut back = vec![0; days];
    for (id, (day, cents)) in anchor {
        let mut running = cents;
        let mut day = day.min(today);
        while day > start {
            running -= flows.get(&(id, day)).copied().unwrap_or(0);
            day -= Duration::days(1);
            back[(day - start).num_days() as usize] += running;
        }
    }

    let mut last: HashMap<&str, Cents> = HashMap::new();
    let mut recorded = 0;
    let mut points = points.into_iter().peekable();
    let mut out = Vec::with_capacity(days + 1);
    for (date, back) in start.iter_days().zip(back) {
        while let Some(p) = points.next_if(|p| p.date <= date) {
            recorded += p.cents - last.insert(&p.account_id, p.cents).unwrap_or(0);
        }
        out.push(NetWorthPoint {
            date,
            cents: recorded + back,
        });
    }
    out.push(now);
    out
}

/// Change over a series, "+$1,234 · +3.2%". Percent only makes sense for positive
/// balances; debts show the dollars alone. `None` when it rounds to $0.
pub fn change_label(first: Cents, current: Cents) -> Option<String> {
    let change = current - first;
    if change.abs() < 50 {
        return None;
    }
    let sign = if change > 0 { "+" } else { "" };
    let mut label = format!("{sign}{}", format_money_short(change));
    if first > 0 && current >= 0 {
        let percent = change as f64 / first as f64 * 100.0;
        if percent.abs() >= 0.05 {
            let _ = write!(label, " · {percent:+.1}%");
        }
    }
    Some(label)
}

/// A series as SVG path commands in a box of 1 by 1, y down.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChartShape {
    pub line: String,
    /// The line closed along the bottom.
    pub area: String,
    /// Height of each point, 0 at the top.
    pub heights: Vec<f32>,
}

/// Empty for fewer than two points: there is no line to draw.
pub fn chart_shape(series: &[NetWorthPoint]) -> ChartShape {
    if series.len() < 2 {
        return ChartShape::default();
    }
    let low = series.iter().map(|p| p.cents).min().unwrap_or(0) as f64;
    let high = series.iter().map(|p| p.cents).max().unwrap_or(0) as f64;
    // Room above and below. At least a dollar, so an unchanged balance is a line in the middle.
    let pad = ((high - low) * 0.12).max(100.0);
    let heights: Vec<f32> = series
        .iter()
        .map(|p| ((high + pad - p.cents as f64) / (high - low + 2.0 * pad)) as f32)
        .collect();
    let mut line = String::new();
    for (i, y) in heights.iter().enumerate() {
        let x = i as f32 / (series.len() - 1) as f32;
        let command = if i == 0 { 'M' } else { 'L' };
        let _ = write!(line, "{command}{x:.5} {y:.5} ");
    }
    ChartShape {
        area: format!("{line}L1 1 L0 1 Z"),
        line,
        heights,
    }
}

/// Income and spending of listed transactions, counted as `db::cashflow` counts them, so a
/// list opened from the dashboard adds up to the number that was clicked.
pub fn totals<'a>(
    txns: impl Iterator<Item = &'a Txn>,
    kinds: &HashMap<i64, CategoryKind>,
) -> Cashflow {
    let mut sum = Cashflow::default();
    for t in txns.filter(|t| !t.is_uncounted_transfer()) {
        match t.category_id.and_then(|id| kinds.get(&id)) {
            Some(CategoryKind::Income) => sum.income += t.amount_cents,
            Some(CategoryKind::Expense) => sum.spending -= t.amount_cents,
            Some(CategoryKind::Transfer) => {}
            None if t.amount_cents > 0 => sum.income += t.amount_cents,
            None => sum.spending -= t.amount_cents,
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, sample_account, sample_txn};

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn balance(account: &str, date: &str, cents: Cents) -> BalancePoint {
        BalancePoint {
            account_id: account.into(),
            date: d(date),
            cents,
        }
    }

    fn cents(series: &[NetWorthPoint]) -> Vec<Cents> {
        series.iter().map(|p| p.cents).collect()
    }

    // As in FinanceCoreTests.swift.
    #[test]
    fn net_worth_walks_back_before_first_snapshot() {
        let today = d("2026-11-19");
        let accounts = [sample_account("a1", "depository", 100000)];
        let txns = [
            sample_txn("t1", "a1", "2026-11-18", "Coffee", -2000),
            sample_txn("t2", "a1", "2026-11-17", "Paycheck", 50000),
        ];
        let history = [balance("a1", "2026-11-19", 100000)];
        let from = today - Duration::days(30);
        let series = net_worth_series(&accounts, &txns, &history, from, today);
        assert_eq!(cents(&series), [52000, 102000, 100000, 100000]);
        assert_eq!(series[0].date, d("2026-11-16"));
    }

    #[test]
    fn net_worth_carries_snapshots_forward_and_skips_hidden_and_pending() {
        let today = d("2026-11-10");
        let mut hidden = sample_account("h", "depository", 999999);
        hidden.hidden = true;
        let accounts = [
            sample_account("a", "depository", 700),
            sample_account("card", "credit", -300),
            hidden,
        ];
        let mut pending = sample_txn("p", "a", "2026-11-08", "HOLD", -5000);
        pending.pending = true;
        let txns = [pending, sample_txn("t", "h", "2026-11-01", "X", -1)];
        let history = [
            balance("a", "2026-11-06", 500),
            balance("h", "2026-11-05", 1),
            balance("card", "2026-11-08", -200),
            balance("a", "2026-11-09", 600),
        ];
        let series = net_worth_series(&accounts, &txns, &history, d("2026-10-01"), today);
        // The card had no transactions, so its first record also holds for the days before it.
        assert_eq!(cents(&series), [300, 300, 300, 400, 400]);
        assert_eq!(series[0].date, d("2026-11-06"));

        // A later start keeps what was recorded before it.
        let series = net_worth_series(&accounts, &txns, &history, d("2026-11-09"), today);
        assert_eq!(cents(&series), [400, 400]);
    }

    #[test]
    fn net_worth_without_history_is_todays_balance() {
        let today = d("2026-11-10");
        let from = d("2026-01-01");
        assert_eq!(
            cents(&net_worth_series(&[], &[], &[], from, today)),
            [0],
            "no accounts"
        );
        let accounts = [sample_account("a", "depository", 700)];
        let one = [balance("a", "2026-11-10", 700)];
        for history in [&[][..], &one[..]] {
            assert_eq!(
                cents(&net_worth_series(&accounts, &[], history, from, today)),
                [700]
            );
        }
        // January 1: the range is empty.
        let day = d("2026-01-01");
        let old = [balance("a", "2025-12-01", 5)];
        let start = ChartRange::YearToDate.start(day);
        assert_eq!(
            cents(&net_worth_series(&accounts, &[], &old, start, day)),
            [700]
        );
    }

    #[test]
    fn range_starts() {
        let today = d("2026-03-31");
        let starts = ChartRange::ALL.map(|r| r.start(today).to_string());
        assert_eq!(
            starts,
            [
                "2026-03-24",
                "2026-02-28",
                "2025-12-31",
                "2026-01-01",
                "2025-03-31"
            ]
        );
        // From a leap day.
        assert_eq!(ChartRange::Year.start(d("2028-02-29")), d("2027-02-28"));
    }

    #[test]
    fn change_labels() {
        assert_eq!(change_label(500, 500), None);
        assert_eq!(change_label(100000, 99951), None);
        assert_eq!(change_label(100000, 99950).as_deref(), Some("-$1 · -0.1%"));
        assert_eq!(change_label(10000000, 9999500).as_deref(), Some("-$5"));
        assert_eq!(
            change_label(100000, 103200).as_deref(),
            Some("+$32 · +3.2%")
        );
        assert_eq!(
            change_label(100000, 90000).as_deref(),
            Some("-$100 · -10.0%")
        );
        // Debts and a start at zero have no percentage.
        assert_eq!(change_label(-100000, -90000).as_deref(), Some("+$100"));
        assert_eq!(change_label(0, 90000).as_deref(), Some("+$900"));
        assert_eq!(change_label(100000, -90000).as_deref(), Some("-$1,900"));
    }

    #[test]
    fn chart_shapes() {
        let points = |values: &[Cents]| -> Vec<NetWorthPoint> {
            d("2026-11-01")
                .iter_days()
                .zip(values)
                .map(|(date, cents)| NetWorthPoint {
                    date,
                    cents: *cents,
                })
                .collect()
        };
        assert_eq!(chart_shape(&[]), ChartShape::default());
        assert_eq!(chart_shape(&points(&[5])), ChartShape::default());
        assert_eq!(chart_shape(&points(&[5, 5, 5])).heights, [0.5; 3]);
        let shape = chart_shape(&points(&[0, 100000]));
        assert!(shape.heights[0] > 0.8 && shape.heights[1] < 0.2);
        assert!(shape.line.starts_with("M0.00000 ") && shape.line.contains("L1.00000 "));
        assert!(shape.area.ends_with("L1 1 L0 1 Z"));
    }

    #[test]
    fn totals_match_the_dashboard() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("a", "depository", 0)).unwrap();
        let id = |name| db::category_id(&conn, name).unwrap();
        let rows = [
            (-5000, id("Groceries"), CategorySource::Default, false),
            // A refund lowers spending instead of counting as income.
            (1000, id("Groceries"), CategorySource::Rule, false),
            (90000, id("Income"), CategorySource::Default, false),
            (-7, id("Income"), CategorySource::User, false),
            (-300, None, CategorySource::None, false),
            (20, None, CategorySource::None, false),
            (-9999, id("Transfers"), CategorySource::Default, true),
            (-9999, id("Transfers"), CategorySource::User, false),
            (-44, id("Dining"), CategorySource::User, true),
            (-9999, id("Dining"), CategorySource::Default, true),
        ];
        for (i, (amount, category, source, transfer)) in rows.into_iter().enumerate() {
            let mut t = sample_txn(&i.to_string(), "a", "2026-11-05", "X", amount);
            (t.category_id, t.category_source, t.is_transfer) = (category, source, transfer);
            db::upsert_txn(&conn, &t).unwrap();
        }
        let kinds = db::categories(&conn)
            .unwrap()
            .into_iter()
            .map(|c| (c.id, c.kind))
            .collect();
        let listed = totals(db::all_txns(&conn).unwrap().iter(), &kinds);
        assert_eq!(
            listed,
            db::cashflow(&conn, d("2026-11-01"), d("2026-11-30")).unwrap()
        );
        assert_eq!((listed.income, listed.spending), (90013, 4344));
    }
}
