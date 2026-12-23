//! Categorization, first match wins: manual choice, user rules by priority,
//! transfers, built-in rules (`defaults.rs`), else uncategorized.

mod defaults;

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::db;
use crate::model::*;

pub use defaults::DEFAULT_RULES;

/// Uppercases and strips the noise banks add to descriptions: processor
/// prefixes, store numbers, card suffixes, trailing state codes.
pub fn normalize_merchant(raw: &str) -> String {
    normalize(raw, false)
}

/// `normalize_merchant`, but a starred word such as "*EATS" stays. Only for the
/// built-in rules: saved rules, on every device, hold patterns made without it.
fn normalize_with_starred_words(raw: &str) -> String {
    normalize(raw, true)
}

/// True if the cleaned names have a word of four or more letters in common, as
/// "CHECKCARD 1115 TRADER JOES" and "TRADER JOE S #552" do.
pub(crate) fn shares_word(a: &str, b: &str) -> bool {
    let (a, b) = (normalize_merchant(a), normalize_merchant(b));
    let long = |w: &&str| w.len() >= 4;
    a.split_whitespace()
        .filter(long)
        .any(|w| b.split_whitespace().filter(long).any(|v| v == w))
}

/// True if the built-in rules know the merchant as a gas station.
pub(crate) fn is_gas_station(t: &Txn) -> bool {
    let payee = t.merchant_name.as_deref().unwrap_or_default();
    let names = normalize_merchant(&format!("{} {payee}", t.name));
    DEFAULT_RULES.iter().any(|(pattern, _, category)| {
        *category == "Gas" && contains_word(&names, &normalize_merchant(pattern))
    })
}

fn normalize(raw: &str, starred_words: bool) -> String {
    static RE: OnceLock<[Regex; 7]> = OnceLock::new();
    let [auth_prefix, card_suffix, processor, star_any, star_ref, possessive, state] = RE.get_or_init(|| {
        [
            Regex::new(r"^(?:PURCHASE|RECURRING PAYMENT|PURCHASE RETURN)(?: AUTHORIZED)? ON \d{1,2}/\d{1,2} ").unwrap(),
            Regex::new(r"(?: [SP]\d{6,})?(?: CARD \d{4})$").unwrap(),
            Regex::new(r"^(?:SQ ?\*|TST ?\*|PAYPAL ?\*|PP ?\*|SP ?\*|DD ?\*|CKE ?\*|POS |DEBIT CARD PURCHASE )").unwrap(),
            Regex::new(r"\*[A-Z0-9]+").unwrap(),
            // A reference such as "*2K4L71234", not a word such as "*EATS".
            Regex::new(r"\*[A-Z0-9]*\d[A-Z0-9]*").unwrap(),
            // "TRADER JOE S" (apostrophe stripped by the bank) → "TRADER JOES".
            Regex::new(r"([A-Z]) S\b").unwrap(),
            Regex::new(r" (?:AL|AK|AZ|AR|CA|CO|CT|DE|DC|FL|GA|HI|ID|IL|IN|IA|KS|KY|LA|ME|MD|MA|MI|MN|MS|MO|MT|NE|NV|NH|NJ|NM|NY|NC|ND|OH|OK|OR|PA|RI|SC|SD|TN|TX|UT|VT|VA|WA|WV|WI|WY)$").unwrap(),
        ]
    });
    let mut s = raw.to_uppercase().replace(['\'', '’'], "");
    s = auth_prefix.replace(&s, "").into_owned();
    s = card_suffix.replace(&s, "").into_owned();
    s = processor.replace(&s, "").into_owned();
    let star = if starred_words { star_ref } else { star_any };
    s = star.replace_all(&s, " ").into_owned();
    // Keep letters, digits, and a few joiners; everything else is a separator.
    s = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "&.+/-".contains(c) {
                c
            } else {
                ' '
            }
        })
        .collect();
    // Drop tokens that are mostly digits (store numbers, reference ids, phone numbers).
    s = s
        .split_whitespace()
        .filter(|tok| !is_reference(tok))
        .collect::<Vec<_>>()
        .join(" ");
    s = possessive.replace_all(&s, "${1}S").into_owned();
    s = state.replace(&s, "").into_owned();
    s.trim_matches(|c: char| c == '-' || c == '.' || c == '/' || c.is_whitespace())
        .to_string()
}

