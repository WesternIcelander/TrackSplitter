//! Identify the album a track came from, using the artwork captured with the
//! recording as proof, and fetch its full metadata and full-size cover.
//!
//! Sources are tried in order (iTunes, Deezer, MusicBrainz/Cover Art Archive).
//! A candidate album is accepted only if its cover looks the same as the
//! recorded artwork. Everything found is kept in the shared [`Cache`], so the
//! next track from the same album, in any recording, needs no network access.

use crate::cache::{
    checksum, normalize, now, strip_brackets, AlbumInfo, ArtworkInfo, Cache, DiscInfo, TrackInfo,
};
use image::{imageops::FilterType, DynamicImage, ImageFormat};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

/// Mean per-channel difference (0..1) below which two images count as the same cover.
/// Measured: same cover 0.004-0.014; different covers 0.27+.
const MATCH_THRESHOLD: f32 = 0.10;
/// Allowed difference in aspect ratio between the recorded and the online image.
const ASPECT_TOLERANCE: f32 = 0.04;
/// Candidates checked per source and search query.
const CANDIDATES_PER_QUERY: usize = 5;
const FINGERPRINT_SIZE: u32 = 16;
const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;

pub struct Query<'a> {
    pub artist: &'a str,
    pub album_artist: &'a str,
    pub album: &'a str,
    pub title: &'a str,
    pub duration: Option<f64>,
}

pub enum Outcome {
    Found { album: Box<AlbumInfo>, cached: bool },
    NotFound { reason: String },
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Source {
    ITunes,
    Deezer,
    MusicBrainz,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::ITunes => "iTunes",
            Source::Deezer => "Deezer",
            Source::MusicBrainz => "MusicBrainz",
        }
    }
    fn slug(self) -> &'static str {
        match self {
            Source::ITunes => "itunes",
            Source::Deezer => "deezer",
            Source::MusicBrainz => "musicbrainz",
        }
    }
}

struct Candidate {
    source: Source,
    id: String,
    artist: String,
    album: String,
    thumb_url: String,
    full_url: String,
}

pub struct Fetcher {
    agent: ureq::Agent,
    cache: Cache,
    last_musicbrainz: Option<Instant>,
    verbose: bool,
}

impl Fetcher {
    pub fn new(cache: Cache, verbose: bool) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(concat!("TrackSplitter/", env!("CARGO_PKG_VERSION"), " (album lookup)"))
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        Fetcher { agent: config.into(), cache, last_musicbrainz: None, verbose }
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    /// Look up the album using only the cache.
    pub fn cached(&self, recorded_art: &Path, q: &Query) -> Option<AlbumInfo> {
        let bytes = std::fs::read(recorded_art).ok()?;
        let sum = checksum(&bytes);
        if let Some(key) = self.cache.lookup(&sum).and_then(|r| r.album) {
            return self.cache.album(&key);
        }
        // Same album captured from a different player: match by name, then verify the cover.
        let alias = alias(q);
        let print = fingerprint(&image::load_from_memory(&bytes).ok()?);
        let album = self.cache.albums().into_iter().find(|a| {
            (a.aliases.contains(&alias) || alias_of(&a.artist, &a.title) == alias)
                && from_hex(&a.fingerprint).is_some_and(|f| distance(&print, &f) <= MATCH_THRESHOLD)
        })?;
        let _ = self.cache.save_lookup(&sum, Some(&album.key), &alias);
        Some(album)
    }

    /// Find a cached album by artist and album name alone, for entries recorded
    /// without artwork. Only names under which an album was identified by its
    /// cover (or the album's own name from the source) are considered.
    pub fn cached_by_name(&self, q: &Query) -> Option<AlbumInfo> {
        let alias = alias(q);
        self.cache
            .albums()
            .into_iter()
            .find(|a| a.aliases.contains(&alias) || alias_of(&a.artist, &a.title) == alias)
    }

