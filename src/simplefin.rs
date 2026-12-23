//! SimpleFIN Bridge client (https://www.simplefin.org/protocol.html).
//! Claiming a one-time setup token returns an access URL with embedded
//! credentials, the only secret (kept in the OS keychain).
//! `GET {access}/accounts` returns every connected bank's data.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use reqwest::Url;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::model::{Cents, parse_money};
use crate::nextcloud::{percent_decode, reason};
use crate::secrets;

/// The Bridge hard-caps requests at 90 days and warns above 45. A request
/// starts at midnight, so 45 whole days back would be over by the time of day.
pub const MAX_WINDOW_DAYS: i64 = 44;
pub const BRIDGE_URL: &str = "https://bridge.simplefin.org/";

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Org {
    pub id: Option<String>,
    pub name: Option<String>,
    pub domain: Option<String>,
}

impl Org {
    pub fn display_name(&self) -> String {
        let given = |s: &Option<String>| s.clone().filter(|s| !s.trim().is_empty());
        given(&self.name)
            .or_else(|| given(&self.domain))
            .unwrap_or_else(|| "Bank".to_string())
    }

    pub fn key(&self) -> String {
        self.id
            .clone()
            .or_else(|| self.domain.clone())
            .unwrap_or_else(|| self.display_name())
    }
}

/// Null reads as missing: one null field must not fail every bank's sync.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

fn no_transactions() -> Option<Vec<STxn>> {
    Some(Vec::new())
}

#[derive(Debug, Clone, Deserialize)]
pub struct STxn {
    #[serde(default, deserialize_with = "or_default")]
    pub id: String,
    #[serde(default, deserialize_with = "or_default")]
    pub posted: i64,
    #[serde(default)]
    pub amount: Value,
    #[serde(default, deserialize_with = "or_default")]
    pub description: String,
    #[serde(default)]
    pub payee: Option<String>,
    #[serde(default)]
    pub memo: Option<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub pending: bool,
    #[serde(default)]
    pub transacted_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SAccount {
    pub id: String,
    #[serde(default, deserialize_with = "or_default")]
    pub name: String,
    #[serde(default, deserialize_with = "or_default")]
    pub org: Org,
    pub currency: Option<String>,
    #[serde(default)]
    pub balance: Value,
    #[serde(rename = "available-balance")]
    pub available_balance: Option<Value>,
    /// `None` if the bank sent null: nothing is known, not that there are none.
    #[serde(default = "no_transactions")]
    pub transactions: Option<Vec<STxn>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccountSet {
    #[serde(default, deserialize_with = "or_default")]
    pub errors: Vec<Value>,
    /// Newer Bridge versions send structured errors here.
    #[serde(default, deserialize_with = "or_default")]
    pub errlist: Vec<Value>,
    #[serde(default, deserialize_with = "or_default")]
    pub accounts: Vec<SAccount>,
}

impl AccountSet {
    /// Human-readable error messages; the Bridge asks apps to show all of them.
    pub fn messages(&self) -> Vec<String> {
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Object(o) => o
                .get("msg")
                .or_else(|| o.get("message"))
                .and_then(Value::as_str)
                .map_or_else(|| v.to_string(), str::to_string),
            other => other.to_string(),
        };
        let mut out: Vec<String> = self.errlist.iter().map(text).collect();
        for e in self.errors.iter().map(text) {
            if !out.contains(&e) {
                out.push(e);
            }
        }
        out
    }
}

/// Amounts arrive as decimal strings ("-33.29"); accept numbers too.
pub fn amount_cents(v: &Value) -> Option<Cents> {
    match v {
        Value::String(s) => parse_money(s),
        Value::Number(n) => parse_money(&n.to_string()),
        _ => None,
    }
}

#[derive(Debug)]
pub enum BridgeError {
    /// 403: access revoked or the token was disabled. Needs a new setup token.
    Revoked,
    /// 402: SimpleFIN subscription lapsed.
    PaymentRequired,
    Other(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BridgeError::Revoked => write!(
                f,
                "SimpleFIN access was revoked. Create a new setup token and paste it in [SETTINGS]."
            ),
            BridgeError::PaymentRequired => {
                write!(
                    f,
                    "SimpleFIN subscription needs payment at bridge.simplefin.org."
                )
            }
            BridgeError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for BridgeError {}

fn http() -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("finance-desktop")
        .build()
}

/// Exchanges a one-time setup token for the permanent access URL.
pub fn claim(setup_token: &str) -> Result<String> {
    let cleaned: String = setup_token.split_whitespace().collect();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .context("that doesn't look like a SimpleFIN setup token")?;
    let claim_url = String::from_utf8(decoded).context("setup token is not valid text")?;
    let url = Url::parse(claim_url.trim()).context("setup token does not contain a URL")?;
    if url.scheme() != "https" {
        bail!("refusing a non-HTTPS claim URL");
    }
    let resp = http()?
        .post(url)
        .header(reqwest::header::CONTENT_LENGTH, "0")
        .send()
        // The claim URL is the setup token; keep it out of the message.
        .map_err(reqwest::Error::without_url)
        .context("contacting SimpleFIN Bridge")?;
    match resp.status().as_u16() {
        200..=299 => {}
        403 => bail!("this setup token was already used or is invalid; create a new one"),
        code => bail!("SimpleFIN Bridge returned HTTP {code} while claiming the token"),
    }
    let access = resp
        .text()
        .map_err(reqwest::Error::without_url)
        .context("reading the answer from SimpleFIN Bridge")?;
    let access = access.trim().to_string();
    Bridge::from_access_url(&access).context("SimpleFIN returned an unexpected access URL")?;
    Ok(access)
}

pub struct Bridge {
    base: Url,
    user: String,
    pass: String,
}

impl Bridge {
    pub fn from_access_url(access: &str) -> Result<Self> {
        let mut url = Url::parse(access.trim()).context("invalid SimpleFIN access URL")?;
        if url.scheme() != "https" {
            bail!("SimpleFIN access URL must use HTTPS");
        }
        // The URL holds them percent-encoded, even "=", which it encodes itself.
        let user = percent_decode(url.username());
        let pass = percent_decode(url.password().unwrap_or_default());
        if user.is_empty() {
            bail!("SimpleFIN access URL has no credentials");
        }
        let _ = url.set_username("");
        let _ = url.set_password(None);
        Ok(Self {
            base: url,
            user,
            pass,
        })
    }

