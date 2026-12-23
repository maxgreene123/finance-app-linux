//! Category edits shared between devices through files in a Nextcloud folder.
//! Each device writes only its own file. Merging keeps the newest value of each
//! key, so devices agree whatever order the files arrive in. Bank data isn't
//! shared: each device gets it from SimpleFIN. The file format is the same as
//! Finance for iPhone and Mac.
//!
//! Keys:
//!   category:<name>  custom category → kind
//!   icon:<name>      category → SF Symbol name
//!   rule:<identity>  rule → category name
//!   txn:<id>         transaction → category picked by hand
//! Categories go by name because their ids differ between databases.
//! Transactions go by id, which comes from SimpleFIN.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::model::*;
use crate::nextcloud::NextcloudAccount;
use crate::{categorize, db};

/// One synced value. `None` means removed: a cleared choice or a deleted rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Seconds since 1970.
    pub time: f64,
    pub device: String,
}

impl Entry {
    /// Ties go to the higher device id, so every device picks the same winner.
    fn is_newer_than(&self, other: &Entry) -> bool {
        if self.time != other.time {
            self.time > other.time
        } else {
            self.device > other.device
        }
    }
}

/// What a device writes to the shared folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub version: i64,
    pub device: String,
    pub entries: BTreeMap<String, Entry>,
}

impl SyncFile {
    pub fn new(device: &str, entries: BTreeMap<String, Entry>) -> Self {
        SyncFile {
            platform: Some("Linux".into()),
            version: 1,
            device: device.to_string(),
            entries,
        }
    }
}

/// The file a device writes to the shared folder.
pub fn file_name(device: &str) -> String {
    format!("finance-sync-{device}.json")
}

/// Whether a file in the shared folder is another device's.
pub fn is_sync_file(name: &str, other_than: &str) -> bool {
    name.starts_with("finance-sync-") && name.ends_with(".json") && name != file_name(other_than)
}

/// What a device keeps between syncs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// The newest known value of every key, from any device.
    #[serde(default)]
    pub entries: BTreeMap<String, Entry>,
    /// This device's values after its last sync, to tell which ones changed since.
    #[serde(default)]
    pub observed: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    #[default]
    TwoWay,
    ChooseSource,
    DownloadAll,
    DownloadFrom(String),
}

/// Sync settings for one database, in `cloud-sync.json` next to `finance.db`
/// since the merge state describes that database. The app password is in
/// the system keyring.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub mode: SyncMode,
    pub device: String,
    #[serde(default)]
    pub nextcloud: Option<NextcloudAccount>,
    /// RFC 3339.
    #[serde(default)]
    pub last_sync: Option<String>,
    /// The id of the database `state` describes, also in its `meta` table.
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub state: State,
    /// Seconds this computer's clock is ahead of the server's.
    #[serde(default)]
    pub clock_ahead: i64,
}

impl Default for Config {
    fn default() -> Self {
        Config::for_device(random_id())
    }
}

impl Config {
    /// Sync off, keeping the device id.
    pub fn for_device(device: String) -> Self {
        Config {
            mode: SyncMode::TwoWay,
            device,
            nextcloud: None,
            last_sync: None,
            database: None,
            state: State::default(),
            clock_ahead: 0,
        }
    }