    pub fn lookup(&mut self, recorded_art: &Path, q: &Query, refresh: bool) -> Outcome {
        let bytes = match std::fs::read(recorded_art) {
            Ok(b) => b,
            Err(e) => return not_found(format!("cannot read {}: {e}", recorded_art.display())),
        };
        let sum = checksum(&bytes);
        if !refresh {
            if let Some(album) = self.cached(recorded_art, q) {
                return Outcome::Found { album: Box::new(album), cached: true };
            }
            if self.cache.lookup(&sum).is_some_and(|r| r.is_fresh_miss()) {
                return not_found("no match on a recent run (use --refresh-lookup to search again)");
            }
        }

        let reference = match image::load_from_memory(&bytes) {
            Ok(img) => img,
            Err(e) => return not_found(format!("cannot decode {}: {e}", recorded_art.display())),
        };
        let ref_print = fingerprint(&reference);
        let ref_aspect = aspect(&reference);

        let artist = pick_artist(q);
        let name = if q.album.trim().is_empty() { q.title } else { q.album };
        if name.trim().is_empty() {
            return not_found("entry has no album or title to search for");
        }
        let clean = strip_brackets(name);
        let mut queries = vec![format!("{artist} {name}"), format!("{artist} {clean}")];
        queries.dedup();

        let mut seen = HashSet::new();
        let mut errors = Vec::new();
        // A matching cover whose album lacks this track (e.g. a different edition).
        // Used only if nothing better turns up.
        let mut fallback: Option<(Candidate, AlbumInfo)> = None;

        for source in [Source::ITunes, Source::Deezer, Source::MusicBrainz] {
            for query in &queries {
                if source == Source::MusicBrainz && query != queries.last().unwrap() {
                    continue; // MusicBrainz takes a structured query; one is enough.
                }
                let found = match source {
                    Source::ITunes => self.search_itunes(query),
                    Source::Deezer => self.search_deezer(query),
                    Source::MusicBrainz => self.search_musicbrainz(artist, &clean),
                };
                let mut candidates = match found {
                    Ok(c) => c,
                    Err(e) => {
                        errors.push(format!("{}: {e}", source.name()));
                        break;
                    }
                };
                candidates.retain(|c| seen.insert((c.source.slug(), c.id.clone())));
                candidates.sort_by(|a, b| {
                    name_score(b, artist, name, &clean)
                        .total_cmp(&name_score(a, artist, name, &clean))
                });

                for cand in candidates.into_iter().take(CANDIDATES_PER_QUERY) {
                    let thumb = match self.download_image(&cand.thumb_url) {
                        Ok((img, ..)) => img,
                        Err(e) => {
                            self.log(&format!("{}: {} - {}: thumbnail failed: {e}", source.name(), cand.artist, cand.album));
                            continue;
                        }
                    };
                    let dist = distance(&ref_print, &fingerprint(&thumb));
                    let aspect_ok = (aspect(&thumb) - ref_aspect).abs() <= ASPECT_TOLERANCE;
                    self.log(&format!(
                        "{}: {} - {}: cover difference {dist:.3}{}",
                        source.name(),
                        cand.artist,
                        cand.album,
                        if aspect_ok { "" } else { " (aspect ratio differs)" }
                    ));
                    if dist > MATCH_THRESHOLD || !aspect_ok {
                        continue;
                    }

                    let mut album = match self.details(&cand, q.title) {
                        Ok(a) => a,
                        Err(e) => {
                            errors.push(format!("{}: album details failed: {e}", source.name()));
                            continue;
                        }
                    };
                    album.fingerprint = to_hex(&ref_print);
                    if album.find_track(q.title, q.duration).is_none() {
                        self.log(&format!("{}: \"{}\" is not on this album", source.name(), q.title));
                        if fallback.is_none() {
                            fallback = Some((cand, album));
                        }
                        continue;
                    }
                    return self.finish(cand, album, &reference, &sum, q);
                }
            }
        }

        if let Some((cand, album)) = fallback {
            return self.finish(cand, album, &reference, &sum, q);
        }
        if errors.is_empty() {
            // Only remember a miss when every source answered; network errors should retry.
            let _ = self.cache.save_lookup(&sum, None, &format!("{artist} - {name}"));
            not_found("no matching album found")
        } else {
            not_found(format!("no matching album found ({})", errors.join("; ")))
        }
    }

