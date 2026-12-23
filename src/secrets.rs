//! Secret Service keychain; the SimpleFIN access URL never touches SQLite.
//! Values are cached per process, so a locked keyring prompts once per launch.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};

const SERVICE: &str = "finance-app";

pub const SIMPLEFIN_ACCESS_URL: &str = "simplefin_access_url";

/// Last read or written value per key; `None` means absent.
fn cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember(key: &str, value: Option<String>) {
    if let Ok(mut c) = cache().lock() {
        c.insert(key.to_string(), value);
    }
}

pub fn get(key: &str) -> Result<Option<String>> {
    if let Some(hit) = cache().lock().ok().and_then(|c| c.get(key).cloned()) {
        return Ok(hit);
    }
    let entry = keyring::Entry::new(SERVICE, key)?;
    let value = match entry.get_password() {
        Ok(v) => Some(v),
        Err(keyring::Error::NoEntry) => None,
        Err(e) => return Err(e).with_context(|| format!("reading {key} from the OS keychain")),
    };
    remember(key, value.clone());
    Ok(value)
}

pub fn set(key: &str, value: &str) -> Result<()> {
    keyring::Entry::new(SERVICE, key)?
        .set_password(value)
        .with_context(|| format!("saving {key} to the OS keychain"))?;
    remember(key, Some(value.to_string()));
    Ok(())
}

pub fn delete(key: &str) -> Result<()> {
    match keyring::Entry::new(SERVICE, key)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {
            remember(key, None);
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Fails if the keyring can't save a value. Reading isn't enough to tell: a locked
/// keyring reads as empty.
pub fn check() -> Result<()> {
    const TEST: &str = "write_test";
    set(TEST, "test")
        .and_then(|()| delete(TEST))
        .context("the system keyring must be unlocked to connect")
}
