//! Marks money moving between the user's own accounts (card payments,
//! transfers) so it is not counted as spending or income.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::Connection;

use crate::categorize::{contains_word, normalize_merchant};
use crate::db;
use crate::model::*;

const PAIR_WINDOW_DAYS: i64 = 5;
const PAYMENT_WORDS: &[&str] = &[
    "PAYMENT",
    "PMT",
    "PYMT",
    "TRANSFER",
    "XFER",
    "AUTOPAY",
    "ACH",
    "EPAY",
    "E-PAYMENT",
    "EPAYMENT",
    "PAYMENTS",
    "CRCARDPMT",
    "PYMNTS",
    "AUTOPAYMENT",
    "TRANSFERS",
    "ADVANCE",
    "DISBURSEMENT",
];

fn looks_like_payment(t: &Txn) -> bool {
    let name = normalize_merchant(&t.name);
    PAYMENT_WORDS.iter().any(|w| contains_word(&name, w))
}

/// Recomputes `is_transfer` for all transactions. Returns how many are transfers.
pub fn detect(conn: &Connection) -> Result<usize> {
    let kinds: HashMap<String, String> = db::accounts(conn)?
        .into_iter()
        .map(|a| (a.id, a.kind))
        .collect();
    let txns = db::all_txns(conn)?;

    // Pair opposite amounts across accounts within the window. One side must be
    // credit/loan or read like a payment, so a $50 buy and $50 refund don't pair.
    let mut by_amount: HashMap<Cents, Vec<usize>> = HashMap::new();
    for (i, t) in txns.iter().enumerate() {
        if !t.pending && t.amount_cents > 0 {
            by_amount.entry(t.amount_cents).or_default().push(i);
        }
    }
    let liability = |t: &Txn| {
        kinds
            .get(&t.account_id)
            .is_some_and(|k| is_liability_type(k))
    };
    let loan = |t: &Txn| kinds.get(&t.account_id).is_some_and(|k| k == "loan");
    let mut pairs: Vec<(bool, i64, usize, usize)> = Vec::new();
    for (i, out) in txns.iter().enumerate() {
        if out.pending || out.amount_cents >= 0 {
            continue;
        }
        for &j in by_amount.get(&-out.amount_cents).into_iter().flatten() {
            let inn = &txns[j];
            let gap = (inn.date - out.date).num_days().abs();
            if inn.account_id == out.account_id || gap > PAIR_WINDOW_DAYS {
                continue;
            }
            let payment = looks_like_payment(inn) || looks_like_payment(out);
            // Money into a card or loan from elsewhere is a payment, and money out of
            // a loan is its payout; a card purchase next to an equal deposit is neither.
            let payout = loan(out) && !liability(inn);
            if payment || payout || (liability(inn) && !liability(out)) {
                pairs.push((!payment, gap, i, j));
            }
        }
    }
    // Best pairs first, so a check does not claim the inflow of a card payment.
    pairs.sort_unstable();
    let mut transfer: HashSet<usize> = HashSet::new();
    for (_, _, i, j) in pairs {
        if !transfer.contains(&i) && !transfer.contains(&j) {
            transfer.extend([i, j]);
        }
    }

    let tx = conn.unchecked_transaction()?;
    for (i, t) in txns.iter().enumerate() {
        let now = transfer.contains(&i);
        if now != t.is_transfer {
            db::set_txn_transfer(&tx, &t.id, now)?;
        }
    }
    tx.commit()?;
    Ok(transfer.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{sample_account, sample_txn};

    #[test]
    fn loan_payout_and_cash_advance_pair() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("chk", "depository", 0)).unwrap();
        db::upsert_account(&conn, &sample_account("loan", "loan", 0)).unwrap();
        db::upsert_account(&conn, &sample_account("card", "credit", 0)).unwrap();
        let rows = [
            ("payout", "loan", "2026-11-03", "LOAN FUNDING", -500000),
            ("funds", "chk", "2026-11-04", "DEPOSIT", 500000),
            ("advance", "card", "2026-11-10", "CASH ADVANCE", -20000),
            ("cash", "chk", "2026-11-10", "DEPOSIT", 20000),
            ("buy", "card", "2026-11-15", "BEST BUY", -9900),
            ("pay", "chk", "2026-11-15", "DEPOSIT", 9900),
        ];
        for (id, acc, date, name, amt) in rows {
            db::upsert_txn(&conn, &sample_txn(id, acc, date, name, amt)).unwrap();
        }
        assert_eq!(detect(&conn).unwrap(), 4);
        let is = |id: &str| db::txn(&conn, id).unwrap().unwrap().is_transfer;
        assert!(is("payout") && is("funds") && is("advance") && is("cash"));
        assert!(!is("buy") && !is("pay"));
    }

    #[test]
    fn pairs_card_payment_and_ignores_unrelated() {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("chk", "depository", 100000)).unwrap();
        db::upsert_account(&conn, &sample_account("amex", "credit", -50000)).unwrap();
        db::upsert_account(&conn, &sample_account("sav", "depository", 100000)).unwrap();
        let rows = [
            (
                "pay-out",
                "chk",
                "2026-11-03",
                "AMEX EPAYMENT ACH PMT",
                -84210,
            ),
            (
                "pay-in",
                "amex",
                "2026-11-05",
                "ONLINE PAYMENT - THANK YOU",
                84210,
            ),
            ("grocery", "chk", "2026-11-04", "KROGER", -5000),
            ("refund", "sav", "2026-11-04", "SOME REFUND", 5000),
            ("far", "amex", "2026-11-20", "PAYMENT", 1234),
            ("far-out", "chk", "2026-11-01", "CHECK 101", -1234),
        ];
        for (id, acc, date, name, amt) in rows {
            db::upsert_txn(&conn, &sample_txn(id, acc, date, name, amt)).unwrap();
        }

        assert_eq!(detect(&conn).unwrap(), 2);
        let is = |id: &str| db::txn(&conn, id).unwrap().unwrap().is_transfer;
        assert!(is("pay-out") && is("pay-in"));
        assert!(!is("grocery") && !is("refund") && !is("far") && !is("far-out"));
    }
    /// Runs `detect` on (id, account, date, name, amount) rows in a checking,
    /// a savings, and a card account. Returns the ids marked as transfers.
    fn detected(rows: &[(&str, &str, &str, &str, Cents)]) -> Vec<String> {
        let conn = db::open_in_memory().unwrap();
        for (id, kind) in [
            ("chk", "depository"),
            ("sav", "depository"),
            ("amex", "credit"),
        ] {
            db::upsert_account(&conn, &sample_account(id, kind, 0)).unwrap();
        }
        for (id, acc, date, name, amt) in rows {
            db::upsert_txn(&conn, &sample_txn(id, acc, date, name, *amt)).unwrap();
        }
        detect(&conn).unwrap();
        let mut ids: Vec<String> = db::all_txns(&conn)
            .unwrap()
            .into_iter()
            .filter(|t| t.is_transfer)
            .map(|t| t.id)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn payment_words_need_boundaries() {
        let looks =
            |name: &str| looks_like_payment(&sample_txn("t", "a", "2026-11-01", name, -100));
        for name in [
            "COACH OUTLET",
            "BEACH PARKING",
            "TEACHERS PET",
            "RECURRING PAYMENT AUTHORIZED ON 11/02 NETFLIX.COM",
        ] {
            assert!(!looks(name), "{name}");
        }
        for name in [
            "AMEX EPAYMENT 1234",
            "CHASE CREDIT CRCARDPMT",
            "DISCOVER DC PYMNTS",
            "DISCOVER E-PAYMENT",
            "ACH TRANSFER",
        ] {
            assert!(looks(name), "{name}");
        }
        assert!(
            detected(&[
                ("buy", "chk", "2026-11-02", "COACH OUTLET", -5000),
                ("in", "sav", "2026-11-02", "SOME REFUND", 5000),
            ])
            .is_empty()
        );
    }

    #[test]
    fn closest_payment_wins() {
        assert_eq!(
            detected(&[
                ("check", "chk", "2026-11-01", "CHECK 101", -50000),
                ("pay-out", "chk", "2026-11-05", "AMEX EPAYMENT", -50000),
                ("pay-in", "amex", "2026-11-05", "THANK YOU", 50000),
            ]),
            ["pay-in", "pay-out"]
        );
        // A payment beats a closer row that does not read like one.
        assert_eq!(
            detected(&[
                ("check", "chk", "2026-11-05", "CHECK 101", -50000),
                ("pay-out", "chk", "2026-11-03", "AMEX EPAYMENT", -50000),
                ("pay-in", "amex", "2026-11-05", "THANK YOU", 50000),
            ]),
            ["pay-in", "pay-out"]
        );
    }

    #[test]
    fn card_purchase_does_not_pair_with_deposit() {
        assert!(
            detected(&[
                ("buy", "amex", "2026-11-04", "KROGER", -5000),
                ("deposit", "chk", "2026-11-04", "MOBILE DEPOSIT", 5000),
            ])
            .is_empty()
        );
    }
}