/// True for a token with three or more digits, which `normalize_merchant` drops.
fn is_reference(token: &str) -> bool {
    token.chars().filter(char::is_ascii_digit).count() >= 3
}

/// Uppercased with single spaces, digits and punctuation kept.
fn uppercase_raw(s: &str) -> String {
    s.to_uppercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// True if `needle` appears in `hay` on word boundaries.
pub fn contains_word(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_word = |c: char| c.is_ascii_alphanumeric();
    let mut start = 0;
    while let Some(pos) = hay[start..].find(needle) {
        let i = start + pos;
        let end = i + needle.len();
        let before_ok = hay[..i].chars().next_back().is_none_or(|c| !is_word(c));
        let after_ok = hay[end..].chars().next().is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        start = i + needle.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Name shown in lists: the bank's payee name, else the cleaned description.
pub fn display_name(t: &Txn) -> String {
    if let Some(m) = t.merchant_name.as_deref().filter(|m| !m.trim().is_empty()) {
        return m.to_string();
    }
    let n = normalize_merchant(&t.name);
    if n.is_empty() { t.name.clone() } else { n }
}

/// The pattern a learned rule should use for a transaction: the clean payee
/// merchant name when present, else the normalized description.
pub fn learn_pattern(t: &Txn) -> String {
    let mut pattern = match &t.merchant_name {
        Some(m) if !normalize_merchant(m).is_empty() => normalize_merchant(m),
        _ => normalize_merchant(&t.name),
    };
    // A rule normalizes its pattern again, which can drop another word: "CAFE LA CA" is
    // "CAFE LA", then "CAFE". Shows the text the rule goes by.
    loop {
        let shorter = normalize_merchant(&pattern);
        if shorter.is_empty() || shorter == pattern {
            return pattern;
        }
        pattern = shorter;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sign {
    Any,
    Inflow,
    Outflow,
}

impl Sign {
    fn allows(self, amount: Cents) -> bool {
        match self {
            Sign::Any => true,
            Sign::Inflow => amount > 0,
            Sign::Outflow => amount < 0,
        }
    }
}

struct CompiledRule {
    rule: Rule,
    pattern: String,
    /// `pattern` is matched against the raw description, because normalizing
    /// would drop its numbers or leave nothing.
    raw: bool,
    regex: Option<Regex>,
}

impl CompiledRule {
    fn matches(&self, t: &Txn, merchant: &str, name: &str) -> bool {
        if let Some(acc) = &self.rule.account_id
            && acc != &t.account_id
        {
            return false;
        }
        let abs = t.amount_cents.abs();
        if self.rule.min_cents.is_some_and(|m| abs < m)
            || self.rule.max_cents.is_some_and(|m| abs > m)
        {
            return false;
        }
        let test = |hay: &str| -> bool {
            if hay.is_empty() {
                return false;
            }
            match self.rule.match_type {
                MatchType::Contains => contains_word(hay, &self.pattern),
                MatchType::Exact => hay == self.pattern,
                MatchType::Regex => self.regex.as_ref().is_some_and(|r| r.is_match(hay)),
            }
        };
        if self.raw {
            let name = || test(&uppercase_raw(&t.name));
            let merchant = || {
                t.merchant_name
                    .as_deref()
                    .is_some_and(|m| test(&uppercase_raw(m)))
            };
            return match self.rule.field {
                RuleField::Merchant => merchant(),
                RuleField::Name => name(),
                RuleField::Any => merchant() || name(),
            };
        }
        match self.rule.field {
            RuleField::Merchant => test(merchant),
            RuleField::Name => test(name),
            RuleField::Any => test(merchant) || test(name),
        }
    }
}

pub struct Categorizer {
    rules: Vec<CompiledRule>,
    /// (normalized pattern, sign, category id), trades, then longest pattern first.
    defaults: Vec<(String, Sign, i64)>,
    transfers: Option<i64>,
}

impl Categorizer {
    pub fn load(conn: &Connection) -> Result<Self> {
        let by_name: HashMap<String, i64> = db::categories(conn)?
            .into_iter()
            .map(|c| (c.name, c.id))
            .collect();
        let rules = db::rules(conn)?
            .into_iter()
            .map(|rule| {
                let regex = (rule.match_type == MatchType::Regex)
                    .then(|| Regex::new(&format!("(?i){}", rule.pattern)).ok())
                    .flatten();
                let mut pattern = normalize_merchant(&rule.pattern);
                let raw = rule.match_type != MatchType::Regex
                    && (pattern.is_empty() || rule.pattern.split_whitespace().any(is_reference));
                if raw {
                    pattern = uppercase_raw(&rule.pattern);
                }
                CompiledRule {
                    rule,
                    pattern,
                    raw,
                    regex,
                }
            })
            .collect();
        let mut defaults: Vec<(String, Sign, i64)> = DEFAULT_RULES
            .iter()
            .filter_map(|(pat, sign, cat)| {
                by_name
                    .get(*cat)
                    .map(|id| (normalize_merchant(pat), *sign, *id))
            })
            .collect();
        defaults.sort_by_key(|(p, _, _)| {
            (
                !defaults::TRADES.contains(&p.as_str()),
                std::cmp::Reverse(p.len()),
            )
        });
        Ok(Self {
            rules,
            defaults,
            transfers: by_name.get("Transfers").copied(),
        })
    }

    /// Category for a transaction, ignoring any existing user choice.
    pub fn categorize(&self, t: &Txn) -> (Option<i64>, CategorySource) {
        let merchant = t
            .merchant_name
            .as_deref()
            .map_or_default(normalize_merchant);
        let name = normalize_merchant(&t.name);
        if let Some(r) = self.rules.iter().find(|r| r.matches(t, &merchant, &name)) {
            return (Some(r.rule.category_id), CategorySource::Rule);
        }
        if t.is_transfer && self.transfers.is_some() {
            return (self.transfers, CategorySource::Default);
        }
        let starred = normalize_with_starred_words(&t.name);
        for (pat, sign, cat) in &self.defaults {
            if sign.allows(t.amount_cents)
                && (contains_word(&merchant, pat)
                    || contains_word(&name, pat)
                    || contains_word(&starred, pat))
            {
                return (Some(*cat), CategorySource::Default);
            }
        }
        (None, CategorySource::None)
    }
}

/// Adds a "description contains `pattern`" rule and re-applies all rules.
/// Returns how many transactions changed.
pub fn add_contains_rule(conn: &Connection, pattern: &str, category_id: i64) -> Result<usize> {
    db::add_rule(
        conn,
        &Rule {
            id: 0,
            field: RuleField::Any,
            match_type: MatchType::Contains,
            pattern: pattern.to_string(),
            account_id: None,
            min_cents: None,
            max_cents: None,
            category_id,
            priority: 0,
        },
    )?;
    apply_all(conn)
}

/// Re-categorizes every transaction the user has not categorized by hand.
/// Returns how many changed.
pub fn apply_all(conn: &Connection) -> Result<usize> {
    apply_to(conn, |_| true)
}

/// `apply_all` for the transactions `pick` is true for. Cleaning names takes most of the
/// time, so a few are much faster than all.
pub fn apply_to(conn: &Connection, pick: impl Fn(&Txn) -> bool) -> Result<usize> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let cat = Categorizer::load(&tx)?;
    let mut changed = 0;
    for t in db::all_txns(&tx)? {
        if t.category_source == CategorySource::User || !pick(&t) {
            continue;
        }
        let (id, source) = cat.categorize(&t);
        if id != t.category_id || source != t.category_source {
            db::set_txn_category(&tx, &t.id, id, source)?;
            changed += 1;
        }
    }
    tx.commit()?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{sample_account, sample_txn};

    #[test]
    fn normalizes_descriptions() {
        assert_eq!(
            normalize_merchant("TRADER JOE'S #552 NEW YORK NY"),
            "TRADER JOES NEW YORK"
        );
        assert_eq!(
            normalize_merchant(
                "PURCHASE AUTHORIZED ON 11/15 TRADER JOE S #552 NEW YORK NY S586319839812345 CARD 1234"
            ),
            "TRADER JOES NEW YORK"
        );
        assert_eq!(
            normalize_merchant("SQ *BLUE BOTTLE COFFEE"),
            "BLUE BOTTLE COFFEE"
        );
        assert_eq!(normalize_merchant("TST* JOES PIZZA 0042"), "JOES PIZZA");
        assert_eq!(normalize_merchant("AMZN Mktp US*2K4L71234"), "AMZN MKTP US");
        assert_eq!(normalize_merchant("Netflix.com"), "NETFLIX.COM");
        assert_eq!(normalize_merchant("AT&T *PAYMENT 800-331-0500 TX"), "AT&T");
        // Saved rules were made from this form, so it must not change.
        assert_eq!(
            normalize_merchant("UBER *TRIP HELP.UBER.COM CA"),
            "UBER HELP.UBER.COM"
        );
        assert_eq!(normalize_with_starred_words("UBER *EATS"), "UBER EATS");
        assert_eq!(
            normalize_with_starred_words("GOOGLE *YOUTUBEPREMIUM"),
            "GOOGLE YOUTUBEPREMIUM"
        );
        assert_eq!(
            normalize_with_starred_words("AMZN Mktp US*2K4L71234"),
            "AMZN MKTP US"
        );
    }

    #[test]
    fn word_boundaries() {
        assert!(contains_word("SHELL OIL 123", "SHELL"));
        assert!(!contains_word("SHELLFISH SHACK", "SHELL"));
        assert!(contains_word("UBER EATS", "UBER EATS"));
        assert!(!contains_word("", "X"));
    }

    fn setup() -> Connection {
        let conn = db::open_in_memory().unwrap();
        db::upsert_account(&conn, &sample_account("a1", "credit", -1000)).unwrap();
        conn
    }

    #[test]
    fn precedence_rule_then_transfer_then_default() {
        let conn = setup();
        let id = |n: &str| db::category_id(&conn, n).unwrap().unwrap();

        let t = sample_txn("t1", "a1", "2026-11-01", "UBER   EATS 8005928996", -2500);
        let c = Categorizer::load(&conn).unwrap();
        // Longest default pattern wins over "UBER".
        assert_eq!(
            c.categorize(&t),
            (Some(id("Dining")), CategorySource::Default)
        );

        let mut tr = sample_txn("t3", "a1", "2026-11-01", "TRADER JOE S", -2500);
        tr.is_transfer = true;
        assert_eq!(
            c.categorize(&tr),
            (Some(id("Transfers")), CategorySource::Default)
        );

        db::add_rule(
            &conn,
            &Rule {
                id: 0,
                field: RuleField::Any,
                match_type: MatchType::Contains,
                pattern: "Uber Eats".into(),
                account_id: None,
                min_cents: None,
                max_cents: None,
                category_id: id("Travel"),
                priority: 0,
            },
        )
        .unwrap();
        let c = Categorizer::load(&conn).unwrap();
        assert_eq!(c.categorize(&t), (Some(id("Travel")), CategorySource::Rule));

        let none = sample_txn("t4", "a1", "2026-11-01", "QWERTY", -100);
        assert_eq!(c.categorize(&none), (None, CategorySource::None));
    }

    /// Name of the category a description gets, "" when none.
    fn category_of(conn: &Connection, name: &str, amount: Cents) -> String {
        let t = sample_txn("t", "a1", "2026-11-01", name, amount);
        let (id, _) = Categorizer::load(conn).unwrap().categorize(&t);
        db::categories(conn)
            .unwrap()
            .into_iter()
            .find(|c| Some(c.id) == id)
            .map_or_default(|c| c.name)
    }

    #[test]
    fn starred_words_reach_default_rules() {
        let conn = setup();
        for (name, category) in [
            ("UBER *EATS HELP.UBER.COM CA", "Dining"),
            ("UBER *TRIP HELP.UBER.COM CA", "Auto & Transport"),
            ("GOOGLE *YOUTUBEPREMIUM", "Subscriptions"),
            ("AT&T *PAYMENT 800-331-0500 TX", "Utilities"),
            ("AMZN Mktp US*2K4L71234", "Shopping"),
        ] {
            assert_eq!(category_of(&conn, name, -1000), category, "{name}");
        }
    }

    #[test]
    fn car_rental_is_travel() {
        let conn = setup();
        for name in ["AVIS RENT A CAR", "BUDGET RENT A CAR", "BUDGET RENT-A-CAR"] {
            assert_eq!(category_of(&conn, name, -10000), "Travel", "{name}");
        }
    }

    #[test]
    fn brokerage_trades_are_transfers() {
        let conn = setup();
        for (name, amount) in [
            ("YOU BOUGHT FIDELITY 500 INDEX FUND (FXAIX) (Cash)", -100000),
            ("YOU BOUGHT DUKE ENERGY CORP (DUK) (Cash)", -100000),
            ("YOU SOLD STARBUCKS CORP (SBUX) (Cash)", 100000),
            ("REINVESTMENT FIDELITY GOVERNMENT MONEY MARKET", -1234),
        ] {
            assert_eq!(category_of(&conn, name, amount), "Transfers", "{name}");
        }
    }

    #[test]
    fn rule_with_number_matches_only_that_number() {
        let conn = setup();
        let travel = db::category_id(&conn, "Travel").unwrap().unwrap();
        for pattern in ["Check 101", "1800flowers", "***"] {
            add_contains_rule(&conn, pattern, travel).unwrap();
        }
        for name in ["CHECK  101", "1800FLOWERS.COM", "FEE *** X"] {
            assert_eq!(category_of(&conn, name, -100), "Travel", "{name}");
        }
        for name in ["CHECK 102", "CHECK 1012", "CHECK", "FLOWERS"] {
            assert_eq!(category_of(&conn, name, -100), "", "{name}");
        }
    }

    #[test]
    fn income_defaults_need_inflow() {
        let conn = setup();
        let c = Categorizer::load(&conn).unwrap();
        let income = db::category_id(&conn, "Income").unwrap();
        let pay = sample_txn("p", "a1", "2026-11-01", "ACME CORP PAYROLL", 250000);
        assert_eq!(c.categorize(&pay).0, income);
        let odd = sample_txn("q", "a1", "2026-11-01", "ACME CORP PAYROLL", -250000);
        assert_ne!(c.categorize(&odd).0, income);
    }

    #[test]
    fn apply_all_skips_user_choices() {
        let conn = setup();
        let mut t = sample_txn("t1", "a1", "2026-11-01", "NETFLIX.COM", -1599);
        db::upsert_txn(&conn, &t).unwrap();
        t.id = "t2".into();
        db::upsert_txn(&conn, &t).unwrap();
        let travel = db::category_id(&conn, "Travel").unwrap();
        db::set_txn_category(&conn, "t2", travel, CategorySource::User).unwrap();
        assert_eq!(apply_all(&conn).unwrap(), 1);
        let subs = db::category_id(&conn, "Subscriptions").unwrap();
        assert_eq!(db::txn(&conn, "t1").unwrap().unwrap().category_id, subs);
        assert_eq!(db::txn(&conn, "t2").unwrap().unwrap().category_id, travel);
        assert_eq!(apply_all(&conn).unwrap(), 0);
    }

    #[test]
    fn learn_pattern_prefers_merchant_name() {
        let mut t = sample_txn("t", "a", "2026-11-01", "TRADER JOE S #552 NEW YORK NY", -1);
        assert_eq!(learn_pattern(&t), "TRADER JOES NEW YORK");
        t.merchant_name = Some("Trader Joe's".into());
        assert_eq!(learn_pattern(&t), "TRADER JOES");
    }
}