    /// Download the full-size cover and save everything to the cache.
    fn finish(&mut self, cand: Candidate, mut album: AlbumInfo, reference: &DynamicImage, sum: &str, q: &Query) -> Outcome {
        match self.download_image(&cand.full_url) {
            Ok((full, bytes, format)) => {
                let ref_print = fingerprint(reference);
                if full.width() <= reference.width() {
                    self.log(&format!(
                        "{}: cover is only {}x{}, keeping the recorded artwork",
                        cand.source.name(), full.width(), full.height()
                    ));
                } else if distance(&ref_print, &fingerprint(&full)) > MATCH_THRESHOLD {
                    self.log(&format!("{}: full-size cover does not match its thumbnail", cand.source.name()));
                } else {
                    let ext = if format == ImageFormat::Png { "png" } else { "jpg" };
                    match self.cache.save_artwork(&album.key, ext, &bytes) {
                        Ok(file) => {
                            album.artwork = Some(ArtworkInfo { file, width: full.width(), height: full.height() })
                        }
                        Err(e) => eprintln!("warning: {e}"),
                    }
                }
            }
            Err(e) => self.log(&format!("{}: full-size cover download failed: {e}", cand.source.name())),
        }

        album.aliases.push(alias(q));
        if let Err(e) = self.cache.save_album(&mut album) {
            eprintln!("warning: {e}");
        }
        if let Err(e) = self.cache.save_lookup(sum, Some(&album.key), &alias(q)) {
            eprintln!("warning: {e}");
        }
        Outcome::Found { album: Box::new(album), cached: false }
    }

    fn log(&self, msg: &str) {
        if self.verbose {
            println!("      {msg}");
        }
    }

    fn get_json(&self, url: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let mut req = self.agent.get(url);
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        req.call()
            .map_err(|e| e.to_string())?
            .body_mut()
            .read_json::<Value>()
            .map_err(|e| e.to_string())
    }

    fn download_image(&self, url: &str) -> Result<(DynamicImage, Vec<u8>, ImageFormat), String> {
        let bytes = self
            .agent
            .get(url)
            .call()
            .map_err(|e| e.to_string())?
            .body_mut()
            .with_config()
            .limit(MAX_DOWNLOAD)
            .read_to_vec()
            .map_err(|e| e.to_string())?;
        let format = image::guess_format(&bytes).map_err(|e| e.to_string())?;
        if !matches!(format, ImageFormat::Jpeg | ImageFormat::Png) {
            return Err(format!("unsupported image format {format:?}"));
        }
        let img = image::load_from_memory_with_format(&bytes, format).map_err(|e| e.to_string())?;
        Ok((img, bytes, format))
    }

    // ---- search -------------------------------------------------------------

    fn search_itunes(&self, term: &str) -> Result<Vec<Candidate>, String> {
        let v = self.get_json(
            "https://itunes.apple.com/search",
            &[("term", term), ("entity", "album"), ("limit", "10")],
        )?;
        Ok(array(&v, "results")
            .filter_map(|r| {
                let thumb = r["artworkUrl100"].as_str()?;
                let (base, _) = thumb.rsplit_once('/')?;
                Some(Candidate {
                    source: Source::ITunes,
                    id: id_of(&r["collectionId"])?,
                    artist: str_of(&r["artistName"]),
                    album: str_of(&r["collectionName"]),
                    thumb_url: thumb.to_string(),
                    // Apple serves the largest size it has, up to the requested one.
                    full_url: format!("{base}/3000x3000bb.jpg"),
                })
            })
            .collect())
    }

    fn search_deezer(&self, q: &str) -> Result<Vec<Candidate>, String> {
        let v = self.get_json("https://api.deezer.com/search/album", &[("q", q), ("limit", "10")])?;
        if let Some(err) = v.get("error") {
            return Err(format!("API error: {err}"));
        }
        Ok(array(&v, "data")
            .filter_map(|r| {
                Some(Candidate {
                    source: Source::Deezer,
                    id: id_of(&r["id"])?,
                    artist: str_of(&r["artist"]["name"]),
                    album: str_of(&r["title"]),
                    thumb_url: r["cover_medium"].as_str()?.to_string(),
                    full_url: r["cover_xl"].as_str()?.to_string(),
                })
            })
            .collect())
    }

