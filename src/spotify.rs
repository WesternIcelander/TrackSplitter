//! Spotify Web API app credentials.
//!
//! Read from `<cache>/spotify-app-token.json`:
//!
//! ```json
//! { "clientId": "", "clientSecret": "" }
//! ```
//!
//! The file is created with empty values if it doesn't exist, so it can be
//! filled in. Spotify lookups are enabled only when both values are set.
//!
//! Alternatively, both can be given in the environment variables
//! `TRACKSPLITTER_SPOTIFY_CLIENT_ID` and `TRACKSPLITTER_SPOTIFY_CLIENT_SECRET`.
//! When both are set they're used instead of the file, which is then neither
//! read nor created.
//!
//! [`Client`] uses the app-only ("client credentials") login, so no user
//! sign-in is needed.

use crate::cache::{AlbumInfo, TrackInfo};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const FILE_NAME: &str = "spotify-app-token.json";

/// Environment variables that supply the credentials instead of the file.
pub const ID_VAR: &str = "TRACKSPLITTER_SPOTIFY_CLIENT_ID";
pub const SECRET_VAR: &str = "TRACKSPLITTER_SPOTIFY_CLIENT_SECRET";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
}

pub enum Status {
    /// The file didn't exist and an empty one was created.
    Created(PathBuf),
    /// The file exists but clientId or clientSecret is empty.
    Empty(PathBuf),
    Ready(Credentials),
}

impl Credentials {
    pub fn is_complete(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }
}

/// Load the credentials: from the environment variables if both are set,
/// otherwise from the file, creating an empty template if there is none.
pub fn load_or_create(cache_dir: &Path) -> Result<Status, String> {
    load_with_env(cache_dir, |k| std::env::var(k).ok())
}

fn load_with_env(cache_dir: &Path, get: impl Fn(&str) -> Option<String>) -> Result<Status, String> {
    let set = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    match (set(ID_VAR), set(SECRET_VAR)) {
        (Some(client_id), Some(client_secret)) => return Ok(Status::Ready(Credentials { client_id, client_secret })),
        (Some(_), None) | (None, Some(_)) => {
            return Err(format!(
                "only one of {ID_VAR} and {SECRET_VAR} is set; set both to use them, or neither to use {}",
                cache_dir.join(FILE_NAME).display()
            ));
        }
        (None, None) => {}
    }
    let path = cache_dir.join(FILE_NAME);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let creds: Credentials = serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
            Ok(if creds.is_complete() { Status::Ready(creds) } else { Status::Empty(path) })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_template(&path)?;
            Ok(Status::Created(path))
        }
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn create_template(path: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("cannot create {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    // create_new: never overwrite a file that appeared in the meantime.
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        // It will hold a secret: readable by the owner only.
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(err(e)),
    };
    let mut json = serde_json::to_vec_pretty(&Credentials::default()).map_err(|e| e.to_string())?;
    json.push(b'\n');
    file.write_all(&json).map_err(err)
}

/// A track from Spotify search results.
#[derive(Debug, Clone)]
pub struct Hit {
    pub name: String,
    pub artists: Vec<String>,
    pub album_id: String,
    pub album_name: String,
    pub album_artists: Vec<String>,
    pub isrc: Option<String>,
    /// Album cover URLs with their widths, largest first.
    pub images: Vec<(String, u32)>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub release_date: Option<String>,
}

pub struct Client {
    agent: ureq::Agent,
    creds: Credentials,
    token: Option<(String, Instant)>,
    /// Shared with other TrackSplitter processes using the same cache: when
    /// the last request was made, and any long rate limit.
    limit_file: PathBuf,
    /// Where each request is logged (`REQUEST_LOG`).
    request_log: PathBuf,
    /// A mock server to send requests to instead, in tests.
    redirect: Option<String>,
    /// Unix time until which Spotify has asked this app to stop.
    blocked_until: Option<u64>,
    /// The reason Spotify gave for it.
    block_reason: Option<String>,
    /// This process's last request, for pacing if the file can't be used.
    last_request: Option<Instant>,
    /// Least time between requests.
    interval: Duration,
}

