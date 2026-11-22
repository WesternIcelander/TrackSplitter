//! On-disk cache of album lookups, shared by all recordings.
//!
//! Layout (under `$TRACKSPLITTER_DIR` if set, else `~/.cache/tracksplitter`,
//! or `%USERPROFILE%\.cache\tracksplitter` on Windows):
//!
//! ```text
//! albums/<source>-<id>.json   full album metadata, including every track
//! artwork/<source>-<id>.jpg   full-size cover
//! lookups/<checksum>.json     recorded artwork checksum -> album key (or a miss)
//! scaled/<checksum>-<max>.jpg artwork scaled down for embedding (see artwork.rs)
//! ```

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// How long a failed lookup is remembered before searching again.
pub const MISS_TTL_SECS: u64 = 30 * 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumInfo {
    /// Cache key, e.g. "itunes-1465490842".
    pub key: String,
    /// Where the data came from: "iTunes", "Deezer" or "MusicBrainz".
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copyright: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    pub discs: Vec<DiscInfo>,
    pub tracks: Vec<TrackInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork: Option<ArtworkInfo>,
    /// 16x16 RGB thumbnail of the cover (hex), used to verify recorded artwork offline.
    pub fingerprint: String,
    /// Normalized "artist|album" names this album has been found under.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Identified by names alone, with no cover to compare; worth checking.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub name_only: bool,
    /// Unix time of the online lookup.
    pub fetched_at: u64,
    /// Unix time missing ISRCs were last looked for on Deezer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrcs_checked_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscInfo {
    pub number: u32,
    pub track_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackInfo {
    pub disc: u32,
    pub number: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// Each of the track's artists, when the source lists them separately
    /// (Spotify, MusicBrainz).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtworkInfo {
    /// File name inside the cache's `artwork/` directory.
    pub file: String,
    pub width: u32,
    pub height: u32,
}

/// A track found by artist and title (without an album), from a search's own
/// results: no album details are fetched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackMatch {
    /// "iTunes", "Deezer" or "Spotify".
    pub source: String,
    pub album_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_url: Option<String>,
    pub album: String,
    pub album_artist: String,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// The cover on the service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artwork_url: Option<String>,
}

/// The result of searching for a track by artist and title.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackSearch {
    /// What was searched for (for people reading the cache).
    pub query: String,
    pub matches: Vec<TrackMatch>,
    pub checked_at: u64,
    /// Whether Spotify was asked.
    #[serde(default)]
    pub spotify: bool,
}