    /// From `SIMPLEFIN_ACCESS_URL`, else the keychain. `None` if not connected.
    pub fn from_settings() -> Result<Option<Self>> {
        let access = match std::env::var("SIMPLEFIN_ACCESS_URL") {
            Ok(v) => Some(v),
            Err(_) => secrets::get(secrets::SIMPLEFIN_ACCESS_URL)?,
        };
        access
            .filter(|a| !a.trim().is_empty())
            .map(|a| Self::from_access_url(&a))
            .transpose()
    }

    /// `from_settings`, but not connected is an error.
    pub fn connected() -> Result<Self> {
        Self::from_settings()?
            .context("SimpleFIN is not connected: paste a setup token in [SETTINGS]")
    }

    /// Accounts and transactions (pending included) since `start`, unix seconds.
    pub fn accounts(&self, start: i64) -> Result<AccountSet, BridgeError> {
        let url = format!(
            "{}/accounts?start-date={start}&pending=1",
            self.base.as_str().trim_end_matches('/')
        );
        let resp = http()
            .and_then(|http| {
                http.get(url)
                    .basic_auth(&self.user, Some(&self.pass))
                    .send()
            })
            .map_err(|e| BridgeError::Other(format!("network error: {}", reason(e))))?;
        match resp.status().as_u16() {
            200..=299 => resp.json().map_err(|e| {
                BridgeError::Other(format!("bad response from SimpleFIN: {}", reason(e)))
            }),
            403 => Err(BridgeError::Revoked),
            402 => Err(BridgeError::PaymentRequired),
            code => Err(BridgeError::Other(format!(
                "SimpleFIN Bridge returned HTTP {code}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_access_url_credentials() {
        let b = Bridge::from_access_url("https://user123:secret456@bridge.simplefin.org/simplefin")
            .unwrap();
        assert_eq!(b.user, "user123");
        assert_eq!(b.pass, "secret456");
        assert_eq!(b.base.as_str(), "https://bridge.simplefin.org/simplefin");
        assert!(Bridge::from_access_url("http://u:p@example.com/x").is_err());
        assert!(Bridge::from_access_url("https://example.com/x").is_err());
    }

    #[test]
    fn rejects_garbage_setup_token() {
        assert!(claim("not base64 !!!").is_err());
        // Valid base64 of an http:// URL is refused before any request.
        let token = base64::engine::general_purpose::STANDARD.encode("http://example.com/claim");
        assert!(claim(&token).unwrap_err().to_string().contains("non-HTTPS"));
    }

    #[test]
    fn network_errors_say_why() {
        let access = "https://user:secret@localhost:1/simplefin";
        let bridge = Bridge::from_access_url(access).unwrap();
        let e = bridge.accounts(0).unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        assert!(!e.contains("secret"), "{e}");
    }

    #[test]
    fn parses_account_set_and_errors() {
        let set: AccountSet =
            serde_json::from_str(include_str!("../tests/fixtures/simplefin_1.json")).unwrap();
        assert_eq!(set.accounts.len(), 3);
        assert_eq!(amount_cents(&set.accounts[0].balance), Some(421033));
        assert_eq!(
            set.messages(),
            vec!["Connection to Discover may need attention".to_string()]
        );
    }

    #[test]
    fn access_url_credentials_are_decoded() {
        // The URL parser escapes "=" itself.
        let b = Bridge::from_access_url("https://me%40home:a%2Fb+c==@example.com/x").unwrap();
        assert_eq!((b.user.as_str(), b.pass.as_str()), ("me@home", "a/b+c=="));
    }

    #[test]
    fn null_fields_read_as_missing() {
        let set: AccountSet = serde_json::from_str(
            r#"{"errors": null, "accounts": [
                {"id": "A", "name": "Checking", "org": null, "balance": "1.00", "transactions": null},
                {"id": "B", "name": "Card", "balance": "1.00", "transactions": [
                    {"id": "T", "posted": null, "amount": "-1.00", "description": null, "pending": null}
                ]}
            ]}"#,
        )
        .unwrap();
        assert!(set.errlist.is_empty() && set.accounts[0].transactions.is_none());
        let t = &set.accounts[1].transactions.as_ref().unwrap()[0];
        assert_eq!(
            (t.posted, t.description.as_str(), t.pending),
            (0, "", false)
        );
    }
}