/// Longest wait honoured when Spotify asks the client to slow down. A longer
/// one stops Spotify lookups until it's over, in this run and later ones.
const MAX_RETRY_AFTER: u64 = 30;
/// Default least time between requests, in milliseconds, to stay well
/// under Spotify's rate limit.
pub const DEFAULT_INTERVAL_MS: u64 = 1000;
/// In the cache directory: when the last Spotify request was made (by any
/// TrackSplitter process using that cache), and until when Spotify has asked
/// for no more requests.
pub const LIMIT_FILE: &str = "spotify-rate-limit.json";
/// Every request made to Spotify, one JSON object per line, for working out
/// its limits after the fact.
pub const REQUEST_LOG: &str = "spotify-requests.log";
/// How long entries are kept in the request log (48 hours).
const LOG_KEEP_SECS: u64 = 48 * 3600;

/// What happened to one request, for the request log.
#[derive(Default)]
struct Logged {
    /// When the request was sent, in Unix milliseconds.
    sent: u64,
    status: Option<u16>,
    retry_after: Option<u64>,
    reason: Option<String>,
    error: Option<String>,
}

/// "search track", "albums", "albums/tracks": the endpoint, without IDs.
fn endpoint_name(url: &str, query: &[(&str, &str)]) -> String {
    let path = url.trim_start_matches("https://api.spotify.com/v1/");
    let mut parts = path.split('/').enumerate().filter(|(i, _)| i % 2 == 0).map(|(_, p)| p).collect::<Vec<_>>().join("/");
    if let Some((_, kind)) = query.iter().find(|(k, _)| *k == "type") {
        parts = format!("{parts} {kind}");
    }
    parts
}