    fn search_musicbrainz(&mut self, artist: &str, album: &str) -> Result<Vec<Candidate>, String> {
        let mut query = format!("releasegroup:\"{}\"", lucene_escape(album));
        if !artist.trim().is_empty() {
            query.push_str(&format!(" AND artist:\"{}\"", lucene_escape(artist)));
        }
        let v = self.musicbrainz(
            "https://musicbrainz.org/ws/2/release-group/",
            &[("query", &query), ("fmt", "json"), ("limit", "5")],
        )?;
        Ok(array(&v, "release-groups")
            .filter_map(|r| {
                let id = r["id"].as_str()?;
                Some(Candidate {
                    source: Source::MusicBrainz,
                    id: id.to_string(),
                    artist: credit(&r["artist-credit"]),
                    album: str_of(&r["title"]),
                    thumb_url: format!("https://coverartarchive.org/release-group/{id}/front-250"),
                    full_url: format!("https://coverartarchive.org/release-group/{id}/front"),
                })
            })
            .collect())
    }

    /// MusicBrainz allows one request per second and answers 503 when rate limiting.
    fn musicbrainz(&mut self, url: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        for attempt in 0..2 {
            if let Some(last) = self.last_musicbrainz {
                let gap = Duration::from_millis(if attempt == 0 { 1100 } else { 3000 });
                std::thread::sleep(gap.saturating_sub(last.elapsed()));
            }
            self.last_musicbrainz = Some(Instant::now());
            match self.get_json(url, query) {
                Err(e) if attempt == 0 && e.contains("503") => continue,
                r => return r,
            }
        }
        unreachable!()
    }

    // ---- album details ------------------------------------------------------

    fn details(&mut self, cand: &Candidate, title: &str) -> Result<AlbumInfo, String> {
        let mut album = match cand.source {
            Source::ITunes => self.itunes_details(&cand.id)?,
            Source::Deezer => self.deezer_details(&cand.id)?,
            Source::MusicBrainz => self.musicbrainz_details(&cand.id, title)?,
        };
        album.key = format!("{}-{}", cand.source.slug(), album.id);
        album.source = cand.source.name().to_string();
        album.fetched_at = now();
        if album.discs.is_empty() {
            album.discs = discs_from_tracks(&album.tracks);
        }
        Ok(album)
    }

    fn itunes_details(&self, id: &str) -> Result<AlbumInfo, String> {
        let v = self.get_json(
            "https://itunes.apple.com/lookup",
            &[("id", id), ("entity", "song"), ("limit", "200")],
        )?;
        let mut rows = array(&v, "results");
        let c = rows
            .find(|r| r["wrapperType"] == "collection")
            .ok_or("album not found")?;
        let mut discs = BTreeMap::new();
        let tracks = array(&v, "results")
            .filter(|r| r["wrapperType"] == "track")
            .filter_map(|t| {
                let disc = u32_of(&t["discNumber"]).unwrap_or(1);
                if let Some(n) = u32_of(&t["trackCount"]) {
                    discs.insert(disc, n);
                }
                Some(TrackInfo {
                    disc,
                    number: u32_of(&t["trackNumber"])?,
                    title: str_of(&t["trackName"]),
                    artist: opt_str(&t["artistName"]),
                    isrc: None,
                    duration_ms: t["trackTimeMillis"].as_u64(),
                })
            })
            .collect();
        Ok(AlbumInfo {
            id: id.to_string(),
            url: opt_str(&c["collectionViewUrl"]).map(|u| u.split('?').next().unwrap_or(&u).to_string()),
            title: str_of(&c["collectionName"]),
            artist: str_of(&c["artistName"]),
            release_date: opt_str(&c["releaseDate"]).map(|d| d.chars().take(10).collect()),
            genre: opt_str(&c["primaryGenreName"]),
            copyright: opt_str(&c["copyright"]),
            discs: discs.into_iter().map(|(number, track_count)| DiscInfo { number, track_count }).collect(),
            tracks,
            ..AlbumInfo::empty()
        })
    }