    /// The time by the server's clock, which all devices share. By a clock that runs fast,
    /// a choice would beat later ones made on the other devices.
    fn now(&self) -> f64 {
        now_seconds() - self.clock_ahead as f64
    }

    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("cloud-sync.json")
    }

    /// A missing or unreadable file means sync is off.
    pub fn load(data_dir: &Path) -> Config {
        Config::read(data_dir).ok().flatten().unwrap_or_default()
    }

    /// `load` for the window. A new device id is saved, or it would be another one at every
    /// launch. Returns what to tell the user if the settings are there but can't be read.
    pub fn open(data_dir: &Path) -> (Config, Option<anyhow::Error>) {
        let config = match Config::read(data_dir) {
            Ok(Some(config)) => return (config, None),
            Ok(None) => Config::default(),
            Err(e) => {
                let e = e.context(
                    "Sync between devices is off, because its settings could not be read. \
                     Connect Nextcloud again in [SETTINGS]",
                );
                return (Config::default(), Some(e));
            }
        };
        let saved = config.save(data_dir);
        (config, saved.err())
    }

    fn read(data_dir: &Path) -> Result<Option<Config>> {
        let path = Config::path(data_dir);
        let bytes = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            read => read.with_context(|| format!("reading {}", path.display()))?,
        };
        let config = serde_json::from_slice(&bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(Some(config))
    }

    /// Written to a temporary file first, so a crash never leaves half a file.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let path = Config::path(data_dir);
        std::fs::create_dir_all(data_dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(data_dir)?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.persist(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

/// A random UUID in the form the other apps use.
fn random_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("system random number generator");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

const DATABASE_ID: &str = "cloud_sync_db";

/// Categories that no rule or manual choice uses.
const UNUSED_CATEGORY: &str = "name = ?1
    AND NOT EXISTS (SELECT 1 FROM rules WHERE category_id = categories.id)
    AND NOT EXISTS (SELECT 1 FROM transactions
                    WHERE category_id = categories.id AND category_source = 'user')";

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Icons picked for categories, by category name. Kept as JSON in `meta`, so
/// the categories table stays in the shared format.
pub fn category_icons(conn: &Connection) -> Result<BTreeMap<String, String>> {
    Ok(db::meta_get(conn, "category_icons")?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

pub(crate) fn set_category_icons(
    conn: &Connection,
    icons: &BTreeMap<String, String>,
) -> Result<()> {
    db::meta_set(conn, "category_icons", &serde_json::to_string(icons)?)
}

pub fn set_icon(conn: &Connection, name: &str, symbol: Option<&str>) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut icons = category_icons(&tx)?;
    if let Some(symbol) = symbol {
        icons.insert(name.to_string(), symbol.to_string());
    } else {
        icons.remove(name);
    }
    set_category_icons(&tx, &icons)?;
    tx.commit()?;
    Ok(())
}

/// This device's synced values, read from the database.
pub fn snapshot(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let categories = db::categories(conn)?;
    let mut names: HashMap<i64, &str> = HashMap::new();
    for c in &categories {
        names.entry(c.id).or_insert(&c.name);
    }
    let built_in: HashSet<&str> = db::DEFAULT_CATEGORIES.iter().map(|(n, _)| *n).collect();
    let mut out = BTreeMap::new();
    for c in categories
        .iter()
        .filter(|c| !built_in.contains(c.name.as_str()))
    {
        out.insert(format!("category:{}", c.name), c.kind.as_str().to_string());
    }
    for (name, symbol) in category_icons(conn)? {
        out.insert(format!("icon:{name}"), symbol);
    }
    // Newest rule first, so it wins over an older one with the same identity.
    for r in db::rules(conn)? {
        if let Some(name) = names.get(&r.category_id) {
            out.entry(rule_key(&r)).or_insert_with(|| name.to_string());
        }
    }
    let mut stmt = conn.prepare(
        "SELECT t.id, c.name FROM transactions t JOIN categories c ON c.id = t.category_id
         WHERE t.category_source = 'user'",
    )?;
    let mut choices = stmt.query([])?;
    while let Some(row) = choices.next()? {
        out.insert(format!("txn:{}", row.get::<_, String>(0)?), row.get(1)?);
    }
    Ok(out)
}

/// The values this device's database must change to: key → new value.
pub type Changes = BTreeMap<String, Option<String>>;

/// Records this device's changes since the last sync as edits made at `now`.
fn stamp_edits(state: &mut State, local: &BTreeMap<String, String>, device: &str, now: f64) {
    let keys: HashSet<&String> = local.keys().chain(state.observed.keys()).collect();
    for key in keys {
        let value = local.get(key);
        let known = state.entries.get(key);
        // A value that matches its entry was applied by a sync that didn't finish, not edited.
        if value == state.observed.get(key) || known.is_some_and(|e| e.value.as_ref() == value) {
            continue;
        }
        let entry = Entry {
            value: value.cloned(),
            // Later than the entry it replaces, even when that device's clock runs fast.
            time: known.map_or(now, |e| now.max(e.time + 0.001)),
            device: device.to_string(),
        };
        state.entries.insert(key.clone(), entry);
    }
}

/// Records this device's changes since the last sync, then takes the newest
/// value of each key from `remote`.
pub fn merge(
    state: &mut State,
    local: &BTreeMap<String, String>,
    remote: &[SyncFile],
    device: &str,
    now: f64,
) -> Changes {
    stamp_edits(state, local, device, now);
    for file in remote
        .iter()
        .filter(|f| f.version == 1 && f.device != device)
    {
        merge_entries(&mut state.entries, &file.entries);
    }
    differences(&state.entries, local)
}

/// The first sync after connecting finds values here without their times. One that a device
/// has published, such as this one before it stopped syncing, was made back then: as an edit
/// made now, it would undo what the others changed since.
fn take_known_times(state: &mut State, local: &BTreeMap<String, String>, files: &[SyncFile]) {
    for file in files.iter().filter(|f| f.version == 1) {
        let mut known = file.entries.clone();
        known.retain(|key, entry| entry.value.as_ref() == local.get(key));
        merge_entries(&mut state.entries, &known);
    }
}

fn merge_entries(entries: &mut BTreeMap<String, Entry>, incoming: &BTreeMap<String, Entry>) {
    for (key, entry) in incoming {
        if entries.get(key).is_none_or(|old| entry.is_newer_than(old)) {
            entries.insert(key.clone(), entry.clone());
        }
    }
}

fn differences(entries: &BTreeMap<String, Entry>, local: &BTreeMap<String, String>) -> Changes {
    entries
        .iter()
        .filter(|(key, entry)| entry.value.as_ref() != local.get(*key))
        .map(|(key, entry)| (key.clone(), entry.value.clone()))
        .collect()
}

/// The `txn:` keys whose transaction isn't in the database.
fn missing_txns<'a>(
    conn: &Connection,
    keys: impl Iterator<Item = &'a String>,
) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT 1 FROM transactions WHERE id = ?1")?;
    let mut missing = HashSet::new();
    for key in keys {
        if let Some(id) = key.strip_prefix("txn:")
            && !stmt.exists([id])?
        {
            missing.insert(key.clone());
        }
    }
    Ok(missing)
}

/// Drops changes that `apply` would leave undone, so they don't count as
/// changes on every sync. Their entries stay, to apply once they can.
fn drop_blocked(
    conn: &Connection,
    local: &BTreeMap<String, String>,
    changes: &mut Changes,
) -> Result<()> {
    let missing = missing_txns(conn, changes.keys())?;
    changes.retain(|key, value| {
        !missing.contains(key)
            // Names are trimmed here but may not be on the device that sent them.
            && value
                .as_ref()
                .is_none_or(|v| local.get(key).map(String::as_str) != Some(v.trim()))
    });
    // Applying these can free a category that is still in use now.
    let frees_categories = changes
        .keys()
        .any(|key| key.starts_with("rule:") || key.starts_with("txn:"));
    let mut unused = conn.prepare(&format!("SELECT 1 FROM categories WHERE {UNUSED_CATEGORY}"))?;
    let mut blocked = Vec::new();
    for (key, value) in changes.iter() {
        let Some(name) = key.strip_prefix("category:") else {
            continue;
        };
        let applies = match value {
            Some(_) => name == name.trim() || db::category_id(conn, name.trim())?.is_none(),
            None => frees_categories || unused.exists([name])?,
        };
        if !applies {
            blocked.push(key.clone());
        }
    }
    for key in blocked {
        changes.remove(&key);
    }
    Ok(())
}

/// Writes merged values into the database and re-runs categorization. A choice
/// for a transaction this device doesn't have yet waits until it arrives.
pub fn apply(conn: &Connection, changes: &Changes) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut ids: HashMap<String, i64> = HashMap::new();
    for c in db::categories(&tx)? {
        ids.entry(c.name).or_insert(c.id);
    }
    for (key, value) in changes {
        if let (Some(name), Some(kind)) = (key.strip_prefix("category:"), value) {
            let name = name.trim();
            let kind = CategoryKind::parse(kind);
            if let Some(id) = ids.get(name) {
                tx.execute(
                    "UPDATE categories SET kind = ?1 WHERE id = ?2",
                    (kind.as_str(), id),
                )?;
            } else {
                ids.insert(name.to_string(), db::add_category(&tx, name, kind)?);
            }
        }
    }
    let mut category_id = |name: &str| -> Result<i64> {
        let name = name.trim();
        if let Some(id) = ids.get(name) {
            return Ok(*id);
        }
        let id = db::add_category(&tx, name, db::missing_kind(&tx, name)?)?;
        ids.insert(name.to_string(), id);
        Ok(id)
    };
    let mut icons = category_icons(&tx)?;
    let mut rules_by_key: HashMap<String, Vec<i64>> = HashMap::new();
    for r in db::rules(&tx)? {
        rules_by_key.entry(rule_key(&r)).or_default().push(r.id);
    }
    for (key, value) in changes {
        if let Some(name) = key.strip_prefix("icon:") {
            match value {
                Some(symbol) => icons.insert(name.to_string(), symbol.clone()),
                None => icons.remove(name),
            };
        } else if let Some(mut rule) = parse_rule_key(key) {
            for id in rules_by_key.get(key).into_iter().flatten() {
                db::delete_rule(&tx, *id)?;
            }
            if let Some(name) = value {
                rule.category_id = category_id(name)?;
                db::add_rule(&tx, &rule)?;
            }
        } else if let Some(id) = key.strip_prefix("txn:")
            && db::txn(&tx, id)?.is_some()
        {
            match value {
                Some(name) => {
                    db::set_txn_category(&tx, id, Some(category_id(name)?), CategorySource::User)?
                }
                None => db::set_txn_category(&tx, id, None, CategorySource::None)?,
            }
        }
    }
    for (key, value) in changes {
        if let Some(name) = key.strip_prefix("category:")
            && value.is_none()
            && !db::DEFAULT_CATEGORIES
                .iter()
                .any(|(default, _)| *default == name)
        {
            db::remember_kind(&tx, name)?;
            tx.execute(
                &format!("DELETE FROM categories WHERE {UNUSED_CATEGORY}"),
                [name],
            )?;
        }
    }
    set_category_icons(&tx, &icons)?;
    tx.commit()?;
    if changes.keys().any(|key| !key.starts_with("icon:")) {
        categorize::apply_all(conn)?;
    }
    Ok(())
}

