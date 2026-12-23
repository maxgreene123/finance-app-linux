//! Edits made in the window that also re-run the rules, with the same meaning as in
//! Finance for iPhone and Mac.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::categorize::{self, contains_word, normalize_merchant};
use crate::model::*;
use crate::{cloud_sync, db};

/// Drops the choice made by hand, so the rules decide again.
pub fn clear_category(conn: &Connection, txn_id: &str) -> Result<()> {
    db::set_txn_category(conn, txn_id, None, CategorySource::None)?;
    categorize::apply_to(conn, |t| t.id == txn_id)?;
    Ok(())
}

/// A rule worth offering after a category was picked by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleOffer {
    pub pattern: String,
    pub category_id: i64,
    /// Other transactions the rule would move to the category.
    pub others: usize,
}

/// `None` if the rule exists already or would change no other transaction.
pub fn rule_offer(conn: &Connection, picked: &Txn, category_id: i64) -> Result<Option<RuleOffer>> {
    let pattern = categorize::learn_pattern(picked);
    if pattern.is_empty()
        || db::rules(conn)?
            .iter()
            .any(|r| r.category_id == category_id && normalize_merchant(&r.pattern) == pattern)
    {
        return Ok(None);
    }
    let matches = |text: &str| contains_word(&normalize_merchant(text), &pattern);
    let others = db::all_txns(conn)?
        .iter()
        .filter(|t| {
            t.id != picked.id
                && t.category_source != CategorySource::User
                && t.category_id != Some(category_id)
                && (t.merchant_name.as_deref().is_some_and(matches) || matches(&t.name))
        })
        .count();
    Ok((others > 0).then_some(RuleOffer {
        pattern,
        category_id,
        others,
    }))
}

/// How many transactions and rules use a category.
pub fn category_usage(conn: &Connection, id: i64) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM transactions WHERE category_id = ?1),
                (SELECT COUNT(*) FROM rules WHERE category_id = ?1)",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Deletes a custom category with its rules and icon, then categorizes its transactions
