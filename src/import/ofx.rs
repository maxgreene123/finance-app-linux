//! Tolerant OFX/QFX parser. Handles both SGML (OFX 1.x, unclosed tags) and
//! XML (OFX 2.x). Only statement transactions and the ledger balance are read.

use std::collections::HashMap;
use std::sync::OnceLock;

use chrono::NaiveDate;
use regex::{Captures, Regex};

use super::parse_amount;
use crate::model::{Cents, parse_money};

#[derive(Debug, Clone, PartialEq)]
pub struct OfxTxn {
    /// Place among the rows of the file.
    pub row: usize,
    pub fitid: String,
    pub date: NaiveDate,
    pub amount_cents: Cents,
    pub name: String,
    pub memo: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct OfxStatement {
    pub org: Option<String>,
    pub acct_id: Option<String>,
    pub is_credit_card: bool,
    pub balance: Option<(Cents, Option<NaiveDate>)>,
    pub txns: Vec<OfxTxn>,
}

pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let d = s.get(..8)?;
    NaiveDate::parse_from_str(d, "%Y%m%d").ok()
}

pub fn looks_like_ofx(text: &str) -> bool {
    let head = &text[..text.floor_char_boundary(2000)].to_uppercase();
    head.contains("OFXHEADER") || head.contains("<OFX>")
}

#[derive(Default)]
struct Partial {
    fitid: Option<String>,
    date: Option<NaiveDate>,
    amount: Option<Cents>,
    name: Option<String>,
    memo: Option<String>,
}

/// One statement per account block. Rows outside any block form their own.
pub fn parse(text: &str) -> Vec<OfxStatement> {
    read(text, decode, parse_amount)
}

/// The statements as Finance 0.3.1 read them. The ids of stored rows go by that.
pub fn parse_as_0_3_1(text: &str) -> Vec<OfxStatement> {
    let decode = |s: &str| {
        s.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&apos;", "'")
            .replace("&quot;", "\"")
    };
    read(text, decode, parse_money)
}

