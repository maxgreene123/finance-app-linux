//! Core types. Money is signed integer cents: negative out, positive in.

use chrono::NaiveDate;

pub type Cents = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategorySource {
    User,
    Rule,
    Default,
    None,
}

impl CategorySource {
    pub fn as_str(self) -> &'static str {
        match self {
            CategorySource::User => "user",
            CategorySource::Rule => "rule",
            CategorySource::Default => "default",
            CategorySource::None => "none",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "user" => CategorySource::User,
            "rule" => CategorySource::Rule,
            "default" => CategorySource::Default,
            _ => CategorySource::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CategoryKind {
    Expense,
    Income,
    Transfer,
}

impl CategoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CategoryKind::Expense => "expense",
            CategoryKind::Income => "income",
            CategoryKind::Transfer => "transfer",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "income" => CategoryKind::Income,
            "transfer" => CategoryKind::Transfer,
            _ => CategoryKind::Expense,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Category {
    pub id: i64,
    pub name: String,
    pub kind: CategoryKind,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub item_id: String,
    pub institution_name: String,
    pub last_sync: Option<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Account {
    pub id: String,
    pub item_id: Option<String>,
    pub institution: String,
    pub name: String,
    pub mask: Option<String>,
    pub kind: String,
    /// Signed: assets positive, liabilities (credit, loan) negative.
    pub balance_cents: Cents,
    pub available_cents: Option<Cents>,
    pub currency: String,
    pub hidden: bool,
    pub updated_at: Option<String>,
}

/// Dashboard account groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccountGroup {
    Checking,
    CreditCards,
    Investing,
    Loans,
}

impl AccountGroup {
    pub const ALL: [AccountGroup; 4] = [
        AccountGroup::Checking,
        AccountGroup::CreditCards,
        AccountGroup::Investing,
        AccountGroup::Loans,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AccountGroup::Checking => "Checking",
            AccountGroup::CreditCards => "Credit cards",
            AccountGroup::Investing => "Investing",
            AccountGroup::Loans => "Loans",
        }
    }

    /// Savings counts as investing. SimpleFIN calls checking and savings both
    /// "depository", so savings is told apart by name.
    pub fn of(a: &Account) -> Self {
        match a.kind.as_str() {
            "credit" => AccountGroup::CreditCards,
            "loan" => AccountGroup::Loans,
            "investment" | "brokerage" => AccountGroup::Investing,
            _ => {
                let text = a.name.to_lowercase();
                let saving = [
                    "saving",
                    "money market",
                    "high yield",
                    "certificate",
                    " cd",
                    "hsa",
                ]
                .iter()
                .any(|w| text.contains(w));
                if saving {
                    AccountGroup::Investing
                } else {
                    AccountGroup::Checking
                }
            }
        }
    }
}

/// Shorter bank names for tight columns.
pub fn short_institution(name: &str) -> &str {
    match name {
        "American Express" => "Amex",
        n => n,
    }
}

pub fn is_liability_type(kind: &str) -> bool {
    matches!(kind, "credit" | "loan")
}

#[derive(Debug, Clone)]
pub struct Txn {
    pub id: String,
    pub account_id: String,
    pub date: NaiveDate,
    pub name: String,
    pub merchant_name: Option<String>,
    pub amount_cents: Cents,
    pub pending: bool,
    pub category_id: Option<i64>,
    pub category_source: CategorySource,
    pub is_transfer: bool,
    pub notes: Option<String>,
    pub source: String,
}

impl Txn {
    /// A transfer left out of spending and income. One put in a category by hand or by
    /// rule counts like any other transaction.
    pub fn is_uncounted_transfer(&self) -> bool {
        self.is_transfer
            && !(self.category_id.is_some()
                && matches!(
                    self.category_source,
                    CategorySource::User | CategorySource::Rule
                ))
    }
}

/// An account's balance at the end of a day it was synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalancePoint {
    pub account_id: String,
    pub date: NaiveDate,
    pub cents: Cents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleField {
    Any,
    Merchant,
    Name,
}

impl RuleField {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleField::Any => "any",
            RuleField::Merchant => "merchant",
            RuleField::Name => "name",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "merchant" => RuleField::Merchant,
            "name" => RuleField::Name,
            _ => RuleField::Any,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchType {
    Contains,
    Exact,
    Regex,
}

impl MatchType {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchType::Contains => "contains",
            MatchType::Exact => "exact",
            MatchType::Regex => "regex",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "exact" => MatchType::Exact,
            "regex" => MatchType::Regex,
            _ => MatchType::Contains,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: i64,
    pub field: RuleField,
    pub match_type: MatchType,
    pub pattern: String,
    pub account_id: Option<String>,
    pub min_cents: Option<Cents>,
    pub max_cents: Option<Cents>,
    pub category_id: i64,
    pub priority: i64,
}

/// "1 transaction", "2 transactions".
pub fn count(n: impl TryInto<i64>, noun: &str) -> String {
    let n = n.try_into().unwrap_or(i64::MAX);
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// "$1,234.56" or "-$842.10".
pub fn format_money(c: Cents) -> String {
    let sign = if c < 0 { "-" } else { "" };
    let abs = c.unsigned_abs();
    format!("{sign}${}.{:02}", group_thousands(abs / 100), abs % 100)
}

/// Whole dollars, rounded: "$48,210".
pub fn format_money_short(c: Cents) -> String {
    let dollars = (c.unsigned_abs() + 50) / 100;
    let sign = if c < 0 && dollars > 0 { "-" } else { "" };
    format!("{sign}${}", group_thousands(dollars))
}

fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Parses "-12.34", "1,234.5", "$12", "(12.34)" (negative), "12.34-" (negative).
pub fn parse_money(s: &str) -> Option<Cents> {
    let mut t = s.trim().replace([',', '$', ' '], "");
    if t.is_empty() {
        return None;
    }
    let mut negative = false;
    if t.starts_with('(') && t.ends_with(')') {
        negative = true;
        t = t[1..t.len() - 1].to_string();
    }
    if let Some(rest) = t.strip_suffix('-') {
        negative = !negative;
        t = rest.to_string();
    }
    if let Some(rest) = t.strip_prefix('-') {
        negative = !negative;
        t = rest.to_string();
    } else if let Some(rest) = t.strip_prefix('+') {
        t = rest.to_string();
    }
    let (whole, frac) = match t.split_once('.') {
        Some((w, f)) => (w, f),
        None => (t.as_str(), ""),
    };
    if whole.is_empty() && frac.is_empty() {
        return None;
    }
    if !whole.chars().all(|c| c.is_ascii_digit()) || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let mut frac_digits: Vec<u32> = frac.chars().filter_map(|c| c.to_digit(10)).collect();
    // Round half away from zero on the third decimal.
    let round_up = frac_digits.get(2).is_some_and(|d| *d >= 5);
    frac_digits.resize(2, 0);
    let cents = whole
        .checked_mul(100)?
        .checked_add((frac_digits[0] * 10 + frac_digits[1]) as i64 + i64::from(round_up))?;
    Some(if negative { -cents } else { cents })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_accounts() {
        let acct = |name: &str, kind: &str| Account {
            id: String::new(),
            item_id: None,
            institution: String::new(),
            name: name.into(),
            mask: None,
            kind: kind.into(),
            balance_cents: 0,
            available_cents: None,
            currency: "USD".into(),
            hidden: false,
            updated_at: None,
        };
        assert_eq!(
            AccountGroup::of(&acct("Clear Access Banking", "depository")),
            AccountGroup::Checking
        );
        assert_eq!(
            AccountGroup::of(&acct("360 Performance Savings", "depository")),
            AccountGroup::Investing
        );
        assert_eq!(
            AccountGroup::of(&acct("ROTH IRA", "investment")),
            AccountGroup::Investing
        );
        assert_eq!(
            AccountGroup::of(&acct("Discover it Card", "credit")),
            AccountGroup::CreditCards
        );
        assert_eq!(
            AccountGroup::of(&acct("Auto Loan", "loan")),
            AccountGroup::Loans
        );
    }

    #[test]
    fn formats_money() {
        assert_eq!(format_money(0), "$0.00");
        assert_eq!(format_money(5), "$0.05");
        assert_eq!(format_money(421033), "$4,210.33");
        assert_eq!(format_money(-84210), "-$842.10");
        assert_eq!(format_money(123456789), "$1,234,567.89");
        assert_eq!(format_money_short(4821049), "$48,210");
        assert_eq!(format_money_short(-4821050), "-$48,211");
        assert_eq!(format_money_short(99), "$1");
        assert_eq!(format_money_short(-49), "$0");
    }

    #[test]
    fn parses_money() {
        assert_eq!(parse_money("-12.34"), Some(-1234));
        assert_eq!(parse_money("1,234.5"), Some(123450));
        assert_eq!(parse_money("$12"), Some(1200));
        assert_eq!(parse_money("(12.34)"), Some(-1234));
        assert_eq!(parse_money("12.34-"), Some(-1234));
        assert_eq!(parse_money("+0.995"), Some(100));
        assert_eq!(parse_money(".5"), Some(50));
        assert_eq!(parse_money(""), None);
        assert_eq!(parse_money("abc"), None);
        assert_eq!(parse_money("999999999999999999"), None);
    }
}
