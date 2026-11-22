//! Identify the album a track came from, using the artwork captured with the
//! recording as proof, and fetch its full metadata and full-size cover.
//!
//! Sources are tried in order (iTunes, Deezer, MusicBrainz/Cover Art Archive).
//! A candidate album is accepted only if its cover looks the same as the
//! recorded artwork. Everything found is kept in the shared [`Cache`], so the
//! next track from the same album, in any recording, needs no network access.

use crate::cache::{
    checksum, normalize, normalize_title, now, strip_brackets, AlbumInfo, ArtistRecord, MISS_TTL_SECS, ArtworkInfo, Cache, DiscInfo, TrackInfo,
    TrackMatch, TrackSearch,
};
use crate::spotify::{self, Credentials, Hit};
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
    spotify: Option<spotify::Client>,
    /// iTunes Store countries to look in, in order (always ends with "us").
    itunes_countries: Vec<String>,
    last_musicbrainz: Option<Instant>,
    verbose: bool,
    /// When this Fetcher was made: misses recorded since then are trusted
    /// even with `--refresh-lookup`.
    started: u64,
    /// Tests send every request here instead ("http://127.0.0.1:1234"), with
    /// the original host as the first part of the path.
    redirect: Option<String>,
    /// Artist names checked on Spotify, loaded from the cache when first needed.
    artist_names: Option<BTreeMap<String, ArtistRecord>>,
}

/// The User-Agent sent with every request unless `--user-agent` or
/// `$TRACKSPLITTER_USER_AGENT` gives another.
pub const DEFAULT_USER_AGENT: &str = concat!("TrackSplitter/", env!("CARGO_PKG_VERSION"), " (album lookup)");

impl Fetcher {
    pub fn new(cache: Cache, verbose: bool, spotify: Option<Credentials>) -> Self {
        Self::with_user_agent(cache, verbose, spotify, DEFAULT_USER_AGENT)
    }