/// Records local edits now, so they carry the time they were made even when the
/// other devices can't be reached until later. Only two-way sync shares edits.
pub fn record_edits(conn: &Connection, config: &mut Config, data_dir: &Path) -> Result<()> {
    if config.nextcloud.is_some() && config.mode == SyncMode::TwoWay {
        let before = (config.database.clone(), config.state.observed.clone());
        record_at(conn, config, config.now())?;
        if before != (config.database.clone(), config.state.observed.clone()) {
            config.save(data_dir)?;
        }
    }
    Ok(())
}

/// Returns this device's values. A choice whose transaction is gone isn't an
/// edit: banks replace pending transactions, and other devices may still have it.
fn record_at(conn: &Connection, config: &mut Config, now: f64) -> Result<BTreeMap<String, String>> {
    check_database(conn, config)?;
    let missing = missing_txns(conn, config.state.observed.keys())?;
    config
        .state
        .observed
        .retain(|key, _| !missing.contains(key));
    let local = snapshot(conn)?;
    keep_moved_choices(conn, &mut config.state, &local, &missing)?;
    stamp_edits(&mut config.state, &local, &config.device, now);
    config.state.observed = local.clone();
    Ok(local)
}

/// A choice that a bank sync moved here from a transaction now gone wasn't made
/// now. It keeps the time it was made, or it would beat a later choice made for
/// the new transaction on another device.
fn keep_moved_choices(
    conn: &Connection,
    state: &mut State,
    local: &BTreeMap<String, String>,
    gone: &HashSet<String>,
) -> Result<()> {
    if gone.is_empty() {
        return Ok(());
    }
    let mut moved = BTreeMap::new();
    for (key, value) in local {
        let Some(id) = key.strip_prefix("txn:") else {
            continue;
        };
        if state.observed.contains_key(key) {
            continue;
        }
        if let Some(from) = db::moved_from(conn, id)?.map(|old| format!("txn:{old}"))
            && gone.contains(&from)
            && let Some(entry) = state.entries.get(&from)
            && entry.value.as_ref() == Some(value)
        {
            moved.insert(key.clone(), entry.clone());
            state.observed.insert(key.clone(), value.clone());
        }
    }
    merge_entries(&mut state.entries, &moved);
    Ok(())
}

/// One merge against the other devices' files: records local changes, applies
/// remote ones, and returns this device's file to upload and whether the
/// database changed. Calls `save` before changing the database, so after a
/// crash the applied values aren't taken for local edits. On the first sync after
/// connecting, `remote` has this device's own older file too.
pub fn sync_with(
    conn: &Connection,
    config: &mut Config,
    remote: &[SyncFile],
    save: impl Fn(&Config) -> Result<()>,
) -> Result<(Option<SyncFile>, bool)> {
    if config.mode == SyncMode::ChooseSource {
        return Ok((None, false));
    }
    // Also before a download: two-way sync can be turned on later.
    if config.database.is_none() {
        take_known_times(&mut config.state, &snapshot(conn)?, remote);
    }
    if config.mode != SyncMode::TwoWay {
        return Ok((None, download(conn, config, remote, save)?));
    }
    let now = config.now();
    let local = record_at(conn, config, now)?;
    let mut changes = merge(&mut config.state, &local, remote, &config.device, now);
    drop_blocked(conn, &local, &mut changes)?;
    if !changes.is_empty() {
        save(config)?;
        apply(conn, &changes)?;
        config.state.observed = snapshot(conn)?;
    }
    let file = SyncFile::new(&config.device, config.state.entries.clone());
    Ok((Some(file), !changes.is_empty()))
}

fn download(
    conn: &Connection,
    config: &mut Config,
    remote: &[SyncFile],
    save: impl Fn(&Config) -> Result<()>,
) -> Result<bool> {
    let files = remote
        .iter()
        .filter(|file| file.version == 1 && file.device != config.device);
    let mut entries = BTreeMap::new();
    match &config.mode {
        SyncMode::DownloadAll => {
            for file in files {
                merge_entries(&mut entries, &file.entries);
            }
            // This device may have shared a newer choice that the others haven't read yet.
            for (key, entry) in &mut entries {
                let known = config.state.entries.get(key);
                if let Some(known) = known.filter(|known| known.is_newer_than(entry)) {
                    *entry = known.clone();
                }
            }
        }
        SyncMode::DownloadFrom(id) => {
            let file = files
                .into_iter()
                .find(|f| &f.device == id)
                .context("Selected device has no sync file in this folder.")?;
            entries = file.entries.clone();
        }
        SyncMode::ChooseSource | SyncMode::TwoWay => bail!("expected a download source"),
    }
    check_database(conn, config)?;
    let local = snapshot(conn)?;
    let mut changes = differences(&entries, &local);
    drop_blocked(conn, &local, &mut changes)?;
    merge_entries(&mut config.state.entries, &entries);
    let observed = if changes.is_empty() {
        local
    } else {
        save(config)?;
        apply(conn, &changes)?;
        snapshot(conn)?
    };
    // Only downloaded keys become observed. Local-only edits can still be shared when two-way sync resumes.
    for key in entries.keys() {
        if let Some(value) = observed.get(key) {
            config.state.observed.insert(key.clone(), value.clone());
        } else {
            config.state.observed.remove(key);
        }
    }
    Ok(!changes.is_empty())
}