/// again. The other devices follow, since sync sees each of these go. One keeps the
/// category if a choice made there still uses it, and it comes back here with that
/// transaction.
pub fn delete_category(conn: &Connection, id: i64) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let name: String = tx
        .query_row("SELECT name FROM categories WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?
        .context("This category is already gone.")?;
    if db::is_built_in_category(&name) {
        bail!("\"{name}\" is a built-in category and can't be deleted.");
    }
    tx.execute("DELETE FROM rules WHERE category_id = ?1", [id])?;
    tx.execute(
        "UPDATE transactions SET category_id = NULL, category_source = 'none',
                                 pending_txn_id = NULL
         WHERE category_id = ?1",
        [id],
    )?;
    let mut icons = cloud_sync::category_icons(&tx)?;
    if icons.remove(&name).is_some() {
        cloud_sync::set_category_icons(&tx, &icons)?;
    }
    db::remember_kind(&tx, &name)?;
    tx.execute("DELETE FROM categories WHERE id = ?1", [id])?;
    tx.commit()?;
    // The rules that are gone only applied to its own transactions.
    categorize::apply_to(conn, |t| t.category_id.is_none())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_sync::{Config, SyncFile, set_icon, snapshot, sync_with};
    use crate::db::{sample_account, sample_txn};

    fn database(rows: &[(&str, &str)]) -> Connection {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("a", "depository", 0)).unwrap();
        for (id, name) in rows {
            db::upsert_txn(&conn, &sample_txn(id, "a", "2026-11-01", name, -900)).unwrap();
        }
        categorize::apply_all(&conn).unwrap();
        conn
    }

    fn category(conn: &Connection, txn: &str) -> (Option<String>, CategorySource) {
        let t = db::txn(conn, txn).unwrap().unwrap();
        let name = db::categories(conn)
            .unwrap()
            .into_iter()
            .find(|c| Some(c.id) == t.category_id)
            .map(|c| c.name);
        (name, t.category_source)
    }

    fn choose(conn: &Connection, txn: &str, category: i64) {
        db::set_txn_category(conn, txn, Some(category), CategorySource::User).unwrap();
    }

    fn sync(conn: &Connection, config: &mut Config, remote: &[SyncFile]) -> SyncFile {
        sync_with(conn, config, remote, |_| Ok(()))
            .unwrap()
            .0
            .unwrap()
    }

    fn id(conn: &Connection, name: &str) -> i64 {
        db::category_id(conn, name).unwrap().unwrap()
    }

    #[test]
    fn cleared_category_is_automatic_again_on_every_device() {
        let rows = [("t1", "NETFLIX"), ("t2", "SOMETHING ELSE")];
        let (a, b) = (database(&rows), database(&rows));
        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        for txn in ["t1", "t2"] {
            choose(&a, txn, id(&a, "Travel"));
        }
        let file = sync(&a, &mut ca, &[]);
        sync(&b, &mut cb, &[file]);
        assert_eq!(
            category(&b, "t1"),
            (Some("Travel".into()), CategorySource::User)
        );

        for txn in ["t1", "t2"] {
            clear_category(&a, txn).unwrap();
        }
        let file = sync(&a, &mut ca, &[]);
        sync(&b, &mut cb, &[file]);
        for conn in [&a, &b] {
            assert_eq!(
                category(conn, "t1"),
                (Some("Subscriptions".into()), CategorySource::Default)
            );
            assert_eq!(category(conn, "t2"), (None, CategorySource::None));
        }
        assert_eq!(snapshot(&a).unwrap(), snapshot(&b).unwrap());
    }

    #[test]
    fn choices_cleared_by_older_versions_become_automatic() {
        let conn = database(&[("t1", "NETFLIX"), ("t2", "NETFLIX")]);
        db::set_txn_category(&conn, "t1", None, CategorySource::User).unwrap();
        choose(&conn, "t2", id(&conn, "Travel"));
        let before = snapshot(&conn).unwrap();
        // Runs whenever a database is opened or imported.
        db::migrate(&conn).unwrap();
        assert_eq!(
            category(&conn, "t1"),
            (Some("Subscriptions".into()), CategorySource::Default)
        );
        assert_eq!(
            category(&conn, "t2"),
            (Some("Travel".into()), CategorySource::User)
        );
        // Not an edit, so nothing goes out to the other devices.
        assert_eq!(snapshot(&conn).unwrap(), before);
    }

    #[test]
    fn rule_offer_counts_what_the_rule_would_change() {
        let conn = database(&[
            ("picked", "ZORBLAX DUNN #1204"),
            ("same", "ZORBLAX DUNN #88"),
            ("by hand", "ZORBLAX DUNN"),
            ("already there", "ZORBLAX DUNN"),
            ("other", "ZORBLAXIAN DUNN"),
        ]);
        let mut payee = sample_txn("payee", "a", "2026-11-02", "POS 77", -100);
        payee.merchant_name = Some("Zorblax Dunn".into());
        db::upsert_txn(&conn, &payee).unwrap();
        let (dining, travel) = (id(&conn, "Dining"), id(&conn, "Travel"));
        choose(&conn, "by hand", travel);
        db::set_txn_category(
            &conn,
            "already there",
            Some(dining),
            CategorySource::Default,
        )
        .unwrap();
        choose(&conn, "picked", dining);
        let picked = db::txn(&conn, "picked").unwrap().unwrap();
        let offer = rule_offer(&conn, &picked, dining).unwrap().unwrap();
        assert_eq!(
            offer,
            RuleOffer {
                pattern: "ZORBLAX DUNN".into(),
                category_id: dining,
                others: 2
            }
        );

        // Taken: the same rule isn't offered twice, but one for another category is.
        categorize::add_contains_rule(&conn, "Zorblax Dunn", dining).unwrap();
        assert_eq!(rule_offer(&conn, &picked, dining).unwrap(), None);
        assert_eq!(category(&conn, "same").0.as_deref(), Some("Dining"));
        assert_eq!(category(&conn, "payee").1, CategorySource::Rule);
        assert_eq!(
            rule_offer(&conn, &picked, travel).unwrap().unwrap().others,
            3
        );
        // Nothing else to change.
        let other = db::txn(&conn, "other").unwrap().unwrap();
        assert_eq!(rule_offer(&conn, &other, travel).unwrap(), None);
    }

    #[test]
    fn rule_offer_shows_the_pattern_the_rule_goes_by() {
        for (picked, other, pattern) in [
            (
                "BLUE HERON CAFE LA CA",
                "BLUE HERON CAFE SEATTLE WA",
                "BLUE HERON CAFE",
            ),
            ("ZORB OIL 5744 MO KS", "ZORB OIL 1111 DENVER CO", "ZORB OIL"),
        ] {
            let conn = database(&[("picked", picked), ("same", picked), ("other", other)]);
            let pets = id(&conn, "Pets");
            choose(&conn, "picked", pets);
            let t = db::txn(&conn, "picked").unwrap().unwrap();
            let offer = rule_offer(&conn, &t, pets).unwrap().unwrap();
            assert_eq!((offer.pattern.as_str(), offer.others), (pattern, 2));
            let moved = categorize::add_contains_rule(&conn, &offer.pattern, pets).unwrap();
            assert_eq!(moved, offer.others);
        }
    }

    #[test]
    fn deleted_category_picked_later_elsewhere_keeps_its_kind() {
        let rows = [("t1", "ZORB"), ("t2", "ZORB")];
        let devices = ["A", "B", "C"].map(|name| (database(&rows), name));
        let [(a, _), (b, _), (c, _)] = &devices;
        let [mut ca, mut cb, mut cc] =
            ["A", "B", "C"].map(|name| Config::for_device(name.to_string()));
        let side = db::add_category(a, "Side job", CategoryKind::Income).unwrap();
        choose(a, "t1", side);
        let file = sync(a, &mut ca, &[]);
        sync(b, &mut cb, std::slice::from_ref(&file));
        sync(c, &mut cc, &[file]);

        delete_category(a, side).unwrap();
        let from_a = sync(a, &mut ca, &[]);
        sync(c, &mut cc, std::slice::from_ref(&from_a));
        assert_eq!(db::category_id(c, "Side job").unwrap(), None);
        // Picked on B before it hears of that.
        choose(b, "t2", id(b, "Side job"));
        let from_b = sync(b, &mut cb, &[from_a]);
        sync(a, &mut ca, std::slice::from_ref(&from_b));
        sync(c, &mut cc, &[from_b]);
        for (conn, name) in &devices {
            let side = db::categories(conn).unwrap().into_iter();
            let side = side.filter(|c| c.name == "Side job").map(|c| c.kind);
            assert_eq!(side.collect::<Vec<_>>(), [CategoryKind::Income], "{name}");
        }
    }

    #[test]
    fn renamed_category_picked_elsewhere_by_its_old_name_keeps_its_kind() {
        let rows = [("t1", "ZORB"), ("t2", "ZORB")];
        let (a, b) = (database(&rows), database(&rows));
        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        let side = db::add_category(&a, "Side job", CategoryKind::Income).unwrap();
        choose(&a, "t1", side);
        let file = sync(&a, &mut ca, &[]);
        sync(&b, &mut cb, &[file]);
        db::rename_category(&a, side, "Freelance").unwrap();
        let from_a = sync(&a, &mut ca, &[]);
        choose(&b, "t2", id(&b, "Side job"));
        let from_b = sync(&b, &mut cb, &[from_a]);
        sync(&a, &mut ca, &[from_b]);
        for conn in [&a, &b] {
            let categories = db::categories(conn).unwrap();
            let old = categories.iter().find(|c| c.name == "Side job").unwrap();
            assert_eq!(old.kind, CategoryKind::Income);
        }
    }

    #[test]
    fn deleted_category_goes_everywhere_and_stays_gone() {
        let rows = [
            ("by hand", "NETFLIX"),
            ("by rule", "ZORBLAX DUNN"),
            ("plain", "SHELL OIL"),
        ];
        let (a, b) = (database(&rows), database(&rows));
        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        let coffee = db::add_category(&a, "Coffee", CategoryKind::Expense).unwrap();
        choose(&a, "by hand", coffee);
        categorize::add_contains_rule(&a, "ZORBLAX DUNN", coffee).unwrap();
        set_icon(&a, "Coffee", Some("mug.fill")).unwrap();
        let file = sync(&a, &mut ca, &[]);
        let from_b = sync(&b, &mut cb, &[file]);
        assert_eq!(category(&b, "by rule").0.as_deref(), Some("Coffee"));

        assert_eq!(category_usage(&a, coffee).unwrap(), (2, 1));
        delete_category(&a, coffee).unwrap();
        // The other device's file still has the category from before.
        let from_a = sync(&a, &mut ca, &[from_b]);
        let from_b = sync(&b, &mut cb, &[from_a]);
        sync(&a, &mut ca, &[from_b]);
        for conn in [&a, &b] {
            assert_eq!(db::category_id(conn, "Coffee").unwrap(), None);
            assert!(db::rules(conn).unwrap().is_empty());
            assert!(cloud_sync::category_icons(conn).unwrap().is_empty());
            assert_eq!(
                category(conn, "by hand"),
                (Some("Subscriptions".into()), CategorySource::Default)
            );
            assert_eq!(category(conn, "by rule"), (None, CategorySource::None));
            assert_eq!(category(conn, "plain").0.as_deref(), Some("Gas"));
            assert!(snapshot(conn).unwrap().is_empty());
        }

        // The name can be used again.
        db::create_category(&a, "Coffee", CategoryKind::Expense).unwrap();
        let from_a = sync(&a, &mut ca, &[]);
        sync(&b, &mut cb, &[from_a]);
        assert!(db::category_id(&b, "Coffee").unwrap().is_some());
    }

    #[test]
    fn built_in_categories_cannot_be_deleted() {
        let conn = database(&[]);
        let error = delete_category(&conn, id(&conn, "Dining")).unwrap_err();
        assert!(error.to_string().contains("built-in"));
        assert!(db::category_id(&conn, "Dining").unwrap().is_some());
        assert!(delete_category(&conn, 9999).is_err());
    }
}