    fn deezer_details(&self, id: &str) -> Result<AlbumInfo, String> {
        let a = self.get_json(&format!("https://api.deezer.com/album/{id}"), &[])?;
        if let Some(err) = a.get("error") {
            return Err(format!("API error: {err}"));
        }
        let t = self.get_json(&format!("https://api.deezer.com/album/{id}/tracks"), &[("limit", "500")])?;
        let tracks = array(&t, "data")
            .filter_map(|t| {
                Some(TrackInfo {
                    disc: u32_of(&t["disk_number"]).unwrap_or(1),
                    number: u32_of(&t["track_position"])?,
                    title: str_of(&t["title"]),
                    artist: opt_str(&t["artist"]["name"]),
                    isrc: opt_str(&t["isrc"]),
                    duration_ms: t["duration"].as_u64().map(|s| s * 1000),
                })
            })
            .collect();
        Ok(AlbumInfo {
            id: id.to_string(),
            url: opt_str(&a["link"]),
            title: str_of(&a["title"]),
            artist: str_of(&a["artist"]["name"]),
            release_date: opt_str(&a["release_date"]),
            genre: opt_str(&a["genres"]["data"][0]["name"]),
            label: opt_str(&a["label"]),
            barcode: opt_str(&a["upc"]),
            tracks,
            ..AlbumInfo::empty()
        })
    }

    fn musicbrainz_details(&mut self, group_id: &str, title: &str) -> Result<AlbumInfo, String> {
        let v = self.musicbrainz(
            "https://musicbrainz.org/ws/2/release",
            &[
                ("release-group", group_id),
                ("inc", "recordings+labels+isrcs+artist-credits"),
                ("fmt", "json"),
                ("limit", "25"),
            ],
        )?;
        let releases: Vec<&Value> = array(&v, "releases").collect();
        let has_title = |r: &&Value| {
            let want = normalize(title);
            array(r, "media").any(|m| array(m, "tracks").any(|t| normalize(t["title"].as_str().unwrap_or("")) == want))
        };
        let official = |r: &&Value| r["status"] == "Official";
        // A release group holds every edition; pick one that contains this track.
        let r = releases
            .iter()
            .find(|r| official(r) && has_title(r))
            .or_else(|| releases.iter().find(|r| has_title(r)))
            .or_else(|| releases.iter().find(|r| official(r)))
            .or(releases.first())
            .ok_or("no releases")?;

        let mut discs = Vec::new();
        let mut tracks = Vec::new();
        for m in array(r, "media") {
            let disc = u32_of(&m["position"]).unwrap_or(1);
            discs.push(DiscInfo { number: disc, track_count: u32_of(&m["track-count"]).unwrap_or(0) });
            for t in array(m, "tracks") {
                let Some(number) = u32_of(&t["position"]) else { continue };
                tracks.push(TrackInfo {
                    disc,
                    number,
                    title: str_of(&t["title"]),
                    artist: Some(credit(&t["artist-credit"])).filter(|s| !s.is_empty()),
                    isrc: opt_str(&t["recording"]["isrcs"][0]),
                    duration_ms: t["length"].as_u64(),
                });
            }
        }
        let release_id = str_of(&r["id"]);
        Ok(AlbumInfo {
            id: group_id.to_string(),
            url: Some(format!("https://musicbrainz.org/release/{release_id}")),
            title: str_of(&r["title"]),
            artist: credit(&r["artist-credit"]),
            release_date: opt_str(&r["date"]),
            label: opt_str(&r["label-info"][0]["label"]["name"]),
            barcode: opt_str(&r["barcode"]),
            discs,
            tracks,
            ..AlbumInfo::empty()
        })
    }
}

impl AlbumInfo {
    fn empty() -> Self {
        AlbumInfo {
            key: String::new(),
            source: String::new(),
            id: String::new(),
            url: None,
            title: String::new(),
            artist: String::new(),
            release_date: None,
            genre: None,
            copyright: None,
            label: None,
            barcode: None,
            discs: Vec::new(),
            tracks: Vec::new(),
            artwork: None,
            fingerprint: String::new(),
            aliases: Vec::new(),
            fetched_at: 0,
        }
    }
}

fn not_found(reason: impl Into<String>) -> Outcome {
    Outcome::NotFound { reason: reason.into() }
}

fn discs_from_tracks(tracks: &[TrackInfo]) -> Vec<DiscInfo> {
    let mut counts = BTreeMap::new();
    for t in tracks {
        *counts.entry(t.disc).or_insert(0) += 1;
    }
    counts.into_iter().map(|(number, track_count)| DiscInfo { number, track_count }).collect()
}