impl TrackSearch {
    /// Recent enough to use. Finding nothing without Spotify is searched
    /// again once Spotify is available.
    pub fn is_fresh(&self, spotify_enabled: bool) -> bool {
        now().saturating_sub(self.checked_at) < MISS_TTL_SECS
            && (!self.matches.is_empty() || self.spotify || !spotify_enabled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LookupRecord {
    /// Album key, or None when nothing matched.
    pub album: Option<String>,
    /// What was searched for (for people reading the cache).
    pub query: String,
    pub checked_at: u64,
    /// Whether Spotify was part of the search.
    #[serde(default)]
    pub spotify: bool,
}

impl LookupRecord {
    /// A recent miss that is still worth trusting. A miss recorded without
    /// Spotify is retried once Spotify credentials are available.
    pub fn is_fresh_miss(&self, spotify_enabled: bool) -> bool {
        self.album.is_none()
            && now().saturating_sub(self.checked_at) < MISS_TTL_SECS
            && (self.spotify || !spotify_enabled)
    }
}

impl AlbumInfo {
    pub fn disc_count(&self) -> u32 {
        self.discs.len().max(1) as u32
    }

    /// Number of tracks on the given disc.
    pub fn track_count(&self, disc: u32) -> Option<u32> {
        self.discs
            .iter()
            .find(|d| d.number == disc)
            .map(|d| d.track_count)
            .filter(|&n| n > 0)
    }

    /// Find a track by title. When several tracks share a title, the one whose
    /// length is closest to `duration_secs` wins.
    pub fn find_track(&self, title: &str, duration_secs: Option<f64>) -> Option<&TrackInfo> {
        let rules: [fn(&str) -> String; 3] = [
            |s| normalize_title(s),
            |s| normalize_title(&strip_brackets(s)),
            // "Song - Remastered 2011" -> "Song"
            |s| normalize_title(&strip_brackets(s.split(" - ").next().unwrap_or(s))),
        ];
        for rule in rules {
            let want = rule(title);
            if want.is_empty() {
                continue;
            }
            let matches: Vec<&TrackInfo> =
                self.tracks.iter().filter(|t| rule(&t.title) == want).collect();
            if matches.is_empty() {
                continue;
            }
            return match duration_secs {
                Some(d) => matches.into_iter().min_by_key(|t| {
                    t.duration_ms.map_or(u64::MAX, |ms| (ms as f64 - d * 1000.0).abs() as u64)
                }),
                None => matches.into_iter().next(),
            };
        }
        None
    }
}

pub struct Cache {
    dir: PathBuf,
}

/// Whether an artist with this exact name exists, by normalized name.
/// Kept in `artists.json`; names not found are checked again after 30 days.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ArtistRecord {
    pub found: bool,
    /// Whether Spotify was asked too. A miss from MusicBrainz alone is
    /// checked again on Spotify once it's available.
    #[serde(default)]
    pub spotify: bool,
    pub checked_at: u64,
}

impl ArtistRecord {
    pub fn is_fresh(&self) -> bool {
        self.found || now().saturating_sub(self.checked_at) < MISS_TTL_SECS
    }
}

impl Cache {
    pub fn new(dir: PathBuf) -> Self {
        Cache { dir }
    }

    /// `$TRACKSPLITTER_DIR` if set; otherwise `~/.cache/tracksplitter`
    /// (macOS/Linux) or `%USERPROFILE%\.cache\tracksplitter` (Windows).
    pub fn default_dir() -> Option<PathBuf> {
        dir_from_env(|k| std::env::var_os(k))
    }

    pub fn artist_names(&self) -> std::collections::BTreeMap<String, ArtistRecord> {
        read_json(&self.dir.join("artists.json")).unwrap_or_default()
    }

    pub fn save_artist_names(&self, names: &std::collections::BTreeMap<String, ArtistRecord>) -> Result<(), String> {
        write_json(&self.dir.join("artists.json"), names)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn lookup(&self, checksum: &str) -> Option<LookupRecord> {
        read_json(&self.dir.join("lookups").join(format!("{checksum}.json")))
    }

    pub fn save_lookup(&self, checksum: &str, album: Option<&str>, query: &str, spotify: bool) -> Result<(), String> {
        let rec = LookupRecord {
            album: album.map(str::to_string),
            query: query.to_string(),
            checked_at: now(),
            spotify,
        };
        write_json(&self.dir.join("lookups").join(format!("{checksum}.json")), &rec)
    }

    pub fn track_search(&self, key: &str) -> Option<TrackSearch> {
        read_json(&self.dir.join("searches").join(format!("{key}.json")))
    }

    pub fn save_track_search(&self, key: &str, search: &TrackSearch) -> Result<(), String> {
        write_json(&self.dir.join("searches").join(format!("{key}.json")), search)
    }

    pub fn album(&self, key: &str) -> Option<AlbumInfo> {
        read_json(&self.dir.join("albums").join(format!("{key}.json")))
    }

    pub fn albums(&self) -> Vec<AlbumInfo> {
        let Ok(rd) = std::fs::read_dir(self.dir.join("albums")) else {
            return Vec::new();
        };
        rd.filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| read_json(&e.path()))
            .collect()
    }

    /// Save an album, keeping aliases from an earlier save.
    pub fn save_album(&self, album: &mut AlbumInfo) -> Result<(), String> {
        if let Some(old) = self.album(&album.key) {
            for a in old.aliases {
                if !album.aliases.contains(&a) {
                    album.aliases.push(a);
                }
            }
        }
        write_json(&self.dir.join("albums").join(format!("{}.json", album.key)), album)
    }

    pub fn artwork_path(&self, album: &AlbumInfo) -> Option<PathBuf> {
        let p = self.dir.join("artwork").join(&album.artwork.as_ref()?.file);
        p.is_file().then_some(p)
    }

    /// Store a cover; returns its file name inside `artwork/`.
    pub fn save_artwork(&self, key: &str, ext: &str, bytes: &[u8]) -> Result<String, String> {
        let file = format!("{key}.{ext}");
        write_atomic(&self.dir.join("artwork").join(&file), bytes)?;
        Ok(file)
    }
}

/// Environment variable that sets where TrackSplitter keeps its files.
pub const DIR_VAR: &str = "TRACKSPLITTER_DIR";

fn dir_from_env(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let set = |k: &str| get(k).filter(|v| !v.is_empty());
    if let Some(dir) = set(DIR_VAR) {
        return Some(PathBuf::from(dir));
    }
    let home = if cfg!(windows) { set("USERPROFILE") } else { set("HOME") };
    home.map(|h| PathBuf::from(h).join(".cache").join("tracksplitter"))
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// FNV-1a 64-bit; stable across platforms and Rust versions.
pub fn checksum(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Lowercase alphanumeric words separated by single spaces.
pub fn normalize(s: &str) -> String {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Add the space missing after commas in artist lists such as
/// "Neko Hacker,Rika" (written by Sidify Music Converter, from Spotify's artist
/// list): "Neko Hacker, Rika". Commas between digits ("10,000 Maniacs") are
/// left alone.
pub fn space_commas(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        out.push(c);
        if c != ',' {
            continue;
        }
        let (prev, next) = (i.checked_sub(1).map(|j| chars[j]), chars.get(i + 1).copied());
        let digits = prev.is_some_and(|p| p.is_ascii_digit()) && next.is_some_and(|n| n.is_ascii_digit());
        if next.is_some_and(|n| !n.is_whitespace()) && !digits {
            out.push(' ');
        }
    }
    out
}

/// Split an artist list joined with commas but no spaces ("Neko Hacker,Rika",
/// as Sidify writes Spotify's artist list) into its names. A comma followed by
/// a space is part of a name ("Tyler, The Creator"), and commas between digits
/// are left alone.
pub fn split_artists(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut names = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        let (prev, next) = (i.checked_sub(1).map(|j| chars[j]), chars.get(i + 1).copied());
        let digits = prev.is_some_and(|p| p.is_ascii_digit()) && next.is_some_and(|n| n.is_ascii_digit());
        if c == ',' && next.is_some_and(|n| !n.is_whitespace()) && !digits {
            names.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    names.push(cur);
    names.into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect()
}

/// The names for a file's ARTISTS tag: the source's list for the track if it
/// has one, otherwise the file's own comma-joined list. Empty when there's
/// only one artist.
pub fn track_artists(artist: &str, track: Option<&TrackInfo>) -> Vec<String> {
    let names = match track.filter(|t| !t.artists.is_empty()) {
        Some(t) => t.artists.clone(),
        None => split_artists(artist),
    };
    if names.len() >= 2 { names } else { Vec::new() }
}

/// `normalize` for track titles, also treating abbreviations as the words
/// they stand for: "Song, Pt. 2" and "Song (Part 2)" compare equal.
pub fn normalize_title(s: &str) -> String {
    normalize(s)
        .split(' ')
        .map(|w| match w {
            "pt" => "part",
            w => w,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// "Night in the Woods (Original Soundtrack, Vol. 1) [At the End]" -> "Night in the Woods"
pub fn strip_brackets(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = (depth - 1).max(0),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let out = out.trim_end_matches([' ', '-', '–']).to_string();
    if out.is_empty() { s.trim().to_string() } else { out }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    write_atomic(path, &bytes)
}

/// Write to a temporary file and rename, so readers never see a partial file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write {}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(tracks: &[(u32, u32, &str, Option<u64>)]) -> AlbumInfo {
        AlbumInfo {
            key: "test-1".into(),
            source: "test".into(),
            id: "1".into(),
            url: None,
            title: "A".into(),
            artist: "B".into(),
            release_date: None,
            genre: None,
            copyright: None,
            label: None,
            barcode: None,
            discs: vec![DiscInfo { number: 1, track_count: 3 }],
            tracks: tracks
                .iter()
                .map(|&(disc, number, title, duration_ms)| TrackInfo {
                    disc,
                    number,
                    title: title.into(),
                    artist: None,
                    artists: Vec::new(),
                    isrc: None,
                    duration_ms,
                })
                .collect(),
            artwork: None,
            fingerprint: String::new(),
            aliases: vec![],
            name_only: false,
            fetched_at: 0,
            isrcs_checked_at: None,
        }
    }

    #[test]
    fn finds_tracks_by_title() {
        let a = album(&[
            (1, 1, "Skipping Stones", None),
            (1, 2, "Possum Springs (Remastered)", None),
            (1, 3, "Intro - 2011 Mix", None),
        ]);
        assert_eq!(a.find_track("skipping stones", None).unwrap().number, 1);
        assert_eq!(a.find_track("Possum Springs", None).unwrap().number, 2);
        assert_eq!(a.find_track("Intro", None).unwrap().number, 3);
        assert!(a.find_track("Unknown", None).is_none());
    }

    #[test]
    fn splits_artist_lists() {
        assert_eq!(split_artists("Pure 100%,Cenji,juu"), ["Pure 100%", "Cenji", "juu"]);
        assert_eq!(split_artists("Tyler, The Creator,Kali Uchis"), ["Tyler, The Creator", "Kali Uchis"]);
        assert_eq!(split_artists("10,000 Maniacs"), ["10,000 Maniacs"]);
        assert_eq!(split_artists("Neko Hacker"), ["Neko Hacker"]);

        assert_eq!(track_artists("Neko Hacker,Rika", None), ["Neko Hacker", "Rika"]);
        assert!(track_artists("Neko Hacker", None).is_empty(), "one artist: no tag");
        let mut t = TrackInfo {
            disc: 1,
            number: 1,
            title: "T".into(),
            artist: None,
            artists: vec!["MOTTO MUSIC".into(), "Panno Mimimi".into()],
            isrc: None,
            duration_ms: None,
        };
        assert_eq!(track_artists("MOTTO MUSIC", Some(&t)), ["MOTTO MUSIC", "Panno Mimimi"], "source wins");
        t.artists = vec!["Neko Hacker".into()];
        assert!(track_artists("Neko Hacker,Rika", Some(&t)).is_empty(), "source says one artist");
    }

    #[test]
    fn spaces_artist_lists() {
        assert_eq!(space_commas("Neko Hacker,Rika"), "Neko Hacker, Rika");
        assert_eq!(space_commas("Pure 100%,Cenji,juu"), "Pure 100%, Cenji, juu");
        assert_eq!(space_commas("Earth, Wind & Fire"), "Earth, Wind & Fire");
        assert_eq!(space_commas("10,000 Maniacs"), "10,000 Maniacs");
        assert_eq!(space_commas("Amidst, Jaime Deraz,Someone"), "Amidst, Jaime Deraz, Someone");
        assert_eq!(space_commas("Trailing,"), "Trailing,");
        assert_eq!(space_commas("しゃろう,初音ミク"), "しゃろう, 初音ミク");
    }

    #[test]
    fn part_and_pt_are_the_same_word() {
        let a = album(&[(1, 1, "Suite, Pt. 1", None), (1, 2, "Suite (Part 2)", None), (1, 3, "Ptolemy", None)]);
        assert_eq!(a.find_track("Suite, Part 1", None).unwrap().number, 1);
        assert_eq!(a.find_track("Suite Pt. 2", None).unwrap().number, 2);
        assert_eq!(a.find_track("Suite - Pt 2", None).unwrap().number, 2);
        assert_eq!(a.find_track("ptolemy", None).unwrap().number, 3);
        assert_eq!(normalize_title("PT. 3: The End"), "part 3 the end");
    }

    #[test]
    fn duplicate_titles_use_duration() {
        let a = album(&[(1, 1, "Theme", Some(60_000)), (2, 1, "Theme", Some(200_000))]);
        assert_eq!(a.find_track("Theme", Some(195.0)).unwrap().disc, 2);
        assert_eq!(a.find_track("Theme", Some(58.0)).unwrap().disc, 1);
    }

    #[test]
    fn dir_comes_from_env_var_then_home() {
        use std::ffi::OsString;
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
        };
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let both: &'static [(&str, &str)] = Box::leak(Box::new([(DIR_VAR, "/data/ts"), (home, "/home/me")]));
        assert_eq!(dir_from_env(env(both)), Some(PathBuf::from("/data/ts")));
        let empty_var: &'static [(&str, &str)] = Box::leak(Box::new([(DIR_VAR, ""), (home, "/home/me")]));
        assert_eq!(
            dir_from_env(env(empty_var)),
            Some(PathBuf::from("/home/me").join(".cache").join("tracksplitter"))
        );
        assert_eq!(dir_from_env(env(&[])), None);
    }

    #[test]
    fn checksum_is_stable() {
        assert_eq!(checksum(b""), "cbf29ce484222325");
        assert_eq!(checksum(b"a"), "af63dc4c8601ec8c");
    }

    #[test]
    fn strips_brackets() {
        assert_eq!(
            strip_brackets("Night in the Woods (Original Soundtrack, Vol. 1) [At the End of Everything]"),
            "Night in the Woods"
        );
        assert_eq!(strip_brackets("(untitled)"), "(untitled)");
    }
}
