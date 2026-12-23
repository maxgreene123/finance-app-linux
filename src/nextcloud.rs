//! Nextcloud client for category sync. The sync files live in a folder reached
//! over WebDAV. Signing in uses Login Flow v2: the person approves access in the
//! browser, and Nextcloud hands back an app password for this device.
//! https://docs.nextcloud.com/server/latest/developer_manual/client_apis/LoginFlow/
//!
//! Blocking: call from a background thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use regex::Regex;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::cloud_sync::{self, SyncFile};

/// the system keyring key for this device's app password.
pub const PASSWORD_KEY: &str = "nextcloud_app_password";

/// A Nextcloud account and the folder in it that holds the sync files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NextcloudAccount {
    /// The address the person typed, which is known to be reachable.
    pub server: String,
    pub login_name: String,
    /// The user id in WebDAV paths. It can differ from the login name, such as
    /// when signing in by email.
    pub user_id: String,
    /// Path from the top of the account's files, such as "Finance" or "Apps/Finance".
    pub folder: String,
}

impl NextcloudAccount {
    /// "cloud.example.com" for display.
    pub fn host(&self) -> String {
        Url::parse(&self.server)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
            .unwrap_or_else(|| self.server.clone())
    }
}

pub const SIGNED_OUT: &str =
    "Nextcloud no longer accepts this PC. Stop syncing, then connect Nextcloud again.";

#[derive(Clone)]
pub struct Nextcloud {
    pub account: NextcloudAccount,
    password: String,
    client: Client,
    clock_ahead: Arc<AtomicI64>,
}

/// Nextcloud names the app password after the user agent. Without a cookie
/// store, later requests aren't treated as a browser session needing a CSRF token.
fn client() -> Result<Client> {
    Ok(Client::builder()
        .user_agent("Finance (Linux)")
        .timeout(Duration::from_secs(30))
        .build()?)
}

impl Nextcloud {
    pub fn new(account: NextcloudAccount, password: String) -> Result<Self> {
        Ok(Nextcloud {
            account,
            password,
            client: client()?,
            clock_ahead: Arc::default(),
        })
    }

    /// Seconds this computer's clock is ahead of the server's, by the last `read`.
    pub fn clock_ahead(&self) -> i64 {
        self.clock_ahead.load(Ordering::SeqCst)
    }

    /// The sync files except the one of `device`; empty reads all. A missing folder is created and read as empty.
    pub fn read(&self, device: &str, create_missing: bool) -> Result<Vec<SyncFile>> {
        let mut files = Vec::new();
        for name in self.list(create_missing)? {
            if !cloud_sync::is_sync_file(&name, device) {
                continue;
            }
            let reply = self.send(self.request(Method::GET, self.file_url(&name)?))?;
            if reply.status() == StatusCode::NOT_FOUND {
                continue; // Deleted since the listing.
            }
            let body = check(reply)?.bytes()?;
            // A file that doesn't decode may still be uploading; the next sync reads it.
            if let Ok(file) = serde_json::from_slice::<SyncFile>(&body)
                && file.version == 1
                && cloud_sync::file_name(&file.device) == name
            {
                files.push(file);
            }
        }
        Ok(files)
    }

    /// Replaces this device's sync file.
    pub fn write(&self, file: &SyncFile) -> Result<()> {
        let body = serde_json::to_vec(file)?;
        let url = self.file_url(&cloud_sync::file_name(&file.device))?;
        let put = || {
            self.send(
                self.request(Method::PUT, url.clone())
                    .header("Content-Type", "application/json")
                    .body(body.clone()),
            )
        };
        let mut reply = put()?;
        if matches!(reply.status(), StatusCode::NOT_FOUND | StatusCode::CONFLICT) {
            // The folder was deleted.
            self.make_folder()?;
            reply = put()?;
        }
        check(reply)?;
        Ok(())
    }

    /// Deletes this device's app password on the server. Best effort: sync
    /// stops either way.
    pub fn revoke(&self) {
        if let Ok(url) = Url::parse(&self.account.server)
            .map_err(anyhow::Error::from)
            .and_then(|u| join(&u, &["ocs", "v2.php", "core", "apppassword"]))
        {
            let _ = self.send(self.request(Method::DELETE, url));
        }
    }