fn read(
    text: &str,
    decode: fn(&str) -> String,
    parse_amount: fn(&str) -> Option<Cents>,
) -> Vec<OfxStatement> {
    let tag = Regex::new(r"<(/?)([A-Za-z0-9.]+)>([^<]*)").unwrap();
    let mut statements: Vec<OfxStatement> = Vec::new();
    let mut org: Option<String> = None;
    let mut cur: Option<Partial> = None;
    let mut in_ledger = false;
    let mut repeats: HashMap<String, usize> = HashMap::new();
    let mut row = 0;

    for cap in tag.captures_iter(text) {
        let closing = &cap[1] == "/";
        let name = cap[2].to_uppercase();
        let value = cap[3].trim();
        let value = (!value.is_empty()).then(|| decode(value));
        match (closing, name.as_str()) {
            (false, "STMTTRN") => cur = Some(Partial::default()),
            (true, "STMTTRN") => {
                row += 1;
                if let Some(Partial {
                    fitid,
                    date: Some(date),
                    amount: Some(amount),
                    name,
                    memo,
                }) = cur.take()
                {
                    let name = name.or_else(|| memo.clone()).unwrap_or_default();
                    let fitid = fitid.unwrap_or_else(|| {
                        let key = format!("{date}:{amount}:{name}");
                        let n = repeats.entry(key.clone()).or_default();
                        *n += 1;
                        if *n == 1 { key } else { format!("{key}:{n}") }
                    });
                    current(&mut statements).txns.push(OfxTxn {
                        row,
                        fitid,
                        date,
                        amount_cents: amount,
                        name,
                        memo,
                    });
                }
            }
            (false, "STMTRS" | "CCSTMTRS" | "INVSTMTRS") => {
                repeats.clear();
                statements.push(OfxStatement {
                    is_credit_card: name == "CCSTMTRS",
                    ..Default::default()
                });
            }
            (false, "LEDGERBAL") => in_ledger = true,
            (true, "LEDGERBAL") => in_ledger = false,
            (false, field) => {
                let Some(v) = value else { continue };
                if let Some(t) = cur.as_mut() {
                    match field {
                        "FITID" => t.fitid = Some(v),
                        "DTPOSTED" => t.date = parse_date(&v),
                        "TRNAMT" => t.amount = parse_amount(&v),
                        "NAME" | "PAYEE" => t.name = Some(v),
                        "MEMO" => t.memo = Some(v),
                        _ => {}
                    }
                } else if in_ledger {
                    let balance = &mut current(&mut statements).balance;
                    match field {
                        "BALAMT" => *balance = parse_amount(&v).map(|a| (a, None)),
                        "DTASOF" => {
                            if let Some((_, date)) = balance {
                                *date = parse_date(&v);
                            }
                        }
                        _ => {}
                    }
                } else {
                    match field {
                        "ORG" => org = Some(v),
                        "ACCTID" => current(&mut statements).acct_id = Some(v),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    for st in &mut statements {
        st.org.clone_from(&org);
    }
    statements
}

/// The open statement, or a new one when the file has no account block yet.
fn current(statements: &mut Vec<OfxStatement>) -> &mut OfxStatement {
    if statements.is_empty() {
        statements.push(OfxStatement::default());
    }
    statements.last_mut().unwrap()
}

fn decode(s: &str) -> String {
    static NUMERIC: OnceLock<Regex> = OnceLock::new();
    let numeric = NUMERIC.get_or_init(|| Regex::new(r"&#(?:x([0-9A-Fa-f]+)|([0-9]+));").unwrap());
    let s = numeric.replace_all(s, |c: &Captures| {
        let code = match (c.get(1), c.get(2)) {
            (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16).ok(),
            (_, dec) => dec.and_then(|d| d.as_str().parse().ok()),
        };
        let ch = code.and_then(char::from_u32).filter(|c| !c.is_control());
        ch.map_or_else(|| c[0].to_string(), String::from)
    });
    // "&amp;" last, so "&amp;lt;" stays the text "&lt;".
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sgml_qfx() {
        let sts = parse(include_str!("../../tests/fixtures/sample.qfx"));
        assert_eq!(sts.len(), 1);
        let st = &sts[0];
        assert_eq!(st.org.as_deref(), Some("AMEX"));
        assert_eq!(st.acct_id.as_deref(), Some("XXXXXXXXXXX1005"));
        assert!(st.is_credit_card);
        assert_eq!(
            st.balance,
            Some((-84210, NaiveDate::from_ymd_opt(2026, 11, 17)))
        );
        assert_eq!(st.txns.len(), 3);
        assert_eq!(
            st.txns[0],
            OfxTxn {
                row: 1,
                fitid: "320263190001".into(),
                date: NaiveDate::from_ymd_opt(2026, 11, 15).unwrap(),
                amount_cents: -5421,
                name: "TRADER JOE'S #552".into(),
                memo: Some("GROCERY".into()),
            }
        );
        assert_eq!(st.txns[1].name, "AT&T WIRELESS");
        assert_eq!(st.txns[2].amount_cents, 50000);
    }

    #[test]
    fn parses_xml_ofx() {
        let xml = r#"<?xml version="1.0"?><OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>
            <BANKACCTFROM><ACCTID>123456789</ACCTID></BANKACCTFROM>
            <BANKTRANLIST><STMTTRN><TRNTYPE>DEBIT</TRNTYPE><DTPOSTED>20261101120000[-5:EST]</DTPOSTED>
            <TRNAMT>-12.50</TRNAMT><FITID>A1</FITID><NAME>NETFLIX.COM</NAME></STMTTRN></BANKTRANLIST>
            </STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>"#;
        assert!(looks_like_ofx(xml));
        let sts = parse(xml);
        assert_eq!(sts.len(), 1);
        let st = &sts[0];
        assert_eq!(st.acct_id.as_deref(), Some("123456789"));
        assert!(!st.is_credit_card);
        assert_eq!(st.txns.len(), 1);
        assert_eq!(st.txns[0].amount_cents, -1250);
        assert_eq!(
            st.txns[0].date,
            NaiveDate::from_ymd_opt(2026, 11, 1).unwrap()
        );
    }
    #[test]
    fn detects_ofx_with_multibyte_char_at_the_cut() {
        assert!(!looks_like_ofx(&("a".repeat(1999) + "é")));
        assert!(looks_like_ofx(
            &("<OFX>".to_string() + &"a".repeat(1994) + "é")
        ));
    }

    #[test]
    fn decodes_character_references() {
        for (text, name) in [
            ("MCDONALD&#39;S", "MCDONALD'S"),
            ("MCDONALD&#x27;S", "MCDONALD'S"),
            ("A&amp;#39;B", "A&#39;B"),
            ("A&amp;lt;B", "A&lt;B"),
            ("AT&T &#; &#0;", "AT&T &#; &#0;"),
        ] {
            assert_eq!(decode(text), name);
        }
    }
}
