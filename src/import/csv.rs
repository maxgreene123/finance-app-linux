//! Bank CSV exports. Detects the layouts of Wells Fargo (no header), Amex,
//! Capital One, Discover, and Fidelity, and falls back to a generic mapper
//! (any date / description / amount or debit+credit columns).

use std::cmp::Reverse;

use anyhow::{Result, bail};
use chrono::{Datelike, Local, NaiveDate};

use super::parse_amount;
use crate::model::{Cents, parse_money};

#[derive(Debug, Clone, PartialEq)]
pub struct CsvTxn {
    /// Place among the lines of the file.
    pub row: usize,
    pub date: NaiveDate,
    pub amount_cents: Cents,
    pub name: String,
}

type ReadDate = fn(&str) -> Option<NaiveDate>;

// `%Y` reads "11/15/26" as the year 26, so it goes after `%y`, which takes only
// two digits.
const MONTH_FIRST: [&str; 5] = ["%m/%d/%y", "%m/%d/%Y", "%m-%d-%y", "%m-%d-%Y", "%Y-%m-%d"];

fn parse_as(s: &str, formats: &[&str]) -> Option<NaiveDate> {
    formats
        .iter()
        .filter_map(|f| NaiveDate::parse_from_str(s.trim(), f).ok())
        // `%Y` takes any number of digits: "15-11-26" is not a day in the year 15.
        .find(|d| d.year() >= 1000)
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    parse_as(s, &MONTH_FIRST)
}

/// The day first, as in "15/11/2026".
fn parse_day_first(s: &str) -> Option<NaiveDate> {
    let formats = ["%d/%m/%y", "%d/%m/%Y", "%d-%m-%y", "%d-%m-%Y", "%Y-%m-%d"];
    parse_as(s, &formats)
}

/// The year first with two digits, as in "26-11-15".
fn parse_year_first(s: &str) -> Option<NaiveDate> {
    parse_as(s, &["%y-%m-%d", "%y/%m/%d"])
}

/// Month first, unless the file has a date that can only be day first and none
/// that can only be month first.
fn date_order(dates: &[&str]) -> ReadDate {
    let only = |a: ReadDate, b: ReadDate| dates.iter().any(|s| a(s).is_some() && b(s).is_none());
    if !only(parse_day_first, parse_date) || only(parse_date, parse_day_first) {
        return parse_date;
    }
    // "26-11-15" is a day in 2015 or in 2026. A file has days close together, and
    // more likely recent ones.
    let today = Local::now().date_naive();
    let fit = |read: &ReadDate| {
        let days: Vec<NaiveDate> = dates.iter().filter_map(|s| read(s)).collect();
        let (first, last) = (days.iter().min(), days.iter().max());
        let span = last.zip(first).map(|(l, f)| *l - *f);
        (Reverse(days.len()), span, last.map(|l| (today - *l).abs()))
    };
    let orders: [ReadDate; 2] = [parse_day_first, parse_year_first];
    orders.into_iter().min_by_key(fit).unwrap()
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
    /// Says "debit" or "credit", which gives the sign when the amount has none.
    kind: Option<usize>,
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
        let kind = find(&h, &["transaction type", "type", "details"]);
        if let (Some(date), Some(desc), Some(amount)) = (date, desc, amount) {
            return Ok(Layout {
                header_row: Some(i),
                date,
                desc,
                amount,
                kind,
            });
        }
    }
    // Wells Fargo: "date","amount","*","","description" with no header row.
    if let Some(first) = rows.first()
        && first.len() >= 5
        && parse_date(&first[0]).is_some()
        && parse_amount(&first[1]).is_some()
    {
        return Ok(Layout {
            header_row: None,
            date: 0,
            desc: 4,
            amount: Amount::Single {
                col: 1,
                flip: false,
            },
            kind: None,
        });
    }
    bail!("could not find date, description, and amount columns in this CSV")
}

pub fn parse(text: &str) -> Result<Vec<CsvTxn>> {
    read(text, false)
}

/// The rows as Finance 0.3.1 read them. The ids of stored rows go by that.
pub fn parse_as_0_3_1(text: &str) -> Result<Vec<CsvTxn>> {
    read(text, true)
}