    /// The account's files: remote.php/dav/files/<user id>/<folder>/.
    fn folder_parts(&self) -> Vec<&str> {
        let mut parts = vec!["remote.php", "dav", "files", self.account.user_id.as_str()];
        parts.extend(self.account.folder.split('/').filter(|p| !p.is_empty()));
        parts
    }

    fn folder_url(&self) -> Result<Url> {
        let mut url = join(&Url::parse(&self.account.server)?, &self.folder_parts())?;
        // A trailing slash: it's a collection.
        url.path_segments_mut()
            .map_err(|_| anyhow!("bad server address"))?
            .push("");
        Ok(url)
    }

    fn file_url(&self, name: &str) -> Result<Url> {
        let mut parts = self.folder_parts();
        parts.push(name);
        join(&Url::parse(&self.account.server)?, &parts)
    }

    /// Names in the folder.
    fn list(&self, create_missing: bool) -> Result<Vec<String>> {
        let body = r#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let reply = self.send(
            self.request(Method::from_bytes(b"PROPFIND")?, self.folder_url()?)
                .header("Depth", "1")
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(body),
        )?;
        let date = reply.headers().get(reqwest::header::DATE);
        if let Some(Ok(date)) =
            date.and_then(|d| Some(DateTime::parse_from_rfc2822(d.to_str().ok()?)))
        {
            // The header has whole seconds, and the reply takes a moment.
            let ahead = (Utc::now() - date.to_utc()).num_seconds();
            let ahead = if ahead.abs() < 5 { 0 } else { ahead };
            self.clock_ahead.store(ahead, Ordering::SeqCst);
        }
        match reply.status().as_u16() {
            207 => Ok(href_names(&reply.text()?)),
            404 if create_missing => {
                self.make_folder()?;
                Ok(Vec::new())
            }
            404 => bail!("The sync folder does not exist yet."),
            code => bail!("Nextcloud returned HTTP {code}."),
        }
    }

    /// Creates the folder and any missing parents.
    fn make_folder(&self) -> Result<()> {
        let server = Url::parse(&self.account.server)?;
        let parts = self.folder_parts();
        for end in 5..=parts.len() {
            let reply = self
                .send(self.request(Method::from_bytes(b"MKCOL")?, join(&server, &parts[..end])?))?;
            // 405: it already exists.
            let code = reply.status().as_u16();
            if code != 201 && code != 405 {
                bail!("Nextcloud returned HTTP {code}.");
            }
        }
        Ok(())
    }

    /// The user id for WebDAV paths.
    fn fetch_user_id(&self) -> Result<String> {
        let mut url = join(
            &Url::parse(&self.account.server)?,
            &["ocs", "v1.php", "cloud", "user"],
        )?;
        url.set_query(Some("format=json"));
        let reply = check(
            self.send(
                self.request(Method::GET, url)
                    .header("Accept", "application/json"),
            )?,
        )?;
        #[derive(Deserialize)]
        struct User {
            id: String,
        }
        #[derive(Deserialize)]
        struct Ocs {
            data: User,
        }
        #[derive(Deserialize)]
        struct Reply {
            ocs: Ocs,
        }
        let reply: Reply = reply.json().map_err(|_| anyhow!(NOT_NEXTCLOUD))?;
        Ok(reply.ocs.data.id)
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.client
            .request(method, url)
            .basic_auth(&self.account.login_name, Some(&self.password))
            .header("OCS-APIRequest", "true")
    }

    fn send(&self, req: RequestBuilder) -> Result<Response> {
        let reply = req.send().map_err(network)?;
        if reply.status() == StatusCode::UNAUTHORIZED {
            bail!(SIGNED_OUT);
        }
        Ok(reply)
    }
}

const NOT_NEXTCLOUD: &str = "That address doesn't answer like a Nextcloud server.";

fn network(e: reqwest::Error) -> anyhow::Error {
    anyhow!("Network error: {}", reason(e))
}

/// The error with its causes, which its own text leaves out.
pub(crate) fn reason(e: reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        msg = format!("{msg}: {s}");
        source = s.source();
    }
    msg
}