fn array<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(Value::as_array).into_iter().flatten()
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().trim().to_string()
}

fn opt_str(v: &Value) -> Option<String> {
    Some(str_of(v)).filter(|s| !s.is_empty())
}

fn u32_of(v: &Value) -> Option<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|&n| n > 0)
}

fn id_of(v: &Value) -> Option<String> {
    v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_string))
}

/// Join a MusicBrainz artist credit: [{name, joinphrase}, ...]
fn credit(v: &Value) -> String {
    array_of(v)
        .map(|c| format!("{}{}", str_of(&c["name"]), c["joinphrase"].as_str().unwrap_or("")))
        .collect::<String>()
        .trim()
        .to_string()
}

fn array_of(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn pick_artist<'a>(q: &Query<'a>) -> &'a str {
    let aa = q.album_artist.trim();
    if aa.is_empty() || aa.eq_ignore_ascii_case("various artists") {
        q.artist.trim()
    } else {
        aa
    }
}

fn alias_of(artist: &str, album: &str) -> String {
    format!("{}|{}", normalize(artist), normalize(album))
}

/// Normalized "artist|album" key for an entry.
pub fn alias(q: &Query) -> String {
    let album = if q.album.trim().is_empty() { q.title } else { q.album };
    alias_of(pick_artist(q), album)
}

fn lucene_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn tokens(s: &str) -> HashSet<String> {
    normalize(s).split(' ').filter(|t| !t.is_empty()).map(str::to_string).collect()
}

/// Rough name similarity, used only to decide which candidates to check first.
fn name_score(c: &Candidate, artist: &str, album: &str, clean_album: &str) -> f32 {
    let overlap = |a: &str, b: &str| {
        let (a, b) = (tokens(a), tokens(b));
        if a.is_empty() || b.is_empty() {
            return 0.0;
        }
        a.intersection(&b).count() as f32 / a.len().max(b.len()) as f32
    };
    let album_score = overlap(&c.album, album).max(overlap(&strip_brackets(&c.album), clean_album));
    album_score * 2.0 + overlap(&c.artist, artist)
}

fn aspect(img: &DynamicImage) -> f32 {
    img.width() as f32 / img.height().max(1) as f32
}

fn fingerprint(img: &DynamicImage) -> Vec<u8> {
    img.resize_exact(FINGERPRINT_SIZE, FINGERPRINT_SIZE, FilterType::Triangle)
        .to_rgb8()
        .into_raw()
}

fn distance(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 1.0;
    }
    let sum: u32 = a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u32).sum();
    sum as f32 / (a.len() as f32 * 255.0)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_artist() {
        let q = Query { artist: "X", album_artist: "Various Artists", album: "", title: "", duration: None };
        assert_eq!(pick_artist(&q), "X");
        let q = Query { artist: "X", album_artist: "Y", album: "", title: "", duration: None };
        assert_eq!(pick_artist(&q), "Y");
    }

    #[test]
    fn hex_round_trip() {
        let b = vec![0, 15, 16, 255];
        assert_eq!(from_hex(&to_hex(&b)).unwrap(), b);
        assert!(from_hex("zz").is_none());
    }

    /// Live check of each source's search and album details: `cargo test -- --ignored`
    #[test]
    #[ignore = "needs network"]
    fn live_sources() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-test-{}", std::process::id()));
        let mut f = Fetcher::new(Cache::new(dir), true);
        let searches = [
            f.search_itunes("Alec Holowka Night in the Woods"),
            f.search_deezer("Alec Holowka Night in the Woods"),
            f.search_musicbrainz("Alec Holowka", "Night in the Woods"),
        ];
        for found in searches {
            let found = found.expect("search failed");
            let cand = found.first().expect("no candidates");
            let album = f.details(cand, "Possum Springs").expect("details failed");
            let track = album.find_track("Possum Springs", None);
            println!(
                "{}: {} - {}: {} discs, {} tracks, Possum Springs = {:?}",
                album.source, album.artist, album.title, album.disc_count(), album.tracks.len(),
                track.map(|t| (t.disc, t.number, album.track_count(t.disc)))
            );
            assert!(!album.tracks.is_empty());
        }
    }
}