fn read(text: &str, as_0_3_1: bool) -> Result<Vec<CsvTxn>> {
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
    let column = |i: usize| rows[start..].iter().filter_map(move |r| r.get(i));
    let (parse_date, parse_amount, kind): (ReadDate, fn(&str) -> Option<Cents>, _) = if as_0_3_1 {
        // It took "15-11-26" for a day in the year 15.
        let parse_date: ReadDate = |s| {
            let read = |f: &&str| NaiveDate::parse_from_str(s, f).ok();
            MONTH_FIRST.iter().find_map(read)
        };
        (parse_date, parse_money, None)
    } else {
        let dates: Vec<&str> = column(layout.date).map(String::as_str).collect();
        // In a file with signs a returned payment is a positive "debit". But if every debit
        // is positive, a minus belongs to a payment of a card, a "credit".
        let signed = matches!(layout.amount, Amount::Single { col, .. } if {
            let amounts = |debits_only: bool| {
                rows[start..]
                    .iter()
                    .filter(move |r| {
                        let kind = layout.kind.and_then(|i| r.get(i));
                        !debits_only || kind.is_some_and(|k| k.trim().eq_ignore_ascii_case("debit"))
                    })
                    .filter_map(move |r| parse_amount(r.get(col)?))
            };
            let all_positive = amounts(true).next().is_some() && amounts(true).all(|a| a >= 0);
            !all_positive && amounts(false).any(|a| a < 0)
        });
        let kind = layout.kind.filter(|_| !signed);
        (date_order(&dates), parse_amount, kind)
    };
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate().skip(start) {
        let get = |i: usize| row.get(i).map_or("", |s| s.trim());
        let Some(date) = parse_date(get(layout.date)) else {
            continue;
        };
        let amount = match layout.amount {
            Amount::Single { col, flip } => parse_amount(get(col)).map(|a| {
                let kind = kind.map_or("", get);
                if kind.eq_ignore_ascii_case("debit") {
                    -a.abs()
                } else if kind.eq_ignore_ascii_case("credit") {
                    a.abs()
                } else if flip {
                    -a
                } else {
                    a
                }
            }),
            Amount::DebitCredit { debit, credit } => {
                let d = parse_amount(get(debit)).unwrap_or(0).abs();
                let c = parse_amount(get(credit)).unwrap_or(0).abs();
                (d != 0 || c != 0).then_some(c - d)
            }
        };
        let Some(amount_cents) = amount else { continue };
        out.push(CsvTxn {
            row: i,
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
                row: 1,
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

    #[test]
    fn day_first_dates_are_read_day_first() {
        let file = |dates: [&str; 2]| {
            let [a, b] = dates;
            parse(&format!(
                "Date,Description,Amount\n{a},SHOP,-1.00\n{b},SHOP,-2.00\n"
            ))
            .unwrap()
        };
        let dates = |t: Vec<CsvTxn>| t.iter().map(|t| t.date).collect::<Vec<_>>();
        // "15/11" can only be day first, so "05/11" is too.
        for rows in [["05/11/2026", "15/11/2026"], ["05-11-26", "15-11-26"]] {
            assert_eq!(dates(file(rows)), [d(2026, 11, 5), d(2026, 11, 15)]);
        }
        assert_eq!(
            dates(file(["11/05/2026", "11/06/2026"])),
            [d(2026, 11, 5), d(2026, 11, 6)]
        );
        // A row that fits neither way is left out, as before.
        assert_eq!(dates(file(["11/15/2026", "15/11/2026"])), [d(2026, 11, 15)]);
    }

    #[test]
    fn debit_or_credit_type_column_gives_the_sign() {
        // Mint: every amount is positive.
        let t = parse(
            "\"Date\",\"Description\",\"Original Description\",\"Amount\",\"Transaction Type\",\"Category\"\n\
             \"11/15/2026\",\"Kroger\",\"KROGER 123\",\"54.21\",\"debit\",\"Groceries\"\n\
             \"11/14/2026\",\"Acme\",\"ACME PAYROLL\",\"2500.00\",\"credit\",\"Paycheck\"\n",
        )
        .unwrap();
        assert_eq!((t[0].amount_cents, t[1].amount_cents), (-5421, 250000));
        // Chase: already signed.
        let t = parse(
            "Details,Posting Date,Description,Amount,Type,Balance,Check or Slip #\n\
             DEBIT,11/15/2026,KROGER,-54.21,DEBIT_CARD,100.00,,\n\
             CREDIT,11/14/2026,ACME PAYROLL,2500.00,ACH_CREDIT,154.21,,\n",
        )
        .unwrap();
        assert_eq!((t[0].amount_cents, t[1].amount_cents), (-5421, 250000));
    }

    #[test]
    fn signed_amounts_keep_their_sign() {
        let t = parse(
            "Date,Description,Amount,Transaction Type\n\
             11/14/2026,ACH ELECTRIC CO,-120.00,Debit\n\
             11/16/2026,ACH ELECTRIC CO RETURNED,120.00,Debit\n\
             11/17/2026,MOBILE DEPOSIT,500.00,Credit\n\
             11/19/2026,MOBILE DEPOSIT REVERSED,-500.00,Credit\n",
        )
        .unwrap();
        let cents: Vec<_> = t.iter().map(|t| t.amount_cents).collect();
        assert_eq!(cents, [-12000, 12000, 50000, -50000]);
    }

    #[test]
    fn payment_with_a_minus_does_not_turn_purchases_into_income() {
        let head = "Date,Description,Amount,Transaction Type\n";
        let buy = "11/15/2026,KROGER,30.00,Debit\n";
        let pay = "11/16/2026,PAYMENT THANK YOU,-200.00,Credit\n";
        let cents = |rows: &str| -> Vec<Cents> {
            let t = parse(&format!("{head}{rows}")).unwrap();
            t.iter().map(|t| t.amount_cents).collect()
        };
        assert_eq!(cents(buy), [-3000]);
        assert_eq!(cents(&format!("{buy}{pay}")), [-3000, 20000]);
        // Without a debit to tell, the minus counts.
        let back = "11/16/2026,DEPOSIT REVERSED,-500.00,Credit\n";
        assert_eq!(cents(back), [-50000]);
    }

    #[test]
    fn two_digit_year_can_come_first() {
        let dates = |days: &[&str]| -> Vec<NaiveDate> {
            let rows: String = days.iter().map(|d| format!("{d},SHOP,-1.00\n")).collect();
            let t = parse(&format!("Date,Description,Amount\n{rows}")).unwrap();
            t.iter().map(|t| t.date).collect()
        };
        assert_eq!(dates(&["26-11-15"]), [d(2026, 11, 15)]);
        assert_eq!(dates(&["15-11-26"]), [d(2026, 11, 15)]);
        // The days are closer together, though further back.
        assert_eq!(
            dates(&["26-11-15", "03-12-15"]),
            [d(2015, 11, 26), d(2015, 12, 3)]
        );
        assert_eq!(
            dates(&["26/11/28", "26/11/03"]),
            [d(2026, 11, 28), d(2026, 11, 3)]
        );
    }
}