fn check(reply: Response) -> Result<Response> {
    if reply.status().is_success() {
        Ok(reply)
    } else {
        bail!("Nextcloud returned HTTP {}.", reply.status().as_u16())
    }
}

/// `base` with path parts appended, each percent-encoded.
fn join(base: &Url, parts: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| anyhow!("bad server address"))?;
        segs.pop_if_empty();
        segs.extend(parts);
    }
    Ok(url)
}

/// The last path part of each href in a PROPFIND reply. The folder itself is one of them.
fn href_names(xml: &str) -> Vec<String> {
    let re = Regex::new(r"<(?:\w+:)?href>([^<]*)</(?:\w+:)?href>").expect("valid regex");
    re.captures_iter(xml)
        .filter_map(|c| c[1].split('/').rfind(|p| !p.is_empty()).map(percent_decode))
        .collect()
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A sign-in waiting for approval in the browser.
pub struct LoginFlow {
    /// The page to open in the browser.
    pub login: String,
    server: Url,
    endpoint: String,
    token: String,
}

/// Starts a sign-in. Open `login` in the browser, then call `finish_login`.
pub fn start_login(server: &Url) -> Result<LoginFlow> {
    let reply = client()?
        .post(join(server, &["index.php", "login", "v2"])?)
        .send()
        .map_err(network)?;
    #[derive(Deserialize)]
    struct Poll {
        token: String,
        endpoint: String,
    }
    #[derive(Deserialize)]
    struct Reply {
        poll: Poll,
        login: String,
    }
    if reply.status() != StatusCode::OK {
        bail!(NOT_NEXTCLOUD);
    }
    let reply: Reply = reply.json().map_err(|_| anyhow!(NOT_NEXTCLOUD))?;
    // The login page opens in the browser and the token goes to the endpoint.
    for url in [&reply.login, &reply.poll.endpoint] {
        if Url::parse(url).map_or(true, |u| u.scheme() != "https") {
            bail!(NOT_NEXTCLOUD);
        }
    }
    Ok(LoginFlow {
        login: reply.login,
        server: server.clone(),
        endpoint: reply.poll.endpoint,
        token: reply.poll.token,
    })
}

/// Waits until the person approves the sign-in, then returns the account and
/// its new app password. Nextcloud drops a sign-in after 20 minutes. Returns
/// `Ok(None)` once `cancel` is set.
pub fn finish_login(
    flow: &LoginFlow,
    folder: &str,
    cancel: &AtomicBool,
) -> Result<Option<(NextcloudAccount, String)>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        login_name: String,
        app_password: String,
    }
    let http = client()?;
    // The token, form-encoded.
    let form = Url::parse_with_params("https://x/", [("token", flow.token.as_str())])?
        .query()
        .unwrap_or_default()
        .to_string();
    let deadline = Instant::now() + Duration::from_secs(20 * 60);
    while Instant::now() < deadline {
        for _ in 0..20 {
            if cancel.load(Ordering::SeqCst) {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // 404 until approved. Network errors are retried.
        let Ok(reply) = http
            .post(&flow.endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form.clone())
            .send()
        else {
            continue;
        };
        if reply.status() != StatusCode::OK {
            continue;
        }
        let Ok(result) = reply.json::<Reply>() else {
            continue;
        };
        let mut account = NextcloudAccount {
            server: flow.server.to_string().trim_end_matches('/').to_string(),
            login_name: result.login_name.clone(),
            user_id: result.login_name,
            folder: folder_path(folder),
        };
        let server = Nextcloud::new(account.clone(), result.app_password.clone())?;
        match server.fetch_user_id() {
            Ok(id) => account.user_id = id,
            // The login name can be another one, and it would be saved for good.
            Err(e) => {
                server.revoke();
                return Err(e.context("could not get your Nextcloud user id, connect again"));
            }
        }
        return Ok(Some((account, result.app_password)));
    }
    bail!("The sign-in took too long. Try again.")
}

/// The server address as typed, such as "cloud.example.com" or a pasted page
/// address. Only HTTPS: the app password goes with every request.
pub fn server_url(text: &str) -> Result<Url> {
    let mut text = text.trim().to_string();
    if !text.contains("://") {
        text = format!("https://{text}");
    }
    let mut url = Url::parse(&text)
        .ok()
        .filter(|u| u.host_str().is_some() && u.username().is_empty() && u.password().is_none())
        .context("Enter your Nextcloud server address, such as cloud.example.com.")?;
    let path = url
        .path()
        .split('/')
        .take_while(|part| !matches!(*part, "index.php" | "apps" | "login"))
        .collect::<Vec<_>>()
        .join("/");
    url.set_path(path.trim_end_matches('/'));
    url.set_query(None);
    url.set_fragment(None);
    if url.scheme() != "https" {
        bail!("The Nextcloud server must use HTTPS.");
    }
    Ok(url)
}

/// A folder path as typed, without empty parts or outer slashes. Empty means "Finance".
pub fn folder_path(text: &str) -> String {
    let parts: Vec<&str> = text
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        "Finance".to_string()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_address_keeps_hostname_and_install_path() {
        let url =
            server_url("https://login.example.com/my%20cloud/login?redirect=/apps/files#main")
                .unwrap();
        assert_eq!(url.as_str(), "https://login.example.com/my%20cloud");
    }

    #[test]
    fn parses_server_addresses() {
        let url = |s| server_url(s).map(|u| u.to_string().trim_end_matches('/').to_string());
        assert_eq!(
            url("cloud.example.com").unwrap(),
            "https://cloud.example.com"
        );
        assert_eq!(
            url(" https://example.com/nextcloud/index.php/apps/files/ ").unwrap(),
            "https://example.com/nextcloud"
        );
        assert!(url("http://cloud.example.com").is_err());
        assert!(url("").is_err());
    }

    #[test]
    fn cleans_folder_paths() {
        assert_eq!(folder_path(""), "Finance");
        assert_eq!(folder_path(" /Apps// Finance /"), "Apps/Finance");
    }

    #[test]
    fn builds_webdav_urls() {
        let nc = Nextcloud::new(
            NextcloudAccount {
                server: "https://example.com/nc".into(),
                login_name: "me@example.com".into(),
                user_id: "me user".into(),
                folder: "Apps/Fin ance".into(),
            },
            "pw".into(),
        )
        .unwrap();
        assert_eq!(
            nc.folder_url().unwrap().as_str(),
            "https://example.com/nc/remote.php/dav/files/me%20user/Apps/Fin%20ance/"
        );
        assert_eq!(
            nc.file_url("finance-sync-A.json").unwrap().as_str(),
            "https://example.com/nc/remote.php/dav/files/me%20user/Apps/Fin%20ance/finance-sync-A.json"
        );
    }

    #[test]
    fn reads_propfind_names() {
        let xml = r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">
            <d:response><d:href>/remote.php/dav/files/me/Finance/</d:href></d:response>
            <d:response><d:href>/remote.php/dav/files/me/Finance/finance-sync-A%2DB.json</d:href></d:response>
            </d:multistatus>"#;
        assert_eq!(href_names(xml), ["Finance", "finance-sync-A-B.json"]);
    }

    /// A WebDAV server with Nextcloud's replies, for one account "me" with
    /// password "pw". Approves every sign-in, and fails the first request for the
    /// user id. Serves until the test ends.
    fn fake_server() -> String {
        use std::collections::BTreeMap;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            // Path → file contents; folders are None.
            let mut files: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
            let auth = format!("Basic {}", {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.encode("me:pw")
            });
            // The app password was deleted, and requests for the user id so far.
            let (mut revoked, mut asked) = (false, 0);
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut parts = line.split_whitespace();
                let (method, path) = (parts.next().unwrap().to_string(), parts.next().unwrap());
                let path = percent_decode(path).trim_end_matches('/').to_string();
                let (mut length, mut authorized) = (0, false);
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    let (name, value) = h.split_once(": ").unwrap();
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.parse().unwrap(),
                        "authorization" => authorized = value == auth,
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let parent = path.rsplit_once('/').map(|(p, _)| p.to_string());
                let parent_ok = |files: &BTreeMap<String, Option<Vec<u8>>>| {
                    parent.as_deref() == Some("/remote.php/dav/files/me")
                        || parent.as_ref().is_some_and(|p| files.get(p) == Some(&None))
                };
                let (status, reply): (u16, Vec<u8>) = if path == "/login/poll" {
                    revoked = false;
                    (200, br#"{"loginName":"me","appPassword":"pw"}"#.to_vec())
                } else if !authorized || revoked {
                    (401, Vec::new())
                } else {
                    match method.as_str() {
                        "GET" if path == "/ocs/v1.php/cloud/user?format=json" => {
                            asked += 1;
                            match asked {
                                1 => (503, Vec::new()),
                                _ => (200, br#"{"ocs":{"data":{"id":"my-id"}}}"#.to_vec()),
                            }
                        }
                        "MKCOL" if files.contains_key(&path) => (405, Vec::new()),
                        "MKCOL" if parent_ok(&files) => {
                            files.insert(path, None);
                            (201, Vec::new())
                        }
                        "MKCOL" => (409, Vec::new()),
                        "PUT" if parent_ok(&files) => {
                            files.insert(path, Some(body));
                            (201, Vec::new())
                        }
                        "PUT" => (409, Vec::new()),
                        "GET" => match files.get(&path) {
                            Some(Some(data)) => (200, data.clone()),
                            _ => (404, Vec::new()),
                        },
                        "PROPFIND" if files.get(&path) == Some(&None) => {
                            let mut xml = format!("<d:multistatus><d:href>{path}/</d:href>");
                            for name in files.keys().filter(|k| parent_of(k) == path) {
                                xml += &format!("<d:href>{}</d:href>", name.replace('-', "%2D"));
                            }
                            (207, (xml + "</d:multistatus>").into_bytes())
                        }
                        "PROPFIND" => (404, Vec::new()),
                        "DELETE" => {
                            revoked = true;
                            (200, Vec::new())
                        }
                        _ => (400, Vec::new()),
                    }
                };
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&reply);
            }
        });
        fn parent_of(path: &str) -> &str {
            path.rsplit_once('/').map_or("", |(p, _)| p)
        }
        format!("http://{addr}")
    }

    fn account(server: &str) -> NextcloudAccount {
        NextcloudAccount {
            server: server.into(),
            login_name: "me".into(),
            user_id: "me".into(),
            folder: "Apps/Finance".into(),
        }
    }

    #[test]
    fn syncs_files_through_webdav() {
        use crate::cloud_sync::Entry;

        let server = fake_server();
        let mac = Nextcloud::new(account(&server), "pw".into()).unwrap();
        let pc = Nextcloud::new(account(&server), "pw".into()).unwrap();
        // The folder doesn't exist yet: reading creates it, with its parent.
        assert!(pc.read("PC", false).is_err());
        assert!(pc.read("PC", true).unwrap().is_empty());
        let entry = Entry {
            value: Some("Dining".into()),
            time: 1.5,
            device: "MAC".into(),
        };
        mac.write(&SyncFile::new(
            "MAC",
            [("txn:x".to_string(), entry.clone())].into(),
        ))
        .unwrap();
        pc.write(&SyncFile::new("PC", Default::default())).unwrap();
        // Each device reads only the others' files.
        let files = pc.read("PC", true).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].device, "MAC");
        assert_eq!(files[0].entries["txn:x"], entry);
        assert_eq!(mac.read("MAC", false).unwrap()[0].device, "PC");

        let wrong = Nextcloud::new(account(&server), "nope".into()).unwrap();
        assert_eq!(wrong.read("PC", false).unwrap_err().to_string(), SIGNED_OUT);
    }

    #[test]
    fn sign_in_fails_without_the_user_id() {
        let server = fake_server();
        let flow = LoginFlow {
            login: String::new(),
            server: Url::parse(&server).unwrap(),
            endpoint: format!("{server}/login/poll"),
            token: "t".into(),
        };
        let finish = || finish_login(&flow, "", &AtomicBool::new(false));
        let e = finish().unwrap_err();
        assert!(format!("{e:#}").contains("HTTP 503"), "{e:#}");
        // The new app password isn't left behind.
        let unused = Nextcloud::new(account(&server), "pw".into()).unwrap();
        assert_eq!(unused.read("PC", true).unwrap_err().to_string(), SIGNED_OUT);

        let (account, _) = finish().unwrap().unwrap();
        assert_eq!(account.user_id, "my-id");
    }
}