/// After a backup replaced the database: takes its shared values as already
/// seen, so the next sync brings them up to date with the other devices instead
/// of sending the backup's older values out as new edits. Values that were never
/// shared still go out.
pub fn adopt_database(conn: &Connection, config: &mut Config, data_dir: &Path) -> Result<()> {
    if config.nextcloud.is_some() {
        adopt(conn, config)?;
        config.save(data_dir)?;
    }
    Ok(())
}

/// The id is always new: a backup of this database holds the old one, so
/// restoring that by hand is noticed too.
fn adopt(conn: &Connection, config: &mut Config) -> Result<()> {
    let entries = &config.state.entries;
    let mut observed = snapshot(conn)?;
    observed.retain(|key, _| entries.contains_key(key));
    let id = random_id();
    db::meta_set(conn, DATABASE_ID, &id)?;
    config.state.observed = observed;
    config.database = Some(id);
    Ok(())
}

/// Adopts the database if it isn't the one the state describes, such as after
/// `finance.db` was deleted or restored by hand. Otherwise everything missing
/// from it would be deleted on the other devices.
fn check_database(conn: &Connection, config: &mut Config) -> Result<()> {
    match (db::meta_get(conn, DATABASE_ID)?, &config.database) {
        (None, None) => {
            let id = random_id();
            db::meta_set(conn, DATABASE_ID, &id)?;
            config.database = Some(id);
            Ok(())
        }
        // The state was not saved after the id was made.
        (Some(id), None) => {
            config.database = Some(id);
            Ok(())
        }
        (found, known) if found == *known => Ok(()),
        _ => adopt(conn, config),
    }
}

/// A rule's identity, without its category. The pattern goes last because it
/// may contain "|".
pub fn rule_key(r: &Rule) -> String {
    let opt = |c: Option<Cents>| c.map(|c| c.to_string()).unwrap_or_default();
    format!(
        "rule:{}|{}|{}|{}|{}|{}",
        r.field.as_str(),
        r.match_type.as_str(),
        r.account_id.as_deref().unwrap_or_default(),
        opt(r.min_cents),
        opt(r.max_cents),
        r.pattern
    )
}