/// Drop entries older than `LOG_KEEP_SECS`. Only the first line is read
/// unless it's old enough to go.
fn trim_log(path: &Path) {
    let cutoff = unix_ms().saturating_sub(LOG_KEEP_SECS * 1000);
    let recent = |l: &str| serde_json::from_str::<Value>(l).ok().and_then(|v| v["ms"].as_u64()).is_some_and(|ms| ms >= cutoff);
    let Ok(f) = std::fs::File::open(path) else { return };
    let mut first = String::new();
    if std::io::BufRead::read_line(&mut std::io::BufReader::new(f), &mut first).is_err() || recent(first.trim_end()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let kept: String = text.lines().filter(|l| recent(l)).map(|l| format!("{l}\n")).collect();
    let tmp = path.with_extension("log.tmp");
    if std::fs::write(&tmp, kept).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Shared {
    /// Unix time until which Spotify has asked for no more requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<u64>,
    /// Unix time in milliseconds of the last request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_request_ms: Option<u64>,
    /// The `reason` Spotify gave with that long rate limit, if any
    /// ("QUOTA_EXCEEDED").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

fn unix_now() -> u64 {
    unix_ms() / 1000
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Read and update the shared file while holding an exclusive lock on it, so
/// processes take turns.
fn with_shared<R>(path: &Path, f: impl FnOnce(&mut Shared) -> R) -> std::io::Result<R> {
    use std::io::{Read, Seek};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    file.lock()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut shared: Shared = serde_json::from_str(&text).unwrap_or_default();
    let result = f(&mut shared);
    let bytes = serde_json::to_vec(&shared).map_err(std::io::Error::other)?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(&bytes)?;
    // The lock is released when the file is closed.
    Ok(result)
}

impl Client {
    pub fn new(agent: ureq::Agent, creds: Credentials, cache_dir: &Path) -> Self {
        let limit_file = cache_dir.join(LIMIT_FILE);
        let request_log = cache_dir.join(REQUEST_LOG);
        trim_log(&request_log);
        let (blocked_until, block_reason) = with_shared(&limit_file, |s| (s.until, s.reason.clone()))
            .ok()
            .filter(|(until, _)| until.is_some_and(|t| t > unix_now()))
            .unwrap_or_default();
        Client {
            agent,
            creds,
            token: None,
            limit_file,
            request_log,
            redirect: None,
            blocked_until,
            block_reason,
            last_request: None,
            interval: Duration::from_millis(DEFAULT_INTERVAL_MS),
        }
    }

    pub fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    /// Unix time until which Spotify has asked this app to stop sending
    /// requests, if that's still in the future.
    pub fn blocked_until(&self) -> Option<u64> {
        self.blocked_until.filter(|&t| t > unix_now())
    }

    /// The reason Spotify gave for the current long rate limit, if any.
    pub fn block_reason(&self) -> Option<&str> {
        self.blocked_until().and(self.block_reason.as_deref())
    }

    fn block(&mut self, secs: u64, reason: Option<String>) {
        let until = unix_now() + secs;
        self.blocked_until = Some(until);
        self.block_reason = reason.clone();
        if let Err(e) = with_shared(&self.limit_file, |s| {
            s.until = Some(until);
            s.reason = reason;
        }) {
            err!("warning: cannot write {}: {e}", self.limit_file.display());
        }
    }

    /// Wait until `interval` has passed since the last request made by any
    /// process sharing the cache, and record this one. Picks up a long rate
    /// limit another process ran into.
    fn pace(&mut self) {
        let interval = self.interval.as_millis() as u64;
        let shared = with_shared(&self.limit_file, |s| {
            if let Some(until) = s.until.filter(|&t| t > unix_now()) {
                return Some((until, s.reason.clone()));
            }
            let next = s.last_request_ms.map_or(0, |t| t + interval);
            let now = unix_ms();
            if next > now {
                // Bounded, in case the recorded time is in the future.
                std::thread::sleep(Duration::from_millis((next - now).min(interval)));
            }
            s.last_request_ms = Some(unix_ms());
            None
        });
        match shared {
            Ok(Some((until, reason))) => {
                self.blocked_until = Some(until);
                self.block_reason = reason;
            }
            Ok(None) => {}
            Err(_) => {
                // The file can't be used: pace this process alone.
                if let Some(wait) = self.last_request.map(|t| self.interval.saturating_sub(t.elapsed())) {
                    std::thread::sleep(wait);
                }
            }
        }
        self.last_request = Some(Instant::now());
    }

    /// Append a request to the request log. Failures are ignored: the log is
    /// only for diagnosis.
    #[cfg(test)]
    pub fn redirect_to(&mut self, base: &str) {
        self.redirect = Some(base.to_string());
    }

    fn log_request(&self, endpoint: &str, r: &Logged) {
        let ms = if r.sent > 0 { r.sent } else { unix_ms() };
        let mut entry = serde_json::json!({
            "time": crate::utc_timestamp(ms),
            "ms": ms,
            "pid": std::process::id(),
            "endpoint": endpoint,
        });
        for (k, v) in [
            ("status", r.status.map(Value::from)),
            ("retryAfter", r.retry_after.map(Value::from)),
            ("reason", r.reason.clone().map(Value::from)),
            ("error", r.error.clone().map(Value::from)),
        ] {
            if let Some(v) = v {
                entry[k] = v;
            }
        }
        // One write per line, in append mode, so processes sharing the log
        // don't interleave their lines.
        let line = format!("{entry}\n");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.request_log) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn token(&mut self) -> Result<String, String> {
        if let Some((t, expires)) = &self.token {
            if Instant::now() < *expires {
                return Ok(t.clone());
            }
        }
        let basic = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            self.creds.client_id.trim(),
            self.creds.client_secret.trim()
        ));
        let sent = unix_ms();
        let resp = self
            .agent
            .post(crate::lookup::redirected(self.redirect.as_deref(), "https://accounts.spotify.com/api/token"))
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", &format!("Basic {basic}"))
            .send_form([("grant_type", "client_credentials")]);
        let mut resp = match resp {
            Ok(r) => r,
            Err(e) => {
                self.log_request("token", &Logged { sent, error: Some(e.to_string()), ..Logged::default() });
                return Err(format!("Spotify login failed: {e}"));
            }
        };
        let status = resp.status().as_u16();
        self.log_request("token", &Logged { sent, status: Some(status), ..Logged::default() });
        let v: Value = resp.body_mut().read_json().map_err(|e| format!("Spotify login failed: {e}"))?;
        let Some(token) = v["access_token"].as_str() else {
            let why = v["error_description"].as_str().or(v["error"].as_str()).unwrap_or("no token");
            return Err(format!(
                "Spotify login failed ({status}: {why}); check {FILE_NAME}"
            ));
        };
        // Renew a minute early.
        let ttl = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(60);
        self.token = Some((token.to_string(), Instant::now() + Duration::from_secs(ttl)));
        Ok(token.to_string())
    }

    /// GET a Web API endpoint. Retries once after a rate limit (429) or an
    /// expired token (401).
    fn get(&mut self, url: &str, query: &[(&str, &str)], lang: Option<&str>) -> Result<Value, String> {
        for attempt in 0..2 {
            if self.blocked_until().is_none() {
                self.pace();
            }
            if let Some(until) = self.blocked_until() {
                return Err(format!(
                    "rate limited for another {}{}",
                    wait_text(until - unix_now()),
                    reason_text(self.block_reason.as_deref())
                ));
            }
            let token = self.token()?;
            let endpoint = endpoint_name(url, query);
            let mut req = self
                .agent
                .get(crate::lookup::redirected(self.redirect.as_deref(), url))
                .config()
                .http_status_as_error(false)
                .build()
                .header("Authorization", &format!("Bearer {token}"));
            if let Some(lang) = lang {
                req = req.header("Accept-Language", lang);
            }
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            let sent = unix_ms();
            let mut resp = match req.call() {
                Ok(r) => r,
                Err(e) => {
                    self.log_request(&endpoint, &Logged { sent, error: Some(e.to_string()), ..Logged::default() });
                    return Err(e.to_string());
                }
            };
            let status = resp.status().as_u16();
            if status == 200 {
                self.log_request(&endpoint, &Logged { sent, status: Some(status), ..Logged::default() });
                return resp.body_mut().read_json::<Value>().map_err(|e| e.to_string());
            }
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            // Since July 2026 a used-up quota says so in the body:
            // {"error": {"reason": "QUOTA_EXCEEDED", ...}}.
            let reason = resp
                .body_mut()
                .read_json::<Value>()
                .ok()
                .and_then(|v| v["error"]["reason"].as_str().map(str::to_string))
                .filter(|r| !r.is_empty());
            self.log_request(
                &endpoint,
                &Logged { sent, status: Some(status), retry_after, reason: reason.clone(), ..Logged::default() },
            );
            match status {
                401 if attempt == 0 => self.token = None,
                429 if attempt == 0 => {
                    let wait = retry_after.unwrap_or(5);
                    if wait > MAX_RETRY_AFTER {
                        let text = reason_text(reason.as_deref());
                        self.block(wait, reason);
                        return Err(format!("rate limited for {}{text}", wait_text(wait)));
                    }
                    std::thread::sleep(Duration::from_secs(wait));
                }
                code => return Err(format!("http status: {code}")),
            }
        }
        Err("request failed after retrying".into())
    }

    /// Names of the artists Spotify finds for `query` (up to 10), with names
    /// given in `lang`.
    pub fn search_artists(&mut self, query: &str, lang: Option<&str>) -> Result<Vec<String>, String> {
        let v = self.get(
            "https://api.spotify.com/v1/search",
            &[("q", query), ("type", "artist"), ("limit", "10")],
            lang,
        )?;
        Ok(items(&v["artists"]["items"]).map(|a| s(&a["name"])).filter(|n| !n.is_empty()).collect())
    }

    pub fn search(&mut self, query: &str, lang: Option<&str>) -> Result<Vec<Hit>, String> {
        let v = self.get(
            "https://api.spotify.com/v1/search",
            &[("q", query), ("type", "track"), ("limit", "10")],
            lang,
        )?;
        Ok(items(&v["tracks"]["items"])
            .filter_map(|t| {
                let a = &t["album"];
                Some(Hit {
                    name: s(&t["name"]),
                    artists: names(&t["artists"]),
                    album_id: a["id"].as_str()?.to_string(),
                    album_name: s(&a["name"]),
                    album_artists: names(&a["artists"]),
                    isrc: Some(s(&t["external_ids"]["isrc"])).filter(|i| !i.is_empty()),
                    images: images(&a["images"]),
                    track_number: t["track_number"].as_u64().filter(|&n| n > 0).map(|n| n as u32),
                    disc_number: t["disc_number"].as_u64().filter(|&n| n > 0).map(|n| n as u32),
                    release_date: Some(s(&a["release_date"])).filter(|d| !d.is_empty()),
                })
            })
            .collect())
    }

    /// Album metadata and full track list. `key`, `source`, `discs`,
    /// `fingerprint` and `fetched_at` are left for the caller to fill in.
    pub fn album(&mut self, id: &str, lang: Option<&str>) -> Result<AlbumInfo, String> {
        let a = self.get(&format!("https://api.spotify.com/v1/albums/{id}"), &[], lang)?;
        let mut tracks: Vec<TrackInfo> = items(&a["tracks"]["items"]).filter_map(track).collect();
        let total = a["total_tracks"].as_u64().unwrap_or(0) as usize;
        while tracks.len() < total {
            let offset = tracks.len().to_string();
            let page = self.get(
                &format!("https://api.spotify.com/v1/albums/{id}/tracks"),
                &[("limit", "50"), ("offset", &offset)],
                lang,
            )?;
            let before = tracks.len();
            tracks.extend(items(&page["items"]).filter_map(track));
            if tracks.len() == before {
                break;
            }
        }
        let copyrights: Vec<&Value> = items(&a["copyrights"]).collect();
        let copyright = copyrights
            .iter()
            .find(|c| c["type"] == "P")
            .or(copyrights.first())
            .map(|c| s(&c["text"]))
            .filter(|c| !c.is_empty());
        let mut album = crate::lookup::empty_album();
        album.id = id.to_string();
        album.url = Some(format!("https://open.spotify.com/album/{id}"));
        album.title = s(&a["name"]);
        album.artist = names(&a["artists"]).join(", ");
        album.release_date = Some(s(&a["release_date"])).filter(|d| !d.is_empty());
        album.genre = items(&a["genres"]).next().map(s);
        album.copyright = copyright;
        album.label = Some(s(&a["label"])).filter(|l| !l.is_empty());
        album.barcode = Some(s(&a["external_ids"]["upc"])).filter(|u| !u.is_empty());
        album.tracks = tracks;
        Ok(album)
    }
}

fn track(t: &Value) -> Option<TrackInfo> {
    Some(TrackInfo {
        disc: t["disc_number"].as_u64().filter(|&n| n > 0).unwrap_or(1) as u32,
        number: t["track_number"].as_u64().filter(|&n| n > 0)? as u32,
        title: s(&t["name"]),
        artist: Some(names(&t["artists"]).join(", ")).filter(|a| !a.is_empty()),
        artists: names(&t["artists"]),
        isrc: None,
        duration_ms: t["duration_ms"].as_u64(),
    })
}

/// "12 h 13 min", "45 s"
/// " (quota exceeded)" for Spotify's 429 `reason`, or "" without one.
pub fn reason_text(reason: Option<&str>) -> String {
    match reason {
        None => String::new(),
        Some("QUOTA_EXCEEDED") => " (quota exceeded)".into(),
        Some(r) => format!(" ({r})"),
    }
}

pub fn wait_text(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs.div_ceil(60)),
        _ => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().trim().to_string()
}

fn names(v: &Value) -> Vec<String> {
    items(v).map(|a| s(&a["name"])).filter(|n| !n.is_empty()).collect()
}

fn images(v: &Value) -> Vec<(String, u32)> {
    let mut imgs: Vec<(String, u32)> = items(v)
        .filter_map(|i| Some((i["url"].as_str()?.to_string(), i["width"].as_u64().unwrap_or(0) as u32)))
        .collect();
    imgs.sort_by_key(|i| std::cmp::Reverse(i.1));
    imgs
}

/// Languages to request names in, most likely first: the system language,
/// then English, then Spotify's default. Spotify returns localized names
/// (e.g. "Sharou" in English, "しゃろう" in Japanese), and the player reports
/// names in the language of its own interface.
pub fn languages() -> Vec<Option<String>> {
    let system = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .and_then(|v| {
            let lang = v.split(['_', '.', '@', '-']).next()?.to_lowercase();
            (lang.len() == 2 || lang.len() == 3).then_some(lang)
        });
    let mut langs = Vec::new();
    if let Some(lang) = system.filter(|l| l != "en") {
        langs.push(Some(lang));
    }
    langs.push(Some("en".to_string()));
    langs.push(None);
    langs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(dir: &Path, interval_ms: u64) -> Client {
        let creds = Credentials { client_id: String::new(), client_secret: String::new() };
        let mut c = Client::new(ureq::Agent::new_with_defaults(), creds, dir);
        c.set_interval(Duration::from_millis(interval_ms));
        c
    }

    #[test]
    fn names_endpoints_without_ids() {
        assert_eq!(endpoint_name("https://api.spotify.com/v1/search", &[("q", "x"), ("type", "artist")]), "search artist");
        assert_eq!(endpoint_name("https://api.spotify.com/v1/albums/abc123", &[]), "albums");
        assert_eq!(endpoint_name("https://api.spotify.com/v1/albums/abc123/tracks", &[("limit", "50")]), "albums/tracks");
    }

    #[test]
    fn logs_each_request_on_its_own_line() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-reqlog-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = client(&dir, 0);
        c.log_request("search track", &Logged { status: Some(200), ..Logged::default() });
        c.log_request(
            "albums",
            &Logged { status: Some(429), retry_after: Some(44_000), reason: Some("QUOTA_EXCEEDED".into()), ..Logged::default() },
        );
        let text = std::fs::read_to_string(dir.join(REQUEST_LOG)).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["endpoint"], "search track");
        assert_eq!(lines[0]["status"], 200);
        assert!(lines[0].get("retryAfter").is_none());
        assert_eq!(lines[1]["retryAfter"], 44_000);
        assert_eq!(lines[1]["reason"], "QUOTA_EXCEEDED");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trims_log_entries_older_than_48_hours() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-logtrim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(REQUEST_LOG);
        let now = unix_ms();
        let old = now - 49 * 3600 * 1000;
        let recent = now - 47 * 3600 * 1000;
        std::fs::write(&path, format!("{{\"ms\":{old}}}\n{{\"ms\":{recent}}}\n{{\"ms\":{now}}}\n")).unwrap();
        trim_log(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{{\"ms\":{recent}}}\n{{\"ms\":{now}}}\n"));
        trim_log(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2, "nothing more to drop");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn describes_rate_limit_reasons() {
        assert_eq!(reason_text(Some("QUOTA_EXCEEDED")), " (quota exceeded)");
        assert_eq!(reason_text(Some("SOMETHING_ELSE")), " (SOMETHING_ELSE)");
        assert_eq!(reason_text(None), "");
    }

    #[test]
    fn a_saved_rate_limit_keeps_its_reason() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-reason-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        client(&dir, 0).block(3600, Some("QUOTA_EXCEEDED".into()));
        let c = client(&dir, 0);
        assert!(c.blocked_until().is_some());
        assert_eq!(c.block_reason(), Some("QUOTA_EXCEEDED"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn processes_sharing_a_cache_take_turns() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-pace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let start = Instant::now();
        // Separate clients, each with its own handle on the file, like
        // separate processes.
        let threads: Vec<_> = (0..3)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let mut c = client(&dir, 100);
                    (0..3)
                        .map(|_| {
                            c.pace();
                            start.elapsed()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut times: Vec<Duration> = threads.into_iter().flat_map(|t| t.join().unwrap()).collect();
        times.sort();
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= Duration::from_millis(95), "requests too close: {times:?}");
        }
        assert!(start.elapsed() >= Duration::from_millis(800), "9 requests, 100 ms apart");

        // A long rate limit hit by one process is seen by the others.
        client(&dir, 100).block(3600, None);
        assert!(client(&dir, 100).blocked_until().is_some(), "read at start");
        let mut late = client(&dir, 100);
        late.blocked_until = None;
        late.pace();
        assert!(late.blocked_until().is_some(), "picked up while running");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn env_vars_take_precedence_over_the_file() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-spenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let both = |k: &str| match k {
            ID_VAR => Some("id1".to_string()),
            SECRET_VAR => Some("secret1".to_string()),
            _ => None,
        };
        assert!(matches!(load_with_env(&dir, both).unwrap(), Status::Ready(c) if c.client_id == "id1"));
        assert!(!dir.join(FILE_NAME).exists(), "no template file when the variables are set");

        let one = |k: &str| (k == ID_VAR).then(|| "id1".to_string());
        assert!(load_with_env(&dir, one).err().is_some_and(|e| e.contains(SECRET_VAR)));

        let none = |_: &str| None;
        assert!(matches!(load_with_env(&dir, none).unwrap(), Status::Created(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn languages_put_english_and_default_last() {
        let langs = languages();
        assert_eq!(langs.last(), Some(&None));
        assert!(langs.contains(&Some("en".to_string())));
        let mut unique = langs.clone();
        unique.dedup();
        assert_eq!(unique.len(), langs.len(), "no duplicates: {langs:?}");
    }

    #[test]
    fn creates_template_then_reads_it() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-spotify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(load_or_create(&dir).unwrap(), Status::Created(_)));
        let text = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({ "clientId": "", "clientSecret": "" })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(FILE_NAME)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(matches!(load_or_create(&dir).unwrap(), Status::Empty(_)));
        std::fs::write(dir.join(FILE_NAME), r#"{"clientId":"a","clientSecret":"b"}"#).unwrap();
        assert!(matches!(load_or_create(&dir).unwrap(), Status::Ready(c) if c.client_id == "a"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
