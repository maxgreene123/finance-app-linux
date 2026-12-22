//! Bank CSV exports. Detects the layouts of Wells Fargo (no header), Amex,
//! Capital One, Discover, and Fidelity, and falls back to a generic mapper
//! (any date / description / amount or debit+credit columns).

use anyhow::{Result, bail};
use chrono::NaiveDate;

use crate::model::{Cents, parse_money};

#[derive(Debug, Clone, PartialEq)]
pub struct CsvTxn {
    pub date: NaiveDate,
    pub amount_cents: Cents,
    pub name: String,
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    let s = s.trim();
    // `%Y` takes any number of digits: it reads "11/15/26" as the year 26 and
    // "11-05-26" as the year 11, so it goes after `%y`, which takes only two.
    ["%m/%d/%y", "%m/%d/%Y", "%m-%d-%y", "%m-%d-%Y", "%Y-%m-%d"]
        .iter()
        .find_map(|f| NaiveDate::parse_from_str(s, f).ok())
}

enum Amount {
    Single { col: usize, flip: bool },
    DebitCredit { debit: usize, credit: usize },
}

struct Layout {
    header_row: Option<usize>,
    date: usize,
    desc: usize,
    amount: Amount,
}

fn find(headers: &[String], names: &[&str]) -> Option<usize> {
    names
        .iter()
        .find_map(|n| headers.iter().position(|h| h == n))
}

fn detect(rows: &[Vec<String>]) -> Result<Layout> {
    for (i, row) in rows.iter().enumerate().take(30) {
        let h: Vec<String> = row.iter().map(|c| c.trim().to_lowercase()).collect();
        if !h.iter().any(|c| c.contains("date")) {
            continue;
        }
        let date = find(
            &h,
            &[
                "transaction date",
                "trans. date",
                "date",
                "run date",
                "posting date",
                "posted date",
                "post date",
            ],
        );
        let fidelity = h.iter().any(|c| c == "run date");
        let desc = if fidelity {
            find(&h, &["action", "description"])
        } else {
            find(
                &h,
                &[
                    "description",
                    "payee",
                    "name",
                    "merchant",
                    "transaction description",
                    "memo",
                ],
            )
        };
        let charges_positive = h.iter().any(|c| {
            c == "card member" || c == "extended details" || c == "appears on your statement as"
        }) || (h.iter().any(|c| c == "trans. date")
            && h.iter().any(|c| c == "post date"));
        let amount = match find(&h, &["amount", "amount ($)", "transaction amount"]) {
            Some(col) => Some(Amount::Single {
                col,
                flip: charges_positive,
            }),
            None => match (
                find(&h, &["debit", "withdrawal", "withdrawals"]),
                find(&h, &["credit", "deposit", "deposits"]),
            ) {
                (Some(debit), Some(credit)) => Some(Amount::DebitCredit { debit, credit }),
                _ => None,
            },
        };
        if let (Some(date), Some(desc), Some(amount)) = (date, desc, amount) {
            return Ok(Layout {
                header_row: Some(i),
                date,
                desc,
                amount,
            });
        }
    }
    // Wells Fargo: "date","amount","*","","description" with no header row.
    if let Some(first) = rows.first()
        && first.len() >= 5
        && parse_date(&first[0]).is_some()
        && parse_money(&first[1]).is_some()
    {
        return Ok(Layout {
            header_row: None,
            date: 0,
            desc: 4,
            amount: Amount::Single {
                col: 1,
                flip: false,
            },
        });
    }
    bail!("could not find date, description, and amount columns in this CSV")
}

pub fn parse(text: &str) -> Result<Vec<CsvTxn>> {
    let mut reader = ::csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());
    let rows: Vec<Vec<String>> = reader
        .records()
        .filter_map(std::result::Result::ok)
        .map(|r| r.iter().map(str::to_string).collect())
        .collect();
    let layout = detect(&rows)?;
    let start = layout.header_row.map_or(0, |i| i + 1);
    let mut out = Vec::new();
    for row in &rows[start..] {
        let get = |i: usize| row.get(i).map_or("", |s| s.trim());
        let Some(date) = parse_date(get(layout.date)) else {
            continue;
        };
        let amount = match layout.amount {
            Amount::Single { col, flip } => {
                parse_money(get(col)).map(|a| if flip { -a } else { a })
            }
            Amount::DebitCredit { debit, credit } => {
                let d = parse_money(get(debit)).unwrap_or(0).abs();
                let c = parse_money(get(credit)).unwrap_or(0).abs();
                (d != 0 || c != 0).then_some(c - d)
            }
        };
        let Some(amount_cents) = amount else { continue };
        out.push(CsvTxn {
            date,
            amount_cents,
            name: get(layout.desc).to_string(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn two_digit_year() {
        for s in [
            "11/15/26",
            "11-15-26",
            "11/15/2026",
            "11-15-2026",
            "2026-11-15",
        ] {
            assert_eq!(parse_date(s), Some(d(2026, 11, 15)), "{s}");
        }
        assert_eq!(parse_date("11-05-26"), Some(d(2026, 11, 5)));
        assert_eq!(parse_date("2026-02-03"), Some(d(2026, 2, 3)));
    }

    #[test]
    fn wells_fargo_headerless() {
        let t = parse(include_str!("../../tests/fixtures/wellsfargo.csv")).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].date, d(2026, 11, 15));
        assert_eq!(t[0].amount_cents, -5421);
        assert!(t[0].name.starts_with("PURCHASE AUTHORIZED"));
        assert_eq!(t[1].amount_cents, 250000);
    }

    #[test]
    fn amex_flips_sign() {
        let t = parse(include_str!("../../tests/fixtures/amex.csv")).unwrap();
        assert_eq!(t[0].amount_cents, -5421);
        assert_eq!(t[1].amount_cents, 50000);
    }

    #[test]
    fn capital_one_debit_credit() {
        let t = parse(include_str!("../../tests/fixtures/capitalone.csv")).unwrap();
        assert_eq!(
            t[0],
            CsvTxn {
                date: d(2026, 11, 15),
                amount_cents: -4012,
                name: "SHELL OIL 57444".into()
            }
        );
        assert_eq!(t[1].amount_cents, 20000);
    }

    #[test]
    fn discover_flips_sign() {
        let t = parse(include_str!("../../tests/fixtures/discover.csv")).unwrap();
        assert_eq!(t[0].amount_cents, -1599);
        assert_eq!(t[1].amount_cents, 30000);
    }

    #[test]
    fn fidelity_skips_preamble_and_footer() {
        let t = parse(include_str!("../../tests/fixtures/fidelity.csv")).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].amount_cents, 1234);
        assert!(t[0].name.starts_with("DIVIDEND RECEIVED"));
    }
}