fn parse_rule_key(key: &str) -> Option<Rule> {
    let p: Vec<&str> = key.strip_prefix("rule:")?.splitn(6, '|').collect();
    if p.len() != 6 || p[5].is_empty() {
        return None;
    }
    Some(Rule {
        id: 0,
        field: RuleField::parse(p[0]),
        match_type: MatchType::parse(p[1]),
        pattern: p[5].to_string(),
        account_id: (!p[2].is_empty()).then(|| p[2].to_string()),
        min_cents: p[3].parse().ok(),
        max_cents: p[4].parse().ok(),
        category_id: 0,
        priority: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{sample_account, sample_txn};

    fn sync_with(
        conn: &Connection,
        config: &mut Config,
        remote: &[SyncFile],
    ) -> Result<(Option<SyncFile>, bool)> {
        super::sync_with(conn, config, remote, |_| Ok(()))
    }

    fn add_txn(conn: &Connection, id: &str) {
        db::upsert_account(conn, &sample_account("acc", "depository", 0)).unwrap();
        db::upsert_txn(conn, &sample_txn(id, "acc", "2026-11-01", "SHOP", -900)).unwrap();
    }

    fn choose(conn: &Connection, id: &str, category: &str) {
        let category = db::category_id(conn, category).unwrap().unwrap();
        db::set_txn_category(conn, id, Some(category), CategorySource::User).unwrap();
    }

    /// As `sync::apply` does when a hold posts under another id.
    fn post(conn: &Connection, hold: &str, posted: &str) {
        let hold = db::txn(conn, hold).unwrap().unwrap();
        db::move_txn_category(conn, &hold, posted).unwrap();
        db::delete_txn(conn, &hold.id).unwrap();
    }

    fn peer(entries: &[(&str, Option<&str>, f64)]) -> SyncFile {
        let entries = entries
            .iter()
            .map(|(key, value, time)| (key.to_string(), entry(*value, *time, "PEER")));
        SyncFile::new("PEER", entries.collect())
    }

    fn entry(value: Option<&str>, time: f64, device: &str) -> Entry {
        Entry {
            value: value.map(String::from),
            time,
            device: device.into(),
        }
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn local_edits_are_stamped_and_newest_remote_wins() {
        let mut state = State {
            observed: map(&[("txn:a", "Dining"), ("txn:b", "Gas")]),
            ..Default::default()
        };
        let local = map(&[("txn:a", "Groceries"), ("txn:b", "Gas")]);
        let remote = SyncFile::new(
            "OTHER",
            [
                ("txn:a".to_string(), entry(Some("Travel"), 50.0, "OTHER")),
                ("txn:b".to_string(), entry(Some("Pets"), 50.0, "OTHER")),
            ]
            .into(),
        );
        let changes = merge(&mut state, &local, &[remote], "ME", 100.0);
        // Ours is newer for txn:a; theirs fills txn:b.
        assert_eq!(state.entries["txn:a"].value.as_deref(), Some("Groceries"));
        assert_eq!(
            changes,
            [("txn:b".to_string(), Some("Pets".to_string()))].into()
        );
    }

    #[test]
    fn removal_syncs_and_ties_go_to_higher_device() {
        let mut state = State {
            observed: map(&[("rule:any|contains||||X", "Gas")]),
            ..Default::default()
        };
        let changes = merge(&mut state, &BTreeMap::new(), &[], "B", 10.0);
        assert!(changes.is_empty());
        assert_eq!(state.entries["rule:any|contains||||X"].value, None);

        let a = entry(Some("x"), 5.0, "A");
        let b = entry(Some("y"), 5.0, "B");
        assert!(b.is_newer_than(&a) && !a.is_newer_than(&b));
    }

    #[test]
    fn reads_the_mac_file_format() {
        // As Swift's JSONEncoder writes it: a cleared value has no "value" key.
        let json = r#"{"version":1,"device":"8F1C","entries":{
            "txn:sfin:1:2":{"value":"Dining","time":1764528911.123456,"device":"8F1C"},
            "rule:any|contains||||A\/B":{"time":1764528900,"device":"8F1C"}}}"#;
        let f: SyncFile = serde_json::from_str(json).unwrap();
        assert_eq!(f.entries["txn:sfin:1:2"].value.as_deref(), Some("Dining"));
        assert_eq!(f.entries["rule:any|contains||||A/B"].value, None);
        let out = serde_json::to_string(&f).unwrap();
        assert!(out.contains(r#""version":1"#) && !out.contains("null"));
    }

    #[test]
    fn rule_keys_round_trip() {
        let r = Rule {
            id: 7,
            field: RuleField::Merchant,
            match_type: MatchType::Regex,
            pattern: "A|B".into(),
            account_id: Some("sfin:1".into()),
            min_cents: Some(-500),
            max_cents: None,
            category_id: 3,
            priority: 2,
        };
        let key = rule_key(&r);
        assert_eq!(key, "rule:merchant|regex|sfin:1|-500||A|B");
        let back = parse_rule_key(&key).unwrap();
        assert_eq!(rule_key(&back), key);
    }

    #[test]
    fn icon_removal_syncs_before_bank_setup() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        set_category_icons(&conn, &map(&[("Dining", "fork.knife")])).unwrap();
        sync_with(&conn, &mut config, &[]).unwrap();
        set_category_icons(&conn, &BTreeMap::new()).unwrap();
        let (file, _) = sync_with(&conn, &mut config, &[]).unwrap();
        assert_eq!(file.unwrap().entries["icon:Dining"].value, None);
        assert!(category_icons(&conn).unwrap().is_empty());
    }

    #[test]
    fn download_modes_do_not_publish_or_stamp_local_edits() {
        let conn = db::open_in_memory().unwrap();
        let mut cfg = Config::for_device("LINUX".into());
        db::add_category(&conn, "Private", CategoryKind::Expense).unwrap();
        let file = |id, value, time| {
            SyncFile::new(
                id,
                [("icon:Dining".into(), entry(Some(value), time, id))].into(),
            )
        };
        let files = [file("WIN", "fork.knife", 1.0), file("MAC", "mug.fill", 2.0)];
        cfg.mode = SyncMode::ChooseSource;
        assert!(sync_with(&conn, &mut cfg, &files).unwrap().0.is_none());
        assert!(category_icons(&conn).unwrap().is_empty());
        cfg.mode = SyncMode::DownloadFrom("WIN".into());
        assert!(sync_with(&conn, &mut cfg, &files).unwrap().0.is_none());
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "fork.knife");
        assert!(sync_with(&conn, &mut cfg, &files[1..]).is_err());
        cfg.mode = SyncMode::DownloadAll;
        let (upload, _) = sync_with(&conn, &mut cfg, &files).unwrap();
        assert!(upload.is_none());
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "mug.fill");
        assert!(!cfg.state.entries.contains_key("category:Private"));
        cfg.mode = SyncMode::TwoWay;
        let upload = sync_with(&conn, &mut cfg, &files).unwrap().0.unwrap();
        assert_eq!(upload.entries["icon:Dining"].time, 2.0);
        assert_eq!(upload.entries["category:Private"].device, "LINUX");
    }

    #[test]
    fn newer_category_kind_preserves_local_id() {
        let conn = db::open_in_memory().unwrap();
        let id = db::add_category(&conn, "Shared", CategoryKind::Expense).unwrap();
        apply(
            &conn,
            &[("category:Shared".into(), Some("income".into()))].into(),
        )
        .unwrap();
        let category = db::categories(&conn)
            .unwrap()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap();
        assert_eq!(category.kind, CategoryKind::Income);
    }

    #[test]
    fn renamed_category_moves_icon_and_keeps_referenced_categories() {
        let a = db::open_in_memory().unwrap();
        let b = db::open_in_memory().unwrap();
        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        let id = db::add_category(&a, "Coffee", CategoryKind::Expense).unwrap();
        set_category_icons(&a, &map(&[("Coffee", "mug.fill")])).unwrap();
        let (file, _) = sync_with(&a, &mut ca, &[]).unwrap();
        sync_with(&b, &mut cb, &[file.unwrap()]).unwrap();

        db::rename_category(&a, id, "Cafe").unwrap();
        let (file, _) = sync_with(&a, &mut ca, &[]).unwrap();
        sync_with(&b, &mut cb, &[file.unwrap()]).unwrap();
        assert!(db::category_id(&b, "Coffee").unwrap().is_none());
        assert_eq!(snapshot(&a).unwrap(), snapshot(&b).unwrap());
        assert_eq!(category_icons(&b).unwrap(), map(&[("Cafe", "mug.fill")]));

        let cafe = db::category_id(&b, "Cafe").unwrap().unwrap();
        categorize::add_contains_rule(&b, "LATTE", cafe).unwrap();
        apply(&b, &[("category:Cafe".into(), None)].into()).unwrap();
        assert_eq!(db::category_id(&b, "Cafe").unwrap(), Some(cafe));
        assert_eq!(db::rules(&b).unwrap().len(), 1);
    }

    #[test]
    fn two_databases_converge() {
        let a = db::open_in_memory().unwrap();
        let b = db::open_in_memory().unwrap();
        for conn in [&a, &b] {
            db::upsert_account(conn, &sample_account("acc", "depository", 0)).unwrap();
            db::upsert_txn(
                conn,
                &sample_txn("t1", "acc", "2026-11-01", "CORNER CAFE", -900),
            )
            .unwrap();
        }
        let coffee = db::add_category(&a, "Coffee", CategoryKind::Expense).unwrap();
        db::set_txn_category(&a, "t1", Some(coffee), CategorySource::User).unwrap();
        categorize::add_contains_rule(&a, "CAFE", coffee).unwrap();
        set_category_icons(&a, &map(&[("Coffee", "cup.and.saucer")])).unwrap();

        let mut ca = Config::for_device("A".into());
        let mut cb = Config::for_device("B".into());
        let (fa, _) = sync_with(&a, &mut ca, &[]).unwrap();
        let (_, changed) = sync_with(&b, &mut cb, &[fa.unwrap()]).unwrap();
        assert!(changed);

        let coffee_b = db::category_id(&b, "Coffee").unwrap();
        assert!(coffee_b.is_some());
        let t = db::txn(&b, "t1").unwrap().unwrap();
        assert_eq!(
            (t.category_id, t.category_source),
            (coffee_b, CategorySource::User)
        );
        assert_eq!(db::rules(&b).unwrap().len(), 1);
        assert_eq!(category_icons(&b).unwrap()["Coffee"], "cup.and.saucer");
        assert_eq!(snapshot(&a).unwrap(), snapshot(&b).unwrap());

        // Clearing the choice on B clears it on A.
        db::set_txn_category(&b, "t1", None, CategorySource::None).unwrap();
        let (fb, _) = sync_with(&b, &mut cb, &[]).unwrap();
        sync_with(&a, &mut ca, &[fb.unwrap()]).unwrap();
        assert_ne!(
            db::txn(&a, "t1").unwrap().unwrap().category_source,
            CategorySource::User
        );
    }

    #[test]
    fn replaced_database_publishes_no_tombstones() {
        let old = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        let coffee = db::add_category(&old, "Coffee", CategoryKind::Expense).unwrap();
        categorize::add_contains_rule(&old, "CAFE", coffee).unwrap();
        set_icon(&old, "Coffee", Some("mug.fill")).unwrap();
        sync_with(&old, &mut config, &[]).unwrap();
        let shared = snapshot(&old).unwrap();

        // Deleted by hand: the new database has no id.
        let new = db::open_in_memory().unwrap();
        let (file, _) = sync_with(&new, &mut config, &[]).unwrap();
        assert!(file.unwrap().entries.values().all(|e| e.value.is_some()));
        assert_eq!(snapshot(&new).unwrap(), shared);

        // Restored by hand from before that: another id.
        db::delete_rule(&old, db::rules(&old).unwrap()[0].id).unwrap();
        let (file, _) = sync_with(&old, &mut config, &[]).unwrap();
        assert!(file.unwrap().entries.values().all(|e| e.value.is_some()));
        assert_eq!(snapshot(&old).unwrap(), shared);

        // The ids match again, so a removal is an edit.
        set_icon(&old, "Coffee", None).unwrap();
        let (file, _) = sync_with(&old, &mut config, &[]).unwrap();
        assert_eq!(file.unwrap().entries["icon:Coffee"].value, None);
    }

    #[test]
    fn copy_kept_before_an_import_is_a_replaced_database() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        sync_with(&conn, &mut config, &[]).unwrap();
        let before = db::meta_get(&conn, DATABASE_ID).unwrap();
        assert_eq!(before, config.database);
        // An imported backup of this same database has the same id.
        adopt(&conn, &mut config).unwrap();
        assert_ne!(config.database, before);
        assert_eq!(db::meta_get(&conn, DATABASE_ID).unwrap(), config.database);
    }

    #[test]
    fn deleted_pending_row_publishes_no_tombstone() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        for id in ["pending", "other"] {
            add_txn(&conn, id);
            choose(&conn, id, "Dining");
        }
        sync_with(&conn, &mut config, &[]).unwrap();
        db::delete_txn(&conn, "pending").unwrap();
        db::set_txn_category(&conn, "other", None, CategorySource::None).unwrap();
        let (file, changed) = sync_with(&conn, &mut config, &[]).unwrap();
        let entries = file.unwrap().entries;
        assert_eq!(entries["txn:pending"].value.as_deref(), Some("Dining"));
        assert_eq!(entries["txn:other"].value, None);
        assert!(!changed);
    }

    #[test]
    fn adopted_database_takes_newer_shared_values() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        config.state.entries = peer(&[("icon:Dining", Some("mug.fill"), 5.0)]).entries;
        set_icon(&conn, "Dining", Some("fork.knife")).unwrap();
        adopt(&conn, &mut config).unwrap();
        let (file, _) = sync_with(&conn, &mut config, &[]).unwrap();
        assert_eq!(file.unwrap().entries["icon:Dining"].time, 5.0);
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "mug.fill");
    }

    #[test]
    fn adopted_database_publishes_values_never_shared() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        db::add_category(&conn, "Coffee", CategoryKind::Expense).unwrap();
        adopt(&conn, &mut config).unwrap();
        let (file, _) = sync_with(&conn, &mut config, &[]).unwrap();
        let entries = file.unwrap().entries;
        assert_eq!(entries["category:Coffee"].value.as_deref(), Some("expense"));
    }

    #[test]
    fn second_sync_reports_no_change() {
        let file = peer(&[
            ("txn:elsewhere", Some("Dining"), 5.0),
            ("category:Cafe", None, 5.0),
            ("category: Tea ", Some("expense"), 5.0),
            ("rule:any|contains||||TEA", Some(" Tea "), 5.0),
        ]);
        for mode in [SyncMode::TwoWay, SyncMode::DownloadAll] {
            let conn = db::open_in_memory().unwrap();
            let mut config = Config::for_device("A".into());
            config.mode = mode;
            let cafe = db::add_category(&conn, "Cafe", CategoryKind::Expense).unwrap();
            categorize::add_contains_rule(&conn, "LATTE", cafe).unwrap();
            // Known here, so its removal elsewhere is newer than this device's value.
            config.state.observed = map(&[("category:Cafe", "expense")]);
            let files = [file.clone()];
            assert!(sync_with(&conn, &mut config, &files).unwrap().1);
            assert!(!sync_with(&conn, &mut config, &files).unwrap().1);
            assert_eq!(db::category_id(&conn, "Cafe").unwrap(), Some(cafe));
            assert!(config.state.entries.contains_key("txn:elsewhere"));
            assert_eq!(config.state.entries["category:Cafe"].value, None);
        }
    }

    #[test]
    fn choice_applies_once_the_transaction_arrives() {
        for mode in [SyncMode::TwoWay, SyncMode::DownloadAll] {
            let conn = db::open_in_memory().unwrap();
            let mut config = Config::for_device("A".into());
            config.mode = mode;
            let files = [peer(&[("txn:t1", Some("Dining"), 5.0)])];
            assert!(!sync_with(&conn, &mut config, &files).unwrap().1);
            add_txn(&conn, "t1");
            assert!(sync_with(&conn, &mut config, &files).unwrap().1);
            assert_eq!(snapshot(&conn).unwrap(), map(&[("txn:t1", "Dining")]));
            assert_eq!(config.state.entries["txn:t1"].time, 5.0);
        }
    }

    #[test]
    fn joining_again_keeps_what_the_others_changed_since() {
        let conn = db::open_in_memory().unwrap();
        for id in ["changed", "cleared", "edited", "new"] {
            add_txn(&conn, id);
        }
        for id in ["changed", "cleared", "edited"] {
            choose(&conn, id, "Travel");
        }
        let mut config = Config::for_device("A".into());
        record_at(&conn, &mut config, 1000.0).unwrap();
        let own = SyncFile::new("A", config.state.entries.clone());

        // Stopped. Both devices change something, then this one connects again.
        choose(&conn, "edited", "Pets");
        choose(&conn, "new", "Gas");
        let changes = [
            ("txn:changed", Some("Dining"), 2000.0),
            ("txn:cleared", None, 2000.0),
            ("txn:edited", Some("Home"), 2000.0),
        ];
        let files = [own, peer(&changes)];
        let mut config = Config::for_device("A".into());
        sync_with(&conn, &mut config, &files).unwrap();
        let expected = map(&[
            ("txn:changed", "Dining"),
            ("txn:edited", "Pets"),
            ("txn:new", "Gas"),
        ]);
        assert_eq!(snapshot(&conn).unwrap(), expected);
    }

    #[test]
    fn choice_made_with_a_fast_clock_loses_to_a_later_one() {
        let conn = db::open_in_memory().unwrap();
        add_txn(&conn, "t1");
        choose(&conn, "t1", "Travel");
        let mut config = Config::for_device("A".into());
        // As if this clock showed an hour more than the server's.
        config.clock_ahead = 3600;
        let later = peer(&[("txn:t1", Some("Dining"), now_seconds() - 1800.0)]);
        sync_with(&conn, &mut config, &[later]).unwrap();
        assert_eq!(snapshot(&conn).unwrap(), map(&[("txn:t1", "Dining")]));
    }

    #[test]
    fn download_only_keeps_an_own_choice_the_others_have_not_read() {
        let conn = db::open_in_memory().unwrap();
        add_txn(&conn, "t1");
        add_txn(&conn, "t2");
        choose(&conn, "t1", "Home");
        choose(&conn, "t2", "Home");
        let mut config = Config::for_device("A".into());
        let files = [peer(&[("txn:t1", Some("Dining"), 5.0)])];
        sync_with(&conn, &mut config, &files).unwrap();
        config.mode = SyncMode::DownloadAll;
        // Only this device ever shared t2, so its later edit has nothing to give way to.
        choose(&conn, "t2", "Gas");
        sync_with(&conn, &mut config, &files).unwrap();
        let expected = map(&[("txn:t1", "Home"), ("txn:t2", "Gas")]);
        assert_eq!(snapshot(&conn).unwrap(), expected);
    }

    #[test]
    fn joining_again_in_another_mode_first_keeps_what_the_others_changed_since() {
        for first in [
            SyncMode::ChooseSource,
            SyncMode::DownloadFrom("C".into()),
            SyncMode::DownloadFrom("no file yet".into()),
            SyncMode::DownloadAll,
        ] {
            let conn = db::open_in_memory().unwrap();
            add_txn(&conn, "t1");
            choose(&conn, "t1", "Travel");
            let mut config = Config::for_device("A".into());
            record_at(&conn, &mut config, 1000.0).unwrap();
            let own = SyncFile::new("A", config.state.entries.clone());
            let files = [
                own,
                peer(&[("txn:t1", Some("Dining"), 2000.0)]),
                SyncFile::new("C", BTreeMap::new()),
            ];

            let mut config = Config::for_device("A".into());
            config.mode = first.clone();
            let _ = sync_with(&conn, &mut config, &files);
            config.mode = SyncMode::TwoWay;
            // The app reads its own file only until it has joined.
            let read = if config.database.is_none() {
                &files[..]
            } else {
                &files[1..]
            };
            sync_with(&conn, &mut config, read).unwrap();
            let expected = map(&[("txn:t1", "Dining")]);
            assert_eq!(snapshot(&conn).unwrap(), expected, "{first:?}");
        }
    }

    #[test]
    fn stale_observed_with_a_matching_entry_is_not_restamped() {
        let mut state = State {
            entries: peer(&[("txn:a", Some("Gas"), 5.0), ("txn:b", None, 5.0)]).entries,
            observed: map(&[("txn:a", "Dining"), ("txn:b", "Dining")]),
        };
        let before = state.entries.clone();
        merge(&mut state, &map(&[("txn:a", "Gas")]), &[], "ME", 100.0);
        assert_eq!(state.entries, before);
    }

    #[test]
    fn crash_after_applying_does_not_restamp_remote_values() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        set_icon(&conn, "Dining", Some("fork.knife")).unwrap();
        sync_with(&conn, &mut config, &[]).unwrap();
        let time = config.state.entries["icon:Dining"].time + 10.0;
        let files = [peer(&[("icon:Dining", Some("mug.fill"), time)])];
        let saved = std::cell::RefCell::new(None);
        super::sync_with(&conn, &mut config, &files, |c| {
            *saved.borrow_mut() = Some(c.clone());
            Ok(())
        })
        .unwrap();
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "mug.fill");
        // Restarts from the file saved before the database changed.
        let mut config = saved.into_inner().unwrap();
        let (file, _) = sync_with(&conn, &mut config, &[]).unwrap();
        assert_eq!(
            file.unwrap().entries["icon:Dining"],
            entry(Some("mug.fill"), time, "PEER")
        );
    }

    #[test]
    fn local_edit_recorded_offline_loses_to_a_later_remote_edit() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        set_icon(&conn, "Dining", Some("fork.knife")).unwrap();
        record_at(&conn, &mut config, 1000.0).unwrap();
        let files = [peer(&[("icon:Dining", Some("mug.fill"), 2000.0)])];
        sync_with(&conn, &mut config, &files).unwrap();
        assert_eq!(category_icons(&conn).unwrap()["Dining"], "mug.fill");
    }

    #[test]
    fn record_edits_saves_only_two_way_edits() {
        let dir = tempfile::tempdir().unwrap();
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        config.nextcloud = Some(NextcloudAccount {
            server: "https://cloud.example".into(),
            login_name: "me".into(),
            user_id: "me".into(),
            folder: "Finance".into(),
        });
        set_icon(&conn, "Dining", Some("fork.knife")).unwrap();
        config.mode = SyncMode::DownloadAll;
        record_edits(&conn, &mut config, dir.path()).unwrap();
        assert!(!Config::path(dir.path()).exists());
        config.mode = SyncMode::TwoWay;
        record_edits(&conn, &mut config, dir.path()).unwrap();
        let saved = Config::load(dir.path());
        assert!(saved.state.entries.contains_key("icon:Dining"));
        assert_eq!(saved.database, config.database);
    }

    #[test]
    fn device_id_stays_and_damaged_settings_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (first, problem) = Config::open(dir.path());
        assert!(problem.is_none());
        assert_eq!(Config::open(dir.path()).0.device, first.device);
        std::fs::write(Config::path(dir.path()), "{").unwrap();
        let (config, problem) = Config::open(dir.path());
        assert!(config.nextcloud.is_none());
        assert!(problem.unwrap().to_string().contains("Sync between"));
        // Left as it is until sync is set up again.
        assert_eq!(std::fs::read(Config::path(dir.path())).unwrap(), b"{");
    }

    #[test]
    fn remote_names_are_trimmed_before_lookup() {
        let conn = db::open_in_memory().unwrap();
        let id = db::add_category(&conn, "Coffee", CategoryKind::Expense).unwrap();
        let changes = [
            ("category: Coffee ".into(), Some("income".into())),
            ("rule:any|contains||||CAFE".into(), Some(" Coffee ".into())),
        ];
        apply(&conn, &changes.into()).unwrap();
        assert_eq!(db::rules(&conn).unwrap()[0].category_id, id);
    }

    #[test]
    fn edit_after_a_peer_with_a_fast_clock_still_wins() {
        let file = peer(&[("txn:a", Some("Gas"), 5000.0)]);
        let mut state = State {
            entries: file.entries.clone(),
            observed: map(&[("txn:a", "Gas")]),
        };
        let local = map(&[("txn:a", "Dining")]);
        let changes = merge(&mut state, &local, &[file], "ME", 100.0);
        assert!(changes.is_empty());
        assert_eq!(state.entries["txn:a"].value.as_deref(), Some("Dining"));
    }

    #[test]
    fn remote_choice_of_a_missing_income_keeps_kind_income() {
        let conn = db::open_in_memory().unwrap();
        let income = db::category_id(&conn, "Income").unwrap().unwrap();
        // Older versions could rename a built-in category.
        conn.execute("UPDATE categories SET name = 'Pay' WHERE id = ?1", [income])
            .unwrap();
        add_txn(&conn, "t1");
        apply(&conn, &[("txn:t1".into(), Some("Income".into()))].into()).unwrap();
        let t = db::txn(&conn, "t1").unwrap().unwrap();
        let categories = db::categories(&conn).unwrap();
        let category = categories.iter().find(|c| Some(c.id) == t.category_id);
        assert_eq!(category.unwrap().kind, CategoryKind::Income);
        assert_eq!(category.unwrap().name, "Income");
    }

    #[test]
    fn choice_moved_from_a_hold_does_not_beat_a_later_one_for_the_posted_row() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        add_txn(&conn, "hold");
        choose(&conn, "hold", "Dining");
        record_at(&conn, &mut config, 1000.0).unwrap();

        add_txn(&conn, "posted");
        post(&conn, "hold", "posted");
        // The other device got the posted row first, and its choice was changed there.
        let files = [peer(&[("txn:posted", Some("Travel"), 2000.0)])];
        let (file, _) = sync_with(&conn, &mut config, &files).unwrap();
        assert_eq!(snapshot(&conn).unwrap(), map(&[("txn:posted", "Travel")]));
        assert_eq!(
            file.unwrap().entries["txn:posted"],
            entry(Some("Travel"), 2000.0, "PEER")
        );
    }

    #[test]
    fn choice_moved_from_a_hold_is_shared() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        add_txn(&conn, "hold");
        choose(&conn, "hold", "Dining");
        record_at(&conn, &mut config, 1000.0).unwrap();
        for id in ["posted", "other"] {
            add_txn(&conn, id);
        }
        post(&conn, "hold", "posted");
        choose(&conn, "other", "Gas");
        record_at(&conn, &mut config, 3000.0).unwrap();
        let entries = &config.state.entries;
        assert_eq!(entries["txn:posted"], entry(Some("Dining"), 1000.0, "A"));
        assert_eq!(entries["txn:other"], entry(Some("Gas"), 3000.0, "A"));

        // Changing it afterwards is an edit.
        choose(&conn, "posted", "Travel");
        record_at(&conn, &mut config, 4000.0).unwrap();
        let entries = &config.state.entries;
        assert_eq!(entries["txn:posted"], entry(Some("Travel"), 4000.0, "A"));
    }

    #[test]
    fn choice_made_now_is_not_taken_for_one_moved_from_a_hold() {
        // The same category as the hold's, picked after an older choice was cleared here.
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        for id in ["hold", "t1", "posted"] {
            add_txn(&conn, id);
        }
        choose(&conn, "hold", "Dining");
        record_at(&conn, &mut config, 1000.0).unwrap();
        choose(&conn, "t1", "Gas");
        record_at(&conn, &mut config, 2000.0).unwrap();
        db::set_txn_category(&conn, "t1", None, CategorySource::None).unwrap();
        record_at(&conn, &mut config, 2500.0).unwrap();
        post(&conn, "hold", "posted");
        choose(&conn, "t1", "Dining");
        sync_with(&conn, &mut config, &[]).unwrap();
        let both = map(&[("txn:posted", "Dining"), ("txn:t1", "Dining")]);
        assert_eq!(snapshot(&conn).unwrap(), both);
        assert_eq!(config.state.entries["txn:posted"].time, 1000.0);

        // Picked again for the posted row itself, after another device's choice.
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        for id in ["hold", "posted"] {
            add_txn(&conn, id);
        }
        choose(&conn, "hold", "Dining");
        record_at(&conn, &mut config, 1000.0).unwrap();
        post(&conn, "hold", "posted");
        choose(&conn, "posted", "Dining");
        let files = [peer(&[("txn:posted", Some("Travel"), 2000.0)])];
        sync_with(&conn, &mut config, &files).unwrap();
        assert_eq!(snapshot(&conn).unwrap(), map(&[("txn:posted", "Dining")]));
    }

    #[test]
    fn holds_with_one_category_each_keep_their_own_time() {
        let conn = db::open_in_memory().unwrap();
        let mut config = Config::for_device("A".into());
        for id in ["hold1", "hold2", "posted1", "posted2"] {
            add_txn(&conn, id);
        }
        choose(&conn, "hold1", "Dining");
        record_at(&conn, &mut config, 1000.0).unwrap();
        choose(&conn, "hold2", "Dining");
        record_at(&conn, &mut config, 2000.0).unwrap();
        post(&conn, "hold1", "posted1");
        post(&conn, "hold2", "posted2");
        record_at(&conn, &mut config, 3000.0).unwrap();
        let time = |key: &str| config.state.entries[key].time;
        assert_eq!((time("txn:posted1"), time("txn:posted2")), (1000.0, 2000.0));
    }

    #[test]
    fn edits_wait_for_a_bank_sync_that_is_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = db::db_path(dir.path());
        let conn = db::open(&path).unwrap();
        add_txn(&conn, "t1");
        let choice: Changes = [("txn:t1".into(), Some("Dining".into()))].into();
        let edits: [&dyn Fn() -> Result<()>; 2] =
            [&|| set_icon(&conn, "Dining", Some("fork.knife")), &|| {
                apply(&conn, &choice)
            }];
        for edit in edits {
            let bank = db::open(&path).unwrap();
            bank.execute_batch("BEGIN IMMEDIATE; UPDATE accounts SET balance_cents = 1")
                .unwrap();
            let sync = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                bank.execute_batch("COMMIT").unwrap();
            });
            let result = edit();
            sync.join().unwrap();
            result.unwrap();
        }
    }
}