    pub fn with_user_agent(cache: Cache, verbose: bool, spotify: Option<Credentials>, user_agent: &str) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(user_agent)
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        let agent: ureq::Agent = config.into();
        let spotify = spotify.map(|c| spotify::Client::new(agent.clone(), c, cache.dir()));
        Fetcher {
            agent,
            cache,
            spotify,
            itunes_countries: vec!["us".into()],
            last_musicbrainz: None,
            verbose,
            started: now(),
            redirect: None,
            artist_names: None,
        }
    }

    /// Split an artist list joined with ", " ("Ferst, Nila") into the artists
    /// it names, without breaking up names that contain ", " themselves
    /// ("Earth, Wind & Fire"). From the left, the longest run of pieces that
    /// is a known artist is taken, then the rest is split the same way. None
    /// unless every piece is confirmed and there are at least two artists.
    ///
    /// Names are checked on MusicBrainz alone first. Spotify is only asked
    /// when that can't split the list, since a list as a whole is never on
    /// MusicBrainz and would otherwise always cost Spotify requests.
    pub fn split_artist_list(&mut self, s: &str) -> Option<Vec<String>> {
        let first = split_known_artists(s, |name| self.artist_exists(name, false));
        let result = match first {
            Ok(Some(names)) => return Some(names),
            Ok(None) if !self.spotify_ready() => return None,
            Err(e) if !self.spotify_ready() => Err(e),
            _ => split_known_artists(s, |name| self.artist_exists(name, true)),
        };
        match result {
            Ok(names) => names,
            Err(e) => {
                self.log(&format!("artist search for \"{s}\": {e}"));
                None
            }
        }
    }

    /// Whether there's an artist with exactly this name: on MusicBrainz (by
    /// name or alias), or failing that on Spotify, if `allow_spotify` and it's
    /// set up and not rate limiting, in any of the languages names are
    /// compared in. Results
    /// are cached, along with every other artist the searches turn up.
    fn artist_exists(&mut self, name: &str, allow_spotify: bool) -> Result<bool, String> {
        let key = normalize(name);
        if key.is_empty() {
            return Ok(false);
        }
        if self.artist_names.is_none() {
            self.artist_names = Some(self.cache.artist_names());
        }
        let cached = self.artist_names.as_ref().and_then(|m| m.get(&key)).copied().filter(|r| r.is_fresh());
        if cached.is_some_and(|r| r.found) {
            return Ok(true);
        }
        let spotify = allow_spotify && self.spotify_ready();
        // A recent miss stands unless Spotify can be asked now and wasn't then.
        if cached.is_some_and(|r| r.spotify || !spotify) {
            return Ok(false);
        }
        let mut seen = Vec::new();
        let mut found = false;
        let mut error = None;
        if cached.is_none() {
            match self.musicbrainz_artists(name) {
                Ok(names) => {
                    found = names.iter().any(|n| normalize(n) == key);
                    seen.extend(names);
                    self.log(&format!("MusicBrainz artist \"{name}\": {}", found_text(found)));
                }
                Err(e) => error = Some(format!("MusicBrainz: {e}")),
            }
        }
        if !found && spotify {
            let client = self.spotify.as_mut().ok_or("Spotify isn't set up")?;
            // Searching for a whole list ("Pure 100%, Cenji, juu") on Spotify
            // often turns up its members too.
            for lang in spotify::languages() {
                let names = client.search_artists(name, lang.as_deref())?;
                found = names.iter().any(|n| normalize(n) == key);
                seen.extend(names);
                if found {
                    break;
                }
            }
            self.log(&format!("Spotify artist \"{name}\": {}", found_text(found)));
        }
        if let (Some(e), false) = (error, found) {
            // Not a reliable miss: don't cache it.
            return Err(e);
        }
        if let Some(names) = self.artist_names.as_mut() {
            remember_artists(names, key, found, spotify, &seen, now());
            if let Err(e) = self.cache.save_artist_names(names) {
                err!("warning: {e}");
            }
        }
        Ok(found)
    }

    /// Names (and aliases) of artists MusicBrainz finds for `name`.
    fn musicbrainz_artists(&mut self, name: &str) -> Result<Vec<String>, String> {
        let q = lucene_escape(name);
        let v = self.musicbrainz(
            "https://musicbrainz.org/ws/2/artist",
            &[("query", &format!("artist:\"{q}\" OR alias:\"{q}\"")), ("fmt", "json"), ("limit", "10")],
        )?;
        Ok(musicbrainz_artist_names(&v))
    }

    /// Whether Spotify is set up and not rate limiting this app.
    fn spotify_ready(&self) -> bool {
        self.spotify.as_ref().is_some_and(|c| c.blocked_until().is_none())
    }

    /// Unix time until which Spotify has asked this app to stop sending
    /// requests, if it has.
    pub fn spotify_blocked_until(&self) -> Option<u64> {
        self.spotify.as_ref().and_then(|c| c.blocked_until())
    }

    /// The reason Spotify gave for that rate limit, if any.
    pub fn spotify_block_reason(&self) -> Option<&str> {
        self.spotify.as_ref().and_then(|c| c.block_reason())
    }

    /// Least time between Spotify requests.
    pub fn set_spotify_interval(&mut self, interval: Duration) {
        if let Some(c) = self.spotify.as_mut() {
            c.set_interval(interval);
        }
    }

    /// Look in this iTunes Store country first, then the US store.
    pub fn set_itunes_country(&mut self, country: &str) {
        let c = country.trim().to_lowercase();
        self.itunes_countries = if c.is_empty() || c == "us" { vec!["us".into()] } else { vec![c, "us".into()] };
    }

    /// Call the iTunes Search API in each store country in turn, returning the
    /// first answer with results. Asking only when needed keeps within
    /// Apple's rate limit (about 20 requests a minute).
    fn itunes(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<Value, String> {
        let mut last = None;
        for country in &self.itunes_countries {
            let mut p = params.to_vec();
            p.push(("country", country));
            let v = self.get_json(&format!("https://itunes.apple.com/{endpoint}"), &p)?;
            if v["resultCount"].as_u64().unwrap_or(0) > 0 {
                return Ok(v);
            }
            last = Some(v);
        }
        Ok(last.unwrap_or_default())
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    /// Look up the album using only the cache.
    pub fn cached(&self, recorded_art: &Path, q: &Query) -> Option<AlbumInfo> {
        self.cached_bytes(&std::fs::read(recorded_art).ok()?, q)
    }

    /// Look up the album for this artwork (image file bytes) using only the cache.
    pub fn cached_bytes(&self, bytes: &[u8], q: &Query) -> Option<AlbumInfo> {
        let sum = checksum(bytes);
        let mut album = match self.cache.lookup(&sum).and_then(|r| r.album) {
            // This artwork was matched to the album's cover before.
            Some(key) => self.cache.album(&key)?,
            None => {
                // Same album captured from a different player: match by name,
                // then verify the cover.
                let print = fingerprint(&image::load_from_memory(bytes).ok()?);
                let album = self.cache.albums().into_iter().find(|a| {
                    known_as(a, q)
                        && from_hex(&a.fingerprint).is_some_and(|f| distance(&print, &f) <= MATCH_THRESHOLD)
                })?;
                let _ = self.cache.save_lookup(&sum, Some(&album.key), &alias(q), false);
                album
            }
        };
        if album.name_only {
            // Found by names alone before; a matching cover confirms it.
            album.name_only = false;
            let _ = self.cache.save_album(&mut album);
        }
        Some(album)
    }

    /// Find a cached album by artist and album name alone, for entries recorded
    /// without artwork. Only names under which an album was identified by its
    /// cover (or the album's own name from the source) are considered.
    pub fn cached_by_name(&self, q: &Query) -> Option<AlbumInfo> {
        self.cache.albums().into_iter().find(|a| known_as(a, q))
    }

    pub fn lookup(&mut self, recorded_art: &Path, q: &Query, refresh: bool) -> Outcome {
        match std::fs::read(recorded_art) {
            Ok(bytes) => self.lookup_bytes(&bytes, q, refresh),
            Err(e) => not_found(format!("cannot read {}: {e}", recorded_art.display())),
        }
    }

    /// Look up an album by Apple's album ID (the `plID` atom in files from the
    /// iTunes Store and iTunes Match), using the cache when possible.
    pub fn lookup_itunes_id(&mut self, id: u64, q: &Query, refresh: bool) -> Outcome {
        let key = format!("itunes-{id}");
        if !refresh {
            if let Some(album) = self.cache.album(&key) {
                return Outcome::Found { album: Box::new(album), cached: true };
            }
        }
        let id = id.to_string();
        let v = match self.itunes("lookup", &[("id", &id)]) {
            Ok(v) => v,
            Err(e) => return not_found(format!("iTunes: {e}")),
        };
        let Some(c) = array(&v, "results").find(|r| r["wrapperType"] == "collection") else {
            return not_found(format!("iTunes has no album with ID {id}"));
        };
        let Some(thumb) = c["artworkUrl100"].as_str() else {
            return not_found(format!("iTunes album {id} has no artwork"));
        };
        let base = thumb.rsplit_once('/').map_or(thumb, |(b, _)| b);
        let cand = Candidate {
            source: Source::ITunes,
            id: id.clone(),
            artist: str_of(&c["artistName"]),
            album: str_of(&c["collectionName"]),
            thumb_url: thumb.to_string(),
            full_url: format!("{base}/3000x3000bb.jpg"),
        };
        let mut album = match self.details(&cand, q.title) {
            Ok(a) => a,
            Err(e) => return not_found(format!("iTunes: album details failed: {e}")),
        };
        match self.download_image(&cand.full_url) {
            Ok((img, bytes, format)) => {
                album.fingerprint = to_hex(&fingerprint(&img));
                let ext = if format == ImageFormat::Png { "png" } else { "jpg" };
                match self.cache.save_artwork(&album.key, ext, &bytes) {
                    Ok(file) => album.artwork = Some(ArtworkInfo { file, width: img.width(), height: img.height() }),
                    Err(e) => err!("warning: {e}"),
                }
            }
            Err(e) => self.log(&format!("iTunes: cover download failed: {e}")),
        }
        self.save(album, &format!("appleid-{id}"), q)
    }

    /// Look up an album by Apple's track ID (the `cnID` atom, which iTunes
    /// Match downloads carry instead of an album ID).
    pub fn lookup_itunes_track(&mut self, track_id: u64, q: &Query, refresh: bool) -> Outcome {
        let key = format!("appletrack-{track_id}");
        if !refresh {
            if let Some(album) = self.cached_itunes_track(track_id) {
                return Outcome::Found { album: Box::new(album), cached: true };
            }
        }
        let id = track_id.to_string();
        let v = match self.itunes("lookup", &[("id", &id)]) {
            Ok(v) => v,
            Err(e) => return not_found(format!("iTunes: {e}")),
        };
        let Some(album_id) = array(&v, "results").find_map(|r| r["collectionId"].as_u64()) else {
            return not_found(format!("iTunes has no track with ID {track_id}"));
        };
        let outcome = self.lookup_itunes_id(album_id, q, refresh);
        if let Outcome::Found { album, .. } = &outcome {
            let _ = self.cache.save_lookup(&key, Some(&album.key), &alias(q), self.spotify_ready());
        }
        outcome
    }

    /// The cached album for Apple's track ID, if it was looked up before.
    pub fn cached_itunes_track(&self, track_id: u64) -> Option<AlbumInfo> {
        let key = self.cache.lookup(&format!("appletrack-{track_id}"))?.album?;
        self.cache.album(&key)
    }

    /// Look up the album for this artwork (image file bytes).
    pub fn lookup_bytes(&mut self, bytes: &[u8], q: &Query, refresh: bool) -> Outcome {
        let bytes = bytes.to_vec();
        let sum = checksum(&bytes);
        if !refresh {
            if let Some(album) = self.cached_bytes(&bytes, q) {
                return Outcome::Found { album: Box::new(album), cached: true };
            }
            if self.cache.lookup(&sum).is_some_and(|r| r.is_fresh_miss(self.spotify_ready())) {
                return not_found("no match on a recent run (use --refresh-lookup to search again)");
            }
        }

        let reference = match image::load_from_memory(&bytes) {
            Ok(img) => img,
            Err(e) => return not_found(format!("cannot decode the artwork: {e}")),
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

        // Spotify last: its names match the player's even when they are
        // translated, and its cover must match the recorded artwork.
        if self.spotify_ready() {
            match self.spotify_lookup(q, Some(&reference)) {
                Ok(Some(album)) => return self.save(album, &sum, q),
                Ok(None) => {}
                Err(e) => errors.push(format!("Spotify: {e}")),
            }
        }

        if let Some((cand, album)) = fallback {
            return self.finish(cand, album, &reference, &sum, q);
        }
        if errors.is_empty() {
            // Only remember a miss when every source answered; network errors should retry.
            let _ = self.cache.save_lookup(&sum, None, &format!("{artist} - {name}"), self.spotify_ready());
            not_found("no matching album found")
        } else {
            not_found(format!("no matching album found ({})", errors.join("; ")))
        }
    }

    /// Fill in an album's missing ISRCs from the same album on Deezer, along
    /// with its barcode and label if those are missing too. Apple's search API
    /// has no ISRCs, and Spotify's album listings don't either. Returns the
    /// updated album, saved to the cache, and how many ISRCs were added; None
    /// when there's nothing to do. An album is checked at most once every 30
    /// days (unless `refresh`), or again after a network error.
    pub fn complete_isrcs(&mut self, album: &AlbumInfo, refresh: bool) -> Option<(AlbumInfo, usize)> {
        if album.source == "Deezer" || album.tracks.iter().all(|t| t.isrc.is_some()) {
            return None;
        }
        if !refresh && album.isrcs_checked_at.is_some_and(|t| now().saturating_sub(t) < MISS_TTL_SECS) {
            return None;
        }
        let mut updated = album.clone();
        let added = match self.deezer_isrcs(&mut updated) {
            Ok(n) => n,
            Err(e) => {
                self.log(&format!("Deezer ISRCs for {} - {}: {e}", album.artist, album.title));
                return None;
            }
        };
        updated.isrcs_checked_at = Some(now());
        if let Err(e) = self.cache.save_album(&mut updated) {
            err!("warning: {e}");
        }
        Some((updated, added))
    }

    /// Find `album` on Deezer and copy the ISRCs it's missing. The Deezer album
    /// must have the same name and number of tracks, and its cover must match;
    /// with no cover to compare, the artist and every track title must match.
    /// Each ISRC is copied only to the track with the same disc, number and
    /// title.
    fn deezer_isrcs(&self, album: &mut AlbumInfo) -> Result<usize, String> {
        let print = from_hex(&album.fingerprint).filter(|p| !p.is_empty()).or_else(|| {
            let path = self.cache.artwork_path(album)?;
            Some(fingerprint(&image::open(path).ok()?))
        });
        let title = strip_store_suffix(&album.title);
        // Last, the album name alone: services can spell the artist
        // differently ("しゃろう" on iTunes is "Sharou" on Deezer). Only with a
        // cover to compare.
        let mut queries = vec![
            format!("artist:\"{}\" album:\"{title}\"", album.artist),
            format!("{} {title}", album.artist),
        ];
        if print.is_some() {
            queries.push(title.clone());
        }
        let mut seen = HashSet::new();
        for query in &queries {
            for cand in self.search_deezer(query)? {
                let label = format!("Deezer ISRCs: {} - {}", cand.artist, cand.album);
                if !seen.insert(cand.id.clone()) || !same_album(&cand.album, &album.title) {
                    continue;
                }
                let same_artist = normalize(&cand.artist) == normalize(&album.artist);
                match &print {
                    Some(print) => match self.download_image(&cand.thumb_url) {
                        Ok((thumb, ..)) if distance(print, &fingerprint(&thumb)) <= MATCH_THRESHOLD => {}
                        Ok(_) => {
                            self.log(&format!("{label}: cover differs"));
                            continue;
                        }
                        Err(e) => {
                            self.log(&format!("{label}: cover download failed: {e}"));
                            continue;
                        }
                    },
                    None if !same_artist => continue,
                    None => {}
                }
                let found = self.deezer_details(&cand.id)?;
                if found.tracks.len() != album.tracks.len() {
                    self.log(&format!(
                        "{label}: {} tracks instead of {}",
                        found.tracks.len(),
                        album.tracks.len()
                    ));
                    continue;
                }
                let partner = |t: &TrackInfo| {
                    found.tracks.iter().find(|f| f.disc == t.disc && f.number == t.number && titles_match(&f.title, &t.title))
                };
                let matching = album.tracks.iter().filter(|t| partner(t).is_some()).count();
                let needed = if print.is_some() { album.tracks.len().div_ceil(2) } else { album.tracks.len() };
                if matching < needed {
                    self.log(&format!("{label}: only {matching} of {} track titles match", album.tracks.len()));
                    continue;
                }
                let isrcs: Vec<Option<String>> =
                    album.tracks.iter().map(|t| partner(t).and_then(|f| f.isrc.clone())).collect();
                let mut added = 0;
                for (t, isrc) in album.tracks.iter_mut().zip(isrcs) {
                    if t.isrc.is_none() && isrc.is_some() {
                        t.isrc = isrc;
                        added += 1;
                    }
                }
                if album.barcode.is_none() {
                    album.barcode = found.barcode;
                }
                if album.label.is_none() {
                    album.label = found.label;
                }
                self.log(&format!("{label}: same album, {added} ISRC(s) added"));
                return Ok(added);
            }
        }
        Ok(0)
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
                        Err(e) => err!("warning: {e}"),
                    }
                }
            }
            Err(e) => self.log(&format!("{}: full-size cover download failed: {e}", cand.source.name())),
        }

        self.save(album, sum, q)
    }

    /// Save an identified album to the cache, recorded under `lookup_key`.
    fn save(&mut self, mut album: AlbumInfo, lookup_key: &str, q: &Query) -> Outcome {
        album.aliases.push(alias(q));
        if let Err(e) = self.cache.save_album(&mut album) {
            err!("warning: {e}");
        }
        if let Err(e) = self.cache.save_lookup(lookup_key, Some(&album.key), &alias(q), self.spotify_ready()) {
            err!("warning: {e}");
        }
        Outcome::Found { album: Box::new(album), cached: false }
    }

    /// Identify the album of an entry recorded without artwork. First iTunes
    /// and Deezer, for an album whose name and artist match exactly and that
    /// contains the track (marked `name_only`, since no cover can be compared);
    /// then Spotify, for a track whose title, artist and album all match
    /// exactly.
    pub fn lookup_by_name(&mut self, q: &Query, refresh: bool) -> Outcome {
        if q.album.trim().is_empty() || q.title.trim().is_empty() {
            return not_found("no artwork recorded, and no album and title to match by name");
        }
        let key = format!("name-{}", checksum(format!("{}|{}", alias(q), normalize(q.title)).as_bytes()));
        let spotify = self.spotify_ready();
        if !refresh && self.cache.lookup(&key).is_some_and(|r| r.is_fresh_miss(spotify)) {
            return not_found("no match by name on a recent run (use --refresh-lookup to search again)");
        }
        let mut errors = Vec::new();
        // iTunes and Deezer first: they have no daily quota, and Spotify's is
        // small. Their matches are marked `name_only`.
        match self.name_lookup(q) {
            Ok(Some(album)) => return self.save(album, &key, q),
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
        if spotify {
            // When Spotify had nothing for another track of this album, it
            // won't for this one either: one search per album, not per track.
            let album_key = format!("spotify-name-{}", checksum(alias(q).as_bytes()));
            let missed = self
                .cache
                .lookup(&album_key)
                .is_some_and(|r| r.is_fresh_miss(true) && (!refresh || r.checked_at >= self.started));
            if missed {
                self.log("Spotify: nothing for this album on a recent search; skipped");
            } else {
                match self.spotify_lookup(q, None) {
                    Ok(Some(album)) => return self.save(album, &key, q),
                    Ok(None) => {
                        let _ = self.cache.save_lookup(&album_key, None, &alias(q), true);
                    }
                    Err(e) => errors.push(format!("Spotify: {e}")),
                }
            }
        }
        let searched = if spotify { "Spotify, iTunes or Deezer" } else { "iTunes or Deezer" };
        if errors.is_empty() {
            let _ = self.cache.save_lookup(&key, None, &format!("{} - {}", alias(q), q.title), spotify);
            not_found(format!("no exact match by name on {searched}"))
        } else {
            not_found(format!("no exact match by name on {searched} ({})", errors.join("; ")))
        }
    }

    /// Search iTunes, then Deezer, for an album whose name and artist match the
    /// entry's exactly and that contains the track. The recording must not be
    /// much longer than the track. There is no cover to compare, so the result
    /// is marked `name_only`.
    fn name_lookup(&mut self, q: &Query) -> Result<Option<AlbumInfo>, String> {
        let artist = pick_artist(q);
        let clean = strip_brackets(&strip_store_suffix(q.album));
        let mut queries = vec![format!("{artist} {}", q.album), format!("{artist} {clean}")];
        queries.dedup();

        let want_artists: Vec<String> =
            [q.artist, q.album_artist].iter().map(|a| normalize(a)).filter(|a| !a.is_empty()).collect();
        let mut errors = Vec::new();
        let mut seen = HashSet::new();

        for source in [Source::ITunes, Source::Deezer] {
            for query in &queries {
                let found = match source {
                    Source::ITunes => self.search_itunes(query),
                    _ => self.search_deezer(query),
                };
                let candidates = match found {
                    Ok(c) => c,
                    Err(e) => {
                        errors.push(format!("{}: {e}", source.name()));
                        break;
                    }
                };
                for cand in candidates {
                    if !same_album(&cand.album, q.album)
                        || !want_artists.contains(&normalize(&cand.artist))
                        || !seen.insert((source.slug(), cand.id.clone()))
                    {
                        continue;
                    }
                    let label = format!("{}: {} - {}", source.name(), cand.artist, cand.album);
                    let mut album = match self.details(&cand, q.title) {
                        Ok(a) => a,
                        Err(e) => {
                            errors.push(format!("{}: album details failed: {e}", source.name()));
                            continue;
                        }
                    };
                    let Some(track) = album.find_track(q.title, q.duration) else {
                        self.log(&format!("{label}: names match, but \"{}\" is not on it", q.title));
                        continue;
                    };
                    if let (Some(ms), Some(d)) = (track.duration_ms, q.duration) {
                        if d > ms as f64 / 1000.0 + 10.0 {
                            self.log(&format!("{label}: the recording is longer than its \"{}\"", track.title));
                            continue;
                        }
                    }
                    self.log(&format!("{label}: names match and the track is on it"));
                    album.name_only = true;
                    if let Ok((thumb, ..)) = self.download_image(&cand.thumb_url) {
                        album.fingerprint = to_hex(&fingerprint(&thumb));
                    }
                    match self.download_image(&cand.full_url) {
                        Ok((img, bytes, format)) => {
                            let ext = if format == ImageFormat::Png { "png" } else { "jpg" };
                            match self.cache.save_artwork(&album.key, ext, &bytes) {
                                Ok(file) => {
                                    album.artwork =
                                        Some(ArtworkInfo { file, width: img.width(), height: img.height() })
                                }
                                Err(e) => err!("warning: {e}"),
                            }
                        }
                        Err(e) => self.log(&format!("{label}: cover download failed: {e}")),
                    }
                    return Ok(Some(album));
                }
            }
        }
        if errors.is_empty() { Ok(None) } else { Err(errors.join("; ")) }
    }

    fn spotify_lookup(&mut self, q: &Query, reference: Option<&DynamicImage>) -> Result<Option<AlbumInfo>, String> {
        let Some(mut client) = self.spotify.take() else { return Ok(None) };
        let result = self.spotify_lookup_with(&mut client, q, reference);
        self.spotify = Some(client);
        result
    }

    /// Search Spotify for the entry's track. With `reference`, accept an album
    /// whose cover matches it; without, require the title, an artist and the
    /// album name to match exactly. Names are compared in each language from
    /// [`spotify::languages`], since Spotify localizes them.
    fn spotify_lookup_with(
        &mut self,
        client: &mut spotify::Client,
        q: &Query,
        reference: Option<&DynamicImage>,
    ) -> Result<Option<AlbumInfo>, String> {
        let title = q.title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let artist = q.artist.trim();
        let mut queries = vec![format!("track:{title} artist:{artist}"), format!("{title} {artist}")];
        if artist.is_empty() {
            queries = vec![title.to_string()];
        }
        let ref_print = reference.map(fingerprint);
        let mut checked = HashSet::new();

        for lang in spotify::languages() {
            for query in &queries {
                let hits = client.search(query, lang.as_deref())?;
                for hit in hits {
                    if !titles_match(&hit.name, title) {
                        continue;
                    }
                    if !checked.insert(hit.album_id.clone()) {
                        continue;
                    }
                    let label = format!("Spotify: {} - {}", hit.artists.join(", "), hit.album_name);
                    match &ref_print {
                        Some(rp) => {
                            // Smallest image that's still big enough to compare.
                            let Some((url, _)) =
                                hit.images.iter().rev().find(|(_, w)| *w >= 64).or(hit.images.first())
                            else {
                                continue;
                            };
                            let thumb = match self.download_image(url) {
                                Ok((img, ..)) => img,
                                Err(e) => {
                                    self.log(&format!("{label}: cover failed: {e}"));
                                    continue;
                                }
                            };
                            let dist = distance(rp, &fingerprint(&thumb));
                            self.log(&format!("{label}: cover difference {dist:.3}"));
                            if dist > MATCH_THRESHOLD {
                                continue;
                            }
                        }
                        None => {
                            let ok = artist_matches(&hit, q) && same_album(&hit.album_name, q.album);
                            self.log(&format!("{label}: {}", if ok { "names match" } else { "names differ" }));
                            if !ok {
                                continue;
                            }
                        }
                    }

                    let mut album = client.album(&hit.album_id, lang.as_deref())?;
                    album.key = format!("spotify-{}", album.id);
                    album.source = "Spotify".into();
                    album.fetched_at = now();
                    album.discs = discs_from_tracks(&album.tracks);
                    if let Some(isrc) = &hit.isrc {
                        if let Some(t) = album.tracks.iter_mut().find(|t| titles_match(&t.title, title)) {
                            t.isrc = Some(isrc.clone());
                        }
                    }
                    self.spotify_artwork(&mut album, &hit, reference);
                    return Ok(Some(album));
                }
            }
        }
        Ok(None)
    }

    /// Set the album's fingerprint and artwork: the largest matching cover from
    /// iTunes or Deezer, else Spotify's own (640px).
    fn spotify_artwork(&mut self, album: &mut AlbumInfo, hit: &Hit, reference: Option<&DynamicImage>) {
        let Some((url, _)) = hit.images.first() else {
            if let Some(r) = reference {
                album.fingerprint = to_hex(&fingerprint(r));
            }
            return;
        };
        let (cover, bytes, format) = match self.download_image(url) {
            Ok(c) => c,
            Err(e) => {
                self.log(&format!("Spotify: cover download failed: {e}"));
                if let Some(r) = reference {
                    album.fingerprint = to_hex(&fingerprint(r));
                }
                return;
            }
        };
        album.fingerprint = to_hex(&fingerprint(reference.unwrap_or(&cover)));
        let (img, bytes, format, from) = match self.larger_cover(&cover, album, hit.isrc.as_deref()) {
            Some((img, bytes, format, from)) => (img, bytes, format, from),
            None => (cover, bytes, format, "Spotify"),
        };
        if reference.is_some_and(|r| img.width() <= r.width()) {
            return; // Not larger than what was recorded.
        }
        self.log(&format!("{from}: using {}x{} cover", img.width(), img.height()));
        let ext = if format == ImageFormat::Png { "png" } else { "jpg" };
        match self.cache.save_artwork(&album.key, ext, &bytes) {
            Ok(file) => album.artwork = Some(ArtworkInfo { file, width: img.width(), height: img.height() }),
            Err(e) => err!("warning: {e}"),
        }
    }

    /// Find a cover larger than `cover` that looks the same: on iTunes by name,
    /// then on Deezer by ISRC.
    fn larger_cover(
        &mut self,
        cover: &DynamicImage,
        album: &AlbumInfo,
        isrc: Option<&str>,
    ) -> Option<(DynamicImage, Vec<u8>, ImageFormat, &'static str)> {
        let print = fingerprint(cover);
        let mut urls: Vec<(String, String, &'static str)> = Vec::new();
        let clean = strip_brackets(&album.title);
        let mut queries = vec![format!("{} {}", album.artist, album.title), format!("{} {clean}", album.artist)];
        queries.dedup();
        for query in &queries {
            if let Ok(mut c) = self.search_itunes(query) {
                c.sort_by(|a, b| {
                    name_score(b, &album.artist, &album.title, &clean)
                        .total_cmp(&name_score(a, &album.artist, &album.title, &clean))
                });
                urls.extend(c.into_iter().take(CANDIDATES_PER_QUERY).map(|c| (c.thumb_url, c.full_url, "iTunes")));
            }
        }
        if let Some(isrc) = isrc {
            if let Ok(t) = self.get_json(&format!("https://api.deezer.com/track/isrc:{isrc}"), &[]) {
                if let (Some(thumb), Some(full)) =
                    (t["album"]["cover_medium"].as_str(), t["album"]["cover_xl"].as_str())
                {
                    urls.push((thumb.to_string(), full.to_string(), "Deezer"));
                }
            }
        }
        let mut seen = HashSet::new();
        for (thumb, full, from) in urls {
            if !seen.insert(full.clone()) {
                continue;
            }
            let Ok((t, ..)) = self.download_image(&thumb) else { continue };
            if distance(&print, &fingerprint(&t)) > MATCH_THRESHOLD {
                continue;
            }
            let Ok((img, bytes, format)) = self.download_image(&full) else { continue };
            if img.width() > cover.width() && distance(&print, &fingerprint(&img)) <= MATCH_THRESHOLD {
                return Some((img, bytes, format, from));
            }
        }
        None
    }

    fn log(&self, msg: &str) {
        if self.verbose {
            out!("      {msg}");
        }
    }

    /// Send all requests, Spotify's included, to a mock server.
    #[cfg(test)]
    pub fn redirect_to(&mut self, base: &str) {
        self.redirect = Some(base.to_string());
        if let Some(c) = self.spotify.as_mut() {
            c.redirect_to(base);
        }
    }

    fn url(&self, url: &str) -> String {
        redirected(self.redirect.as_deref(), url)
    }

    fn get_json(&self, url: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let mut req = self.agent.get(self.url(url));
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
            .get(self.url(url))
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

    // ---- tracks by artist and title ----------------------------------------

    /// Tracks called `title` by `artist` (or `album_artist`), with their
    /// albums, from iTunes and Deezer, or from Spotify when neither has any.
    /// Only the searches' own results are used, so it's one request per
    /// service: no album details or covers are fetched. Results are cached
    /// for 30 days. Returns the matches, and errors from services that failed.
    pub fn search_tracks(
        &mut self,
        artist: &str,
        album_artist: &str,
        title: &str,
        refresh: bool,
    ) -> (Vec<TrackMatch>, Vec<String>) {
        let key = track_search_key(artist, album_artist, title);
        let spotify = self.spotify_ready();
        if !refresh {
            if let Some(s) = self.cache.track_search(&key).filter(|s| s.is_fresh(spotify)) {
                return (s.matches, Vec::new());
            }
        }
        let want: Vec<String> = [artist, album_artist].iter().map(|a| normalize(a)).filter(|a| !a.is_empty()).collect();
        let keep = |m: &TrackMatch| titles_match(&m.title, title) && track_artist_matches(m, &want);
        let mut found = Vec::new();
        let mut errors = Vec::new();
        for source in [Source::ITunes, Source::Deezer] {
            let result = match source {
                Source::ITunes => self.itunes_tracks(artist, title),
                _ => self.deezer_tracks(artist, title),
            };
            match result {
                Ok(f) => found.extend(f.into_iter().filter(keep)),
                Err(e) => errors.push(format!("{}: {e}", source.name())),
            }
        }
        // The title exactly as given first, then versions ("Song (Live)"):
        // both in the list, and as the track listed for an album with both.
        found.sort_by_key(|m| normalize_title(&m.title) != normalize_title(title));
        let mut matches = Vec::new();
        add_track_matches(&mut matches, found.into_iter());
        // Spotify last, and only its search: the results already name the
        // album, so no further requests count against its daily quota.
        let asked_spotify = matches.is_empty() && spotify;
        if asked_spotify {
            if let Some(client) = self.spotify.as_mut() {
                match client.search(&format!("track:{title} artist:{artist}"), None) {
                    Ok(hits) => add_track_matches(&mut matches, hits.iter().map(spotify_track).filter(keep)),
                    Err(e) => errors.push(format!("Spotify: {e}")),
                }
            }
        }
        self.log(&format!("tracks \"{title}\" by {artist}: {} found", matches.len()));
        if errors.is_empty() {
            let search = TrackSearch {
                query: format!("{artist} - {title}"),
                matches: matches.clone(),
                checked_at: now(),
                spotify: asked_spotify,
            };
            if let Err(e) = self.cache.save_track_search(&key, &search) {
                err!("warning: {e}");
            }
        }
        (matches, errors)
    }

    /// The cached result of `search_tracks`, however old.
    pub fn cached_track_search(&self, artist: &str, album_artist: &str, title: &str) -> Option<Vec<TrackMatch>> {
        self.cache.track_search(&track_search_key(artist, album_artist, title)).map(|s| s.matches)
    }

    fn itunes_tracks(&self, artist: &str, title: &str) -> Result<Vec<TrackMatch>, String> {
        let term = format!("{artist} {title}");
        let v = self.itunes("search", &[("term", &term), ("entity", "song"), ("limit", "50")])?;
        Ok(array(&v, "results")
            .filter(|r| r["wrapperType"] == "track")
            .filter_map(|r| {
                let artist = str_of(&r["artistName"]);
                let album_artist = Some(str_of(&r["collectionArtistName"])).filter(|a| !a.is_empty());
                let number = |k: &str| r[k].as_u64().filter(|&n| n > 0).map(|n| n as u32);
                Some(TrackMatch {
                    source: "iTunes".into(),
                    album_id: id_of(&r["collectionId"])?,
                    album_url: r["collectionViewUrl"].as_str().map(|u| u.split('?').next().unwrap_or(u).to_string()),
                    album: str_of(&r["collectionName"]),
                    album_artist: album_artist.unwrap_or_else(|| artist.clone()),
                    title: str_of(&r["trackName"]),
                    artist,
                    track: number("trackNumber"),
                    track_total: number("trackCount"),
                    disc: number("discNumber"),
                    disc_total: number("discCount"),
                    date: r["releaseDate"].as_str().map(|d| d.chars().take(10).collect()),
                    genre: Some(str_of(&r["primaryGenreName"])).filter(|g| !g.is_empty()),
                    isrc: None,
                    // Apple serves the largest size it has, up to the requested one.
                    artwork_url: r["artworkUrl100"]
                        .as_str()
                        .and_then(|u| u.rsplit_once('/'))
                        .map(|(base, _)| format!("{base}/3000x3000bb.jpg")),
                })
            })
            .collect())
    }

    fn deezer_tracks(&self, artist: &str, title: &str) -> Result<Vec<TrackMatch>, String> {
        let q = format!("artist:\"{}\" track:\"{}\"", artist.replace('"', ""), title.replace('"', ""));
        let v = self.get_json("https://api.deezer.com/search/track", &[("q", &q), ("limit", "50")])?;
        if let Some(err) = v.get("error") {
            return Err(format!("API error: {err}"));
        }
        Ok(array(&v, "data")
            .filter_map(|r| {
                let a = &r["album"];
                let id = id_of(&a["id"])?;
                let artist = str_of(&r["artist"]["name"]);
                Some(TrackMatch {
                    source: "Deezer".into(),
                    album_url: Some(format!("https://www.deezer.com/album/{id}")),
                    album_id: id,
                    album: str_of(&a["title"]),
                    // Deezer's track search doesn't give the album's artist.
                    album_artist: artist.clone(),
                    title: str_of(&r["title"]),
                    artist,
                    artwork_url: a["cover_xl"].as_str().map(str::to_string),
                    ..TrackMatch::default()
                })
            })
            .collect())
    }

    fn search_itunes(&self, term: &str) -> Result<Vec<Candidate>, String> {
        let v = self.itunes(
            "search",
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
        // MusicBrainz allows each IP about one request a second on average
        // (and all clients together about 300). Over either limit, it answers
        // 503 to every request until the rate drops, so each retry waits
        // longer.
        const GAPS_MS: [u64; 4] = [1100, 3000, 6000, 12000];
        for (attempt, gap) in GAPS_MS.into_iter().enumerate() {
            if let Some(last) = self.last_musicbrainz {
                std::thread::sleep(Duration::from_millis(gap).saturating_sub(last.elapsed()));
            }
            self.last_musicbrainz = Some(Instant::now());
            match self.get_json(url, query) {
                Err(e) if attempt + 1 < GAPS_MS.len() && e.contains("503") => continue,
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
        let v = self.itunes(
            "lookup",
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
                    artists: Vec::new(),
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
                    artists: Vec::new(),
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
            let want = normalize_title(title);
            array(r, "media").any(|m| array(m, "tracks").any(|t| normalize_title(t["title"].as_str().unwrap_or("")) == want))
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
                    artists: array_of(&t["artist-credit"]).map(|c| str_of(&c["name"])).filter(|n| !n.is_empty()).collect(),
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

/// An AlbumInfo with every field empty.
pub fn empty_album() -> AlbumInfo {
    AlbumInfo::empty()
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
            name_only: false,
            fetched_at: 0,
            isrcs_checked_at: None,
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

/// "Retox - EP" -> "Retox". The iTunes Store adds " - EP" and " - Single" to
/// album names; other services usually don't.
pub fn strip_store_suffix(album: &str) -> String {
    let t = album.trim();
    for suffix in [" - EP", " - Single"] {
        // `get` rather than indexing: the cut may fall inside a multi-byte
        // character, as in Japanese names.
        let cut = t.len().saturating_sub(suffix.len());
        if cut > 0 && t.get(cut..).is_some_and(|end| end.eq_ignore_ascii_case(suffix)) {
            return t[..cut].trim_end().to_string();
        }
    }
    t.to_string()
}

/// Album names that match exactly, apart from case, punctuation and the
/// iTunes Store's " - EP"/" - Single" suffix.
fn same_album(a: &str, b: &str) -> bool {
    normalize(a) == normalize(b) || normalize(&strip_store_suffix(a)) == normalize(&strip_store_suffix(b))
}

/// Whether one of the hit's artists (or all of them together) is the entry's
/// artist or album artist.
fn artist_matches(hit: &Hit, q: &Query) -> bool {
    let want: Vec<String> = [q.artist, q.album_artist]
        .iter()
        .map(|a| normalize(a))
        .filter(|a| !a.is_empty())
        .collect();
    let mut have: Vec<String> = hit.artists.iter().chain(&hit.album_artists).map(|a| normalize(a)).collect();
    have.push(normalize(&hit.artists.join(", ")));
    want.iter().any(|w| have.contains(w))
}

pub(crate) fn track_search_key(artist: &str, album_artist: &str, title: &str) -> String {
    let what = format!("{}|{}|{}", normalize(artist), normalize(album_artist), normalize(title));
    format!("tracks-{}", checksum(what.as_bytes()))
}

/// A Spotify search hit as a track match. Its album's track count isn't
/// known without another request, so it's left out.
fn spotify_track(hit: &Hit) -> TrackMatch {
    TrackMatch {
        source: "Spotify".into(),
        album_id: hit.album_id.clone(),
        album_url: Some(format!("https://open.spotify.com/album/{}", hit.album_id)),
        album: hit.album_name.clone(),
        album_artist: hit.album_artists.join(", "),
        title: hit.name.clone(),
        artist: hit.artists.join(", "),
        track: hit.track_number,
        disc: hit.disc_number,
        date: hit.release_date.clone(),
        isrc: hit.isrc.clone(),
        artwork_url: hit.images.first().map(|(url, _)| url.clone()),
        ..TrackMatch::default()
    }
}

/// Whether one of the track's artists, or its album's, is one of `want`
/// (normalized). Lists are split on the usual separators, so "Nanahira" is
/// one of "Cherry Brown & Nanahira" and "K'naan feat. Nikki Yanofsky".
fn track_artist_matches(m: &TrackMatch, want: &[String]) -> bool {
    let mut have = Vec::new();
    for list in [&m.artist, &m.album_artist] {
        have.push(normalize(list));
        let mut parts = vec![list.to_lowercase()];
        for sep in [", ", ",", " & ", " and ", " feat. ", " feat ", " ft. ", " featuring ", " with ", " x ", " / "] {
            parts = parts.iter().flat_map(|p| p.split(sep).map(str::to_string).collect::<Vec<_>>()).collect();
        }
        have.extend(parts.iter().map(|p| normalize(p)));
    }
    want.iter().any(|w| have.contains(w))
}

/// Add matches not already listed: each album once, by service and ID, and by
/// album artist and name (the first service wins).
fn add_track_matches(list: &mut Vec<TrackMatch>, found: impl Iterator<Item = TrackMatch>) {
    for m in found {
        let dup = list.iter().any(|x| {
            (x.source == m.source && x.album_id == m.album_id)
                || alias_of(&x.album_artist, &x.album) == alias_of(&m.album_artist, &m.album)
        });
        if !dup {
            list.push(m);
        }
    }
}

fn alias_of(artist: &str, album: &str) -> String {
    format!("{}|{}", normalize(artist), normalize(album))
}

/// Normalized "album artist|album" key for an entry. Uses the album artist,
/// even "Various Artists", so every track of a compilation has the same key.
pub fn alias(q: &Query) -> String {
    let album = if q.album.trim().is_empty() { q.title } else { q.album };
    let artist = if q.album_artist.trim().is_empty() { q.artist } else { q.album_artist };
    alias_of(artist, album)
}

/// The key used before compilations were keyed by album artist (the track
/// artist for "Various Artists"); still matched so older cache entries work.
fn legacy_alias(q: &Query) -> String {
    let album = if q.album.trim().is_empty() { q.title } else { q.album };
    alias_of(pick_artist(q), album)
}

/// Whether the cached album was found under this entry's names before.
fn known_as(a: &AlbumInfo, q: &Query) -> bool {
    let (now, legacy) = (alias(q), legacy_alias(q));
    let own = alias_of(&a.artist, &a.title);
    a.aliases.iter().any(|x| *x == now || *x == legacy) || own == now || own == legacy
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

/// `url` sent to `base` instead, if set: "https://api.deezer.com/x" becomes
/// "http://127.0.0.1:1234/api.deezer.com/x".
pub fn redirected(base: Option<&str>, url: &str) -> String {
    match (base, url.strip_prefix("https://")) {
        (Some(b), Some(rest)) => format!("{b}/{rest}"),
        _ => url.to_string(),
    }
}

/// Record the result of searching for the artist `key` (`spotify`: whether
/// Spotify was among the sources asked), along with every artist name the
/// searches returned.
fn remember_artists(
    names: &mut BTreeMap<String, ArtistRecord>,
    key: String,
    found: bool,
    spotify: bool,
    seen: &[String],
    checked_at: u64,
) {
    for n in seen {
        let k = normalize(n);
        if !k.is_empty() {
            names.insert(k, ArtistRecord { found: true, spotify, checked_at });
        }
    }
    names.insert(key, ArtistRecord { found, spotify, checked_at });
}

/// Artist names in a MusicBrainz artist search result, with their aliases.
/// Search hints (common misspellings) aren't names.
fn musicbrainz_artist_names(v: &Value) -> Vec<String> {
    let mut names = Vec::new();
    for a in array(v, "artists") {
        names.push(str_of(&a["name"]));
        for alias in array(a, "aliases").filter(|al| al["type"] != "Search hint") {
            names.push(str_of(&alias["name"]));
        }
    }
    names.retain(|n| !n.is_empty());
    names
}

fn found_text(found: bool) -> &'static str {
    if found { "found" } else { "not found" }
}

/// The splitting behind `Fetcher::split_artist_list`, with `exists` telling
/// whether a name is an artist.
fn split_known_artists(
    s: &str,
    mut exists: impl FnMut(&str) -> Result<bool, String>,
) -> Result<Option<Vec<String>>, String> {
    let parts: Vec<&str> = s.split(", ").map(str::trim).collect();
    if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
        return Ok(None);
    }
    let mut names = Vec::new();
    let mut i = 0;
    while i < parts.len() {
        let mut next = None;
        for j in (i + 1..=parts.len()).rev() {
            let candidate = parts[i..j].join(", ");
            if exists(&candidate)? {
                names.push(candidate);
                next = Some(j);
                break;
            }
        }
        match next {
            Some(j) => i = j,
            None => return Ok(None),
        }
    }
    Ok((names.len() >= 2).then_some(names))
}

/// Track titles that are the same, ignoring a bracketed suffix on one side
/// ("Song" and "Song (Remastered)").
fn titles_match(a: &str, b: &str) -> bool {
    normalize_title(a) == normalize_title(b)
        || normalize_title(&strip_brackets(a)) == normalize_title(&strip_brackets(b))
}

fn aspect(img: &DynamicImage) -> f32 {
    img.width() as f32 / img.height().max(1) as f32
}

/// An image's fingerprint as the cache stores it, for tests.
#[cfg(test)]
pub fn fingerprint_hex(bytes: &[u8]) -> Option<String> {
    Some(to_hex(&fingerprint(&image::load_from_memory(bytes).ok()?)))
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
    fn artist_matching() {
        let hit = Hit {
            name: "T".into(),
            artists: vec!["Cherry Brown".into(), "Nanahira".into()],
            album_id: "1".into(),
            album_name: "A".into(),
            album_artists: vec!["Cherry Brown".into()],
            isrc: None,
            images: vec![],
            track_number: None,
            disc_number: None,
            release_date: None,
        };
        let q = |artist, album_artist| Query { artist, album_artist, album: "A", title: "T", duration: None };
        assert!(artist_matches(&hit, &q("Cherry Brown, Nanahira", "")));
        assert!(artist_matches(&hit, &q("Nanahira", "")));
        assert!(artist_matches(&hit, &q("Someone", "Cherry Brown")));
        assert!(!artist_matches(&hit, &q("Someone Else", "Various Artists")));
    }

    #[test]
    fn store_suffixes_dont_block_album_matches() {
        assert_eq!(strip_store_suffix("Retox - EP"), "Retox");
        assert_eq!(strip_store_suffix("Song - Single"), "Song");
        assert_eq!(strip_store_suffix("EP"), "EP");
        assert!(same_album("Retox - EP", "Retox"));
        assert!(same_album("RETOX", "Retox - ep"));
        assert!(!same_album("Retox - EP", "Retox Deluxe"));
    }

    #[test]
    fn store_suffix_with_non_ascii_names() {
        assert_eq!(strip_store_suffix("ポジティ部vsネガティ部"), "ポジティ部vsネガティ部");
        assert_eq!(strip_store_suffix("ナーヴ・インパルス - EP"), "ナーヴ・インパルス");
        assert_eq!(strip_store_suffix("ポ"), "ポ");
        assert_eq!(strip_store_suffix("Offer - Single"), "Offer");
    }

    #[test]
    fn splits_artist_lists_longest_first() {
        let known = ["Earth", "Earth, Wind & Fire", "Neko Hacker", "Rika", "Tyler, The Creator", "Ferst", "Nila"];
        let mut asked = Vec::new();
        let mut split = |s: &str| {
            split_known_artists(s, |n| {
                asked.push(n.to_string());
                Ok(known.contains(&n))
            })
            .unwrap()
        };
        assert_eq!(split("Earth, Wind & Fire"), None, "one artist");
        assert_eq!(split("Earth, Wind & Fire, Neko Hacker").unwrap(), ["Earth, Wind & Fire", "Neko Hacker"]);
        assert_eq!(split("Tyler, The Creator, Rika").unwrap(), ["Tyler, The Creator", "Rika"]);
        assert_eq!(split("Ferst, Nila").unwrap(), ["Ferst", "Nila"]);
        assert_eq!(split("Ferst, Unknown Person"), None, "every piece must be an artist");
        assert_eq!(split("Neko Hacker"), None);
        assert!(!asked.contains(&"Wind & Fire".to_string()), "never cut through a known name");
        assert!(split_known_artists("A, B", |_| Err("offline".into())).is_err());
    }

    #[test]
    fn remembers_every_artist_a_search_returns() {
        let mut names = BTreeMap::new();
        let seen = ["Pure 100%".to_string(), "Cenji".to_string(), "juu".to_string()];
        remember_artists(&mut names, normalize("Pure 100%, Cenji, juu"), false, true, &seen, 5);
        assert!(!names[&normalize("Pure 100%, Cenji, juu")].found);
        assert!(names[&normalize("Cenji")].found && names[&normalize("juu")].found);
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn reads_musicbrainz_artist_names_and_aliases() {
        let v: Value = serde_json::from_str(
            r#"{"artists": [
                {"name": "Earth, Wind & Fire", "aliases": [
                    {"name": "EWF", "type": "Artist name"},
                    {"name": "Earth Wind and Fyre", "type": "Search hint"}]},
                {"name": "しゃろう", "aliases": [{"name": "Sharou", "type": null}]},
                {"name": ""}
            ]}"#,
        )
        .unwrap();
        assert_eq!(musicbrainz_artist_names(&v), ["Earth, Wind & Fire", "EWF", "しゃろう", "Sharou"]);
    }

    #[test]
    #[ignore = "uses the network"]
    fn live_musicbrainz_artist_split() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-mbartists-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = Fetcher::new(Cache::new(dir.clone()), true, None);
        assert_eq!(f.split_artist_list("Earth, Wind & Fire, Neko Hacker").unwrap(), ["Earth, Wind & Fire", "Neko Hacker"]);
        assert_eq!(f.split_artist_list("Pure 100%, Cenji, juu").unwrap(), ["Pure 100%", "Cenji", "juu"]);
        assert_eq!(f.split_artist_list("Earth, Wind & Fire"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Set TRACKSPLITTER_TEST_CACHE to a directory holding a copy of the
    /// Spotify credentials file; the cache and request log are written there.
    #[test]
    #[ignore = "uses the network and Spotify"]
    fn live_spotify_artist_checks() {
        let Ok(dir) = std::env::var("TRACKSPLITTER_TEST_CACHE") else { return };
        let dir = std::path::PathBuf::from(dir);
        let Ok(spotify::Status::Ready(creds)) = spotify::load_or_create(&dir) else { panic!("no credentials") };
        let log = dir.join(spotify::REQUEST_LOG);
        let spotify_requests = || std::fs::read_to_string(&log).map_or(0, |t| t.lines().count());
        let mut f = Fetcher::new(Cache::new(dir.clone()), true, Some(creds));

        // MusicBrainz knows both: no Spotify requests.
        let before = spotify_requests();
        assert_eq!(f.split_artist_list("Neko Hacker, Rika").unwrap(), ["Neko Hacker", "Rika"]);
        assert_eq!(spotify_requests(), before, "MusicBrainz alone should have split it");

        // A name MusicBrainz doesn't have goes to Spotify.
        let before = spotify_requests();
        let found = f.artist_exists("Pure 100%, Cenji, juu", true).unwrap();
        eprintln!("whole list on Spotify: {found}; requests: {}", spotify_requests() - before);
        assert!(spotify_requests() > before, "Spotify should have been asked");
        let names = Cache::new(dir.clone()).artist_names();
        let rec = names[&normalize("Pure 100%, Cenji, juu")];
        assert!(rec.spotify, "the miss should be marked as checked on Spotify");
        eprintln!("artists.json now has {} names", names.len());
        assert!(f.spotify_blocked_until().is_none(), "Spotify is rate limiting again");
    }

    // ---- against a mock server ------------------------------------------

    use crate::mock::{self, MockServer, Reply};

    const TOKEN: &str = r#"{"access_token":"t","expires_in":3600}"#;

    /// A Fetcher with Spotify set up, sending everything to `server`, with
    /// a fresh cache.
    fn mock_fetcher(server: &MockServer, name: &str) -> (Fetcher, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tracksplitter-mock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let creds = Credentials { client_id: "id".into(), client_secret: "secret".into() };
        let mut f = Fetcher::new(Cache::new(dir.clone()), false, Some(creds));
        f.redirect_to(&server.base);
        f.set_spotify_interval(Duration::ZERO);
        (f, dir)
    }

    /// A query parameter of a decoded request path.
    fn param<'a>(path: &'a str, name: &str) -> &'a str {
        let query = path.split_once('?').map_or("", |(_, q)| q);
        query.split('&').find_map(|kv| kv.strip_prefix(name)?.strip_prefix('=')).unwrap_or("")
    }

    /// Answers for a world where nobody has anything.
    fn empty(path: &str) -> Option<Reply> {
        Some(if path.starts_with("/accounts.spotify.com/") {
            mock::ok(TOKEN)
        } else if path.starts_with("/api.spotify.com/v1/search") {
            mock::ok(r#"{"tracks":{"items":[]},"artists":{"items":[]}}"#)
        } else if path.starts_with("/itunes.apple.com/") {
            mock::ok(r#"{"resultCount":0,"results":[]}"#)
        } else if path.starts_with("/api.deezer.com/search") {
            mock::ok(r#"{"data":[]}"#)
        } else if path.starts_with("/musicbrainz.org/ws/2/artist") {
            mock::ok(r#"{"artists":[]}"#)
        } else {
            return None;
        })
    }

    fn query<'a>(album: &'a str, title: &'a str) -> Query<'a> {
        Query { artist: "Nobody", album_artist: "Nobody", album, title, duration: None }
    }

    const ITUNES_SONGS: &str = r#"{"resultCount":5,"results":[
        {"wrapperType":"track","kind":"song","collectionId":11,"trackName":"Wavin' Flag (Coca-Cola Celebration Mix)",
         "artistName":"K'naan","collectionName":"Troubadour","trackNumber":16,"trackCount":17},
        {"wrapperType":"track","kind":"song","collectionId":11,"trackName":"Wavin' Flag","artistName":"K'naan",
         "collectionName":"Troubadour","collectionViewUrl":"https://music.apple.com/us/album/troubadour/11?uo=4",
         "artworkUrl100":"https://is1.mzstatic.com/image/thumb/a/b/100x100bb.jpg","trackNumber":7,"trackCount":17,
         "discNumber":1,"discCount":1,"releaseDate":"2009-01-01T08:00:00Z","primaryGenreName":"Hip-Hop/Rap"},
        {"wrapperType":"track","kind":"song","collectionId":12,"trackName":"Wavin' Flag (Celebration Mix)",
         "artistName":"K'naan","collectionName":"Hits 2010","collectionArtistName":"Various Artists",
         "artworkUrl100":"https://is1.mzstatic.com/image/thumb/c/d/100x100bb.jpg","trackNumber":3,"trackCount":20,
         "discNumber":2,"discCount":2},
        {"wrapperType":"track","kind":"song","collectionId":13,"trackName":"Wavin' Flag","artistName":"Someone Else",
         "collectionName":"Covers"},
        {"wrapperType":"track","kind":"song","collectionId":14,"trackName":"Take a Minute","artistName":"K'naan",
         "collectionName":"Troubadour"}]}"#;

    const DEEZER_TRACKS: &str = r#"{"data":[
        {"title":"Wavin' Flag","artist":{"name":"K'naan"},"album":{"id":21,"title":"Troubadour","cover_xl":"https://d/1.jpg"}},
        {"title":"Wavin' Flag","artist":{"name":"K'naan feat. Will.i.am"},"album":{"id":22,"title":"Wavin' Flag","cover_xl":"https://d/2.jpg"}}]}"#;

    #[test]
    fn searches_tracks_by_artist_and_title_without_album_details() {
        let server = MockServer::start(|p| {
            if p.starts_with("/itunes.apple.com/search") && param(p, "entity") == "song" {
                mock::ok(ITUNES_SONGS)
            } else if p.starts_with("/api.deezer.com/search/track") {
                mock::ok(DEEZER_TRACKS)
            } else {
                empty(p).unwrap_or_else(mock::not_found)
            }
        });
        let (mut f, dir) = mock_fetcher(&server, "tracks");
        let (found, errors) = f.search_tracks("K'naan", "", "Wavin' Flag", false);
        assert!(errors.is_empty(), "{errors:?}");
        let albums: Vec<(&str, &str)> = found.iter().map(|m| (m.source.as_str(), m.album.as_str())).collect();
        assert_eq!(
            albums,
            [("iTunes", "Troubadour"), ("Deezer", "Wavin' Flag"), ("iTunes", "Hits 2010")],
            "other artists and titles left out, Deezer's Troubadour listed once, the exact title before a mix"
        );
        let first = &found[0];
        assert_eq!(first.artwork_url.as_deref(), Some("https://is1.mzstatic.com/image/thumb/a/b/3000x3000bb.jpg"));
        assert_eq!(first.album_url.as_deref(), Some("https://music.apple.com/us/album/troubadour/11"));
        assert_eq!((first.track, first.track_total, first.date.as_deref()), (Some(7), Some(17), Some("2009-01-01")));
        assert_eq!(found[2].album_artist, "Various Artists");
        assert_eq!(found[1].artwork_url.as_deref(), Some("https://d/2.jpg"));
        assert_eq!(server.requests().len(), 2, "one search each, no album details or covers: {:?}", server.requests());

        let again = f.search_tracks("K'naan", "", "Wavin' Flag", false).0;
        assert_eq!(again, found);
        assert_eq!(server.requests().len(), 2, "cached");
        assert_eq!(f.cached_track_search("K'naan", "", "Wavin' Flag"), Some(found));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn track_search_asks_spotify_only_when_nothing_else_has_it_and_only_searches() {
        let server = MockServer::start(|p| {
            if p.starts_with("/api.spotify.com/v1/search") && param(p, "type") == "track" {
                mock::ok(
                    r#"{"tracks":{"items":[{"name":"Only Here","artists":[{"name":"Indie"}],"track_number":2,
                    "disc_number":1,"external_ids":{"isrc":"XX1"},"album":{"id":"sp1","name":"Rare",
                    "artists":[{"name":"Indie"}],"release_date":"2021-05-05","total_tracks":9,
                    "images":[{"url":"https://i.scdn.co/big","width":640},{"url":"https://i.scdn.co/small","width":64}]}}]}}"#,
                )
            } else {
                empty(p).unwrap_or_else(mock::not_found)
            }
        });
        let (mut f, dir) = mock_fetcher(&server, "tracks-spotify");
        let (found, errors) = f.search_tracks("Indie", "", "Only Here", false);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(found.len(), 1);
        let m = &found[0];
        assert_eq!((m.source.as_str(), m.album.as_str(), m.isrc.as_deref()), ("Spotify", "Rare", Some("XX1")));
        assert_eq!((m.track, m.track_total, m.date.as_deref()), (Some(2), None, Some("2021-05-05")));
        assert_eq!(m.artwork_url.as_deref(), Some("https://i.scdn.co/big"));
        let spotify: Vec<String> =
            server.requests().into_iter().filter(|r| r.starts_with("/api.spotify.com")).collect();
        assert_eq!(spotify.len(), 1, "one search, nothing else: {spotify:?}");

        // With iTunes or Deezer finding it, Spotify isn't asked.
        let server = MockServer::start(|p| {
            if p.starts_with("/api.deezer.com/search/track") {
                mock::ok(DEEZER_TRACKS)
            } else {
                empty(p).unwrap_or_else(mock::not_found)
            }
        });
        let (mut f, dir2) = mock_fetcher(&server, "tracks-no-spotify");
        assert!(!f.search_tracks("K'naan", "", "Wavin' Flag", false).0.is_empty());
        assert_eq!(server.count("/api.spotify.com"), 0);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&dir2).unwrap();
    }

    #[test]
    fn name_lookup_asks_spotify_last_and_once_per_album() {
        let server = MockServer::start(|p| empty(p).unwrap_or_else(mock::not_found));
        let (mut f, dir) = mock_fetcher(&server, "per-album");
        let searches = || server.count("/api.spotify.com/v1/search");

        assert!(matches!(f.lookup_by_name(&query("No Such Album", "One"), false), Outcome::NotFound { .. }));
        let reqs = server.requests();
        let first_spotify = reqs.iter().position(|r| r.starts_with("/api.spotify.com")).expect("Spotify not asked");
        for host in ["/itunes.apple.com/", "/api.deezer.com/"] {
            assert!(reqs[..first_spotify].iter().any(|r| r.starts_with(host)), "{host} should come before Spotify");
        }
        let per_track = searches();
        assert!(per_track > 0);

        // Other tracks of the album don't search Spotify again, even with
        // --refresh-lookup, but still try iTunes and Deezer.
        let itunes = server.count("/itunes.apple.com/");
        f.lookup_by_name(&query("No Such Album", "Two"), false);
        f.lookup_by_name(&query("No Such Album", "Three"), true);
        assert_eq!(searches(), per_track);
        assert!(server.count("/itunes.apple.com/") > itunes);

        // Another album does.
        f.lookup_by_name(&query("Another Album", "One"), false);
        assert_eq!(searches(), 2 * per_track);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn name_lookup_skips_spotify_when_itunes_matches() {
        let server = MockServer::start(|p| {
            if p.starts_with("/itunes.apple.com/search") {
                mock::ok(
                    r#"{"resultCount":1,"results":[{"collectionId":7,"artistName":"Nobody",
                        "collectionName":"Real Album","artworkUrl100":"https://img.example/a/100x100bb.jpg"}]}"#,
                )
            } else if p.starts_with("/itunes.apple.com/lookup") {
                mock::ok(
                    r#"{"resultCount":2,"results":[
                        {"wrapperType":"collection","collectionName":"Real Album","artistName":"Nobody"},
                        {"wrapperType":"track","trackNumber":1,"trackName":"One","discNumber":1,"trackCount":1}]}"#,
                )
            } else {
                empty(p).unwrap_or_else(mock::not_found)
            }
        });
        let (mut f, dir) = mock_fetcher(&server, "itunes-first");
        let Outcome::Found { album, .. } = f.lookup_by_name(&query("Real Album", "One"), false) else {
            panic!("not found: {:?}", server.requests());
        };
        assert!(album.name_only);
        assert_eq!(server.count("/api.spotify.com"), 0);
        assert_eq!(server.count("/accounts.spotify.com"), 0, "no Spotify login either");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn spotify_quota_exceeded_stops_spotify_and_is_remembered() {
        let server = MockServer::start(|p| {
            if p.starts_with("/api.spotify.com/") {
                (
                    429,
                    vec![("Retry-After".into(), "81183".into())],
                    r#"{"error":{"status":429,"message":"Too many requests","reason":"QUOTA_EXCEEDED"}}"#.into(),
                )
            } else {
                empty(p).unwrap_or_else(mock::not_found)
            }
        });
        let (mut f, dir) = mock_fetcher(&server, "quota");
        let Outcome::NotFound { reason } = f.lookup_by_name(&query("No Such Album", "One"), false) else {
            panic!("found");
        };
        assert!(reason.contains("quota exceeded"), "{reason}");
        assert_eq!(server.count("/api.spotify.com"), 1, "no retry after a long 429");
        assert!(f.spotify_blocked_until().is_some_and(|t| t >= now() + 81_000));
        assert_eq!(f.spotify_block_reason(), Some("QUOTA_EXCEEDED"));

        // Later lookups, and later runs, leave Spotify alone.
        f.lookup_by_name(&query("Another Album", "One"), false);
        let mut later = Fetcher::new(Cache::new(dir.clone()), false, Some(Credentials::default()));
        later.redirect_to(&server.base);
        assert_eq!(later.spotify_block_reason(), Some("QUOTA_EXCEEDED"));
        later.lookup_by_name(&query("Third Album", "One"), false);
        assert_eq!(server.count("/api.spotify.com"), 1);

        // A miss that ran into the limit isn't remembered as a Spotify miss.
        let skipped = std::fs::read_dir(dir.join("lookups")).unwrap().flatten().any(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("spotify-name-")
        });
        assert!(!skipped);

        let log = std::fs::read_to_string(dir.join(spotify::REQUEST_LOG)).unwrap();
        let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!((last["status"].as_u64(), last["retryAfter"].as_u64()), (Some(429), Some(81183)));
        assert_eq!(last["reason"], "QUOTA_EXCEEDED");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn artist_lists_are_split_on_musicbrainz_before_spotify() {
        let mb = ["Neko Hacker", "Rika", "Ferst"];
        let server = MockServer::start(move |p| {
            if p.starts_with("/musicbrainz.org/ws/2/artist") {
                // query = artist:"X" OR alias:"X"
                let name = param(p, "query").split('"').nth(1).unwrap_or("");
                let hits = if mb.contains(&name) { format!(r#"[{{"name":"{name}"}}]"#) } else { "[]".into() };
                mock::ok(format!(r#"{{"artists":{hits}}}"#))
            } else if p.starts_with("/api.spotify.com/v1/search") && param(p, "q") == "Nila" {
                mock::ok(r#"{"artists":{"items":[{"name":"Nila"}]}}"#)
            } else {
                empty(p).unwrap_or_else(mock::not_found)
            }
        });
        let (mut f, dir) = mock_fetcher(&server, "artists");

        // MusicBrainz knows both: Spotify isn't asked.
        assert_eq!(f.split_artist_list("Neko Hacker, Rika").unwrap(), ["Neko Hacker", "Rika"]);
        assert_eq!(server.count("/api.spotify.com"), 0);

        // MusicBrainz lacks Nila: Spotify fills in, but isn't asked about
        // names MusicBrainz already confirmed.
        assert_eq!(f.split_artist_list("Ferst, Nila").unwrap(), ["Ferst", "Nila"]);
        let asked: Vec<String> = server
            .requests()
            .iter()
            .filter(|r| r.starts_with("/api.spotify.com/v1/search"))
            .map(|r| param(r, "q").to_string())
            .collect();
        assert!(asked.iter().all(|q| q == "Ferst, Nila" || q == "Nila"), "{asked:?}");
        assert!(asked.contains(&"Nila".to_string()));

        // Everything's cached now.
        let before = server.requests().len();
        assert_eq!(f.split_artist_list("Ferst, Nila").unwrap(), ["Ferst", "Nila"]);
        assert_eq!(server.requests().len(), before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn track_titles_match_despite_suffixes() {
        assert!(titles_match("Zero Talking", "zero talking"));
        assert!(titles_match("Suite, Pt. 2", "Suite, Part 2"));
        assert!(titles_match("Song (Remastered)", "Song"));
        assert!(!titles_match("Song", "Other Song"));
    }

    #[test]
    fn hex_round_trip() {
        let b = vec![0, 15, 16, 255];
        assert_eq!(from_hex(&to_hex(&b)).unwrap(), b);
        assert!(from_hex("zz").is_none());
    }

    /// Live check of Spotify with recorded artwork as the proof. Needs Spotify
    /// credentials in the default cache and TRACKSPLITTER_TEST_ART pointing at
    /// the recorded artwork of "Sharou - Lo-fi shojo wa kyomo nebusoku".
    #[test]
    #[ignore = "needs network and Spotify credentials"]
    fn live_spotify_with_artwork() {
        let Ok(art) = std::env::var("TRACKSPLITTER_TEST_ART") else { return };
        let Some(Ok(spotify::Status::Ready(creds))) = Cache::default_dir().map(|d| spotify::load_or_create(&d))
        else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("tracksplitter-test-sp-{}", std::process::id()));
        let mut f = Fetcher::new(Cache::new(dir.clone()), true, Some(creds));
        let reference = image::open(&art).unwrap();
        let q = Query {
            artist: "Sharou",
            album_artist: "Sharou",
            album: "Lo-fi shojo wa kyomo nebusoku",
            title: "Lo-fi shojo wa kyomo nebusoku",
            duration: None,
        };
        let album = f.spotify_lookup(&q, Some(&reference)).unwrap().expect("no match");
        out!("{} {} - {}: {:?}", album.key, album.artist, album.title, album.artwork);
        assert!(album.find_track(q.title, None).is_some());
        assert!(album.artwork.is_some_and(|a| a.width > reference.width()));

        // A different track's artwork must not match.
        let wrong = DynamicImage::new_rgb8(300, 300);
        assert!(f.spotify_lookup(&q, Some(&wrong)).unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Live check of each source's search and album details: `cargo test -- --ignored`
    #[test]
    #[ignore = "needs network"]
    fn live_sources() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-test-{}", std::process::id()));
        let mut f = Fetcher::new(Cache::new(dir), true, None);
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
            out!(
                "{}: {} - {}: {} discs, {} tracks, Possum Springs = {:?}",
                album.source, album.artist, album.title, album.disc_count(), album.tracks.len(),
                track.map(|t| (t.disc, t.number, album.track_count(t.disc)))
            );
            assert!(!album.tracks.is_empty());
        }
    }
}
