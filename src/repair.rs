//! Repair mode: fill in missing metadata of existing audio files.
//!
//! Each file's album is identified from, in order: the cache (by embedded
//! cover, then by name), Apple's IDs (the `plID` album ID in iTunes Store
//! files, or the `cnID` track ID that iTunes Match downloads carry), then
//! online by its embedded cover (verified the same way as recorded artwork),
//! then online by its names. The cache comes first because it holds what
//! TrackSplitter originally found, including ISRC and barcode, which Apple
//! doesn't provide. Then the tags the file
//! lacks are added: track and disc numbers, release date, genre, copyright,
//! ISRC, label, barcode, album artist and the cover.
//!
//! Tags are edited with lofty without re-encoding. For .m4a and .mp3 the
//! format's own tag is split into what lofty understands and everything else,
//! edited, and merged back, so atoms and frames lofty doesn't know (Apple's
//! IDs, purchase info, ...) are kept as they were.

use crate::artwork::Scaler;
use crate::cache::{self, checksum, AlbumInfo, Cache};
use crate::lookup::{self, Fetcher, Outcome, Query};
use crate::silence;
use crate::{build_tags, make_fetcher, Common, Entry, Matched, Report};
use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::mp4::{Atom, AtomData, AtomIdent, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::{ItemValue, Tag, TagItem, TagType};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

#[derive(clap::Args, Debug)]
#[group(id = "destination", required = true, multiple = false, args = ["output", "in_place"])]
pub struct RepairArgs {
    /// Audio files, or folders to search for .m4a, .mp3 and .flac files
    #[arg(required = true)]
    paths: Vec<PathBuf>,

    /// Write repaired copies to this folder; folders keep their structure
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Edit the files themselves instead of writing copies
    #[arg(long)]
    in_place: bool,

    /// Also replace values the files already have. A cover is only replaced
    /// by a larger one.
    #[arg(long)]
    overwrite_tags: bool,

    /// Keep the purchaser's Apple ID email and name in .m4a files. By default
    /// they're removed: the apID and ownr tags, and the purchase-info box
    /// (pinf or sinf) iTunes Store purchases keep in the audio track, which
    /// holds the buyer's name and account ID.
    #[arg(long)]
    keep_purchase_info: bool,

    /// Don't decode each file's audio to check it isn't damaged and has no
    /// dropouts. Files with purchase info to remove are still checked.
    #[arg(long)]
    no_decode_check: bool,

    /// ffmpeg executable, used to check that audio decodes (it isn't damaged
    /// or copy-protected)
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: PathBuf,

    #[command(flatten)]
    common: Common,
}

const EXTENSIONS: [&str; 5] = ["m4a", "m4b", "mp4", "mp3", "flac"];

/// .m4a tags holding the purchaser's Apple ID email (apID) and name (ownr).
const PURCHASE_TAGS: [&str; 2] = ["apID", "ownr"];

/// Text tags repair can fill in, by the key `build_tags` uses.
fn item_key(key: &str) -> Option<ItemKey> {
    Some(match key {
        "artist" => ItemKey::TrackArtist,
        "album_artist" => ItemKey::AlbumArtist,
        "isrc" => ItemKey::Isrc,
        "date" => ItemKey::RecordingDate,
        "genre" => ItemKey::Genre,
        "copyright" => ItemKey::CopyrightMessage,
        "publisher" => ItemKey::Label,
        "barcode" => ItemKey::Barcode,
        _ => return None,
    })
}

const TEXT_KEYS: [&str; 7] = ["album_artist", "isrc", "date", "genre", "copyright", "publisher", "barcode"];

/// What a file already has.
#[derive(Debug, Default)]
struct FileInfo {
    title: String,
    artist: String,
    /// The ARTISTS tag: each of the track's artists.
    artists: Vec<String>,
    album: String,
    album_artist: String,
    duration: Option<f64>,
    cover: Option<Vec<u8>>,
    apple_album_id: Option<u64>,
    apple_track_id: Option<u64>,
    /// Purchaser tags present (apID, ownr).
    purchase_tags: Vec<&'static str>,
    /// Purchaser info in the audio track's pinf/sinf box.
    purchase_sinf: bool,
    text: HashMap<&'static str, String>,
    track: (Option<u32>, Option<u32>),
    disc: (Option<u32>, Option<u32>),
}

#[derive(Debug, PartialEq)]
enum Change {
    Text(&'static str, String),
    /// The ARTISTS tag, one value per artist.
    Artists(Vec<String>),
    Track(Option<u32>, Option<u32>),
    Disc(Option<u32>, Option<u32>),
}

impl Change {
    fn describe(&self) -> String {
        let pair = |(n, t): (&Option<u32>, &Option<u32>)| match (n, t) {
            (Some(n), Some(t)) => format!("{n}/{t}"),
            (Some(n), None) => n.to_string(),
            (None, Some(t)) => format!("?/{t}"),
            (None, None) => "-".into(),
        };
        match self {
            Change::Text(k, _) => match *k {
                "album_artist" => "album artist".into(),
                "isrc" => "ISRC".into(),
                "publisher" => "label".into(),
                k => k.to_string(),
            },
            Change::Artists(names) => format!("artists ({})", names.join("; ")),
            Change::Track(n, t) => format!("track {}", pair((n, t))),
            Change::Disc(n, t) => format!("disc {}", pair((n, t))),
        }
    }
}

pub fn run(args: RepairArgs) -> Result<(), String> {
    let common = &args.common;
    let mut report = Report::default();
    let files = collect_files(&args.paths, args.output.as_deref())?;
    if files.is_empty() {
        return Err("no .m4a, .mp3 or .flac files found".into());
    }

    // Without online lookup (or in a dry run), the cache is still used.
    let offline = common.no_lookup || common.dry_run;
    let mut fetcher = match make_fetcher(common, &mut report) {
        Some(f) => Some(f),
        None if common.no_lookup => common.cache_dir.clone().or_else(Cache::default_dir).map(|d| {
            Fetcher::new(Cache::new(d), common.verbose, None)
        }),
        None => None,
    };
    let cache_dir = common.cache_dir.clone().or_else(Cache::default_dir);
    let mut scaler = Scaler::new(
        &cache_dir.unwrap_or_else(|| std::env::temp_dir().join("tracksplitter")),
        common.artwork_max_size,
    );
    if let Some(f) = &fetcher {
        out!("album cache: {}", f.cache().dir().display());
    }

    let mut ident = Identifier::default();
    let mut ffmpeg_missing = false;
    for (i, (src, dest)) in files.iter().enumerate() {
        let num = i + 1;
        let label = src.display().to_string();
        let ext = extension(src);

        let info = match read_info(src, &ext) {
            Ok(info) => info,
            Err(e) => {
                report.fail(num, &label, e);
                continue;
            }
        };

        let mut attention = Vec::new();

        // Decode the whole file to catch damaged or copy-protected audio.
        // None: not checked; Some(None): ffmpeg couldn't be run.
        let mut decoded: Option<Option<Result<(), String>>> = None;
        if !args.no_decode_check && !ffmpeg_missing {
            let d = silence::decode(&args.ffmpeg, src).map(|d| {
                if !d.dropouts.is_empty() {
                    attention.push(crate::dropout_message(&d.dropouts));
                }
                decode_result(&d)
            });
            match &d {
                Some(Err(e)) => attention.push(format!(
                    "the audio couldn't be decoded ({e}): the file may be damaged or copy-protected, and may not play \
                     everywhere"
                )),
                Some(Ok(())) => {}
                None => {
                    ffmpeg_missing = true;
                    report.notice(format!(
                        "{} couldn't be run, so audio wasn't checked for damage",
                        args.ffmpeg.display()
                    ));
                }
            }
            decoded = Some(d);
        }

        let resolved = fetcher.as_mut().map(|f| ident.identify(f, &info, offline, common.refresh_lookup));
        let (album, matched) = match &resolved {
            Some(Ok((a, m))) => (Some(a.as_ref()), Some(m)),
            Some(Err(reason)) => {
                attention.push(format!("album not identified ({reason})"));
                (None, None)
            }
            None => (None, None),
        };
        if let (Some(a), Some(m)) = (album, matched) {
            if let Some(how) = m.describe(a) {
                attention.push(how);
            }
        }
        let track = album.and_then(|a| a.find_track(&info.title, info.duration));
        if let (Some(a), None, None) = (album, track, info.track.0) {
            attention.push(format!(
                "not found in the track list of {} - {} ({}), so no track number was added",
                a.artist, a.title, a.source
            ));
        }

        let entry = Entry {
            start: None,
            end: None,
            start_seconds: None,
            end_seconds: None,
            title: info.title.clone(),
            artist: info.artist.clone(),
            album: info.album.clone(),
            album_artist: info.album_artist.clone(),
            artwork: None,
        };
        let artists = crate::artists_for(fetcher.as_mut(), &info.artist, track, !offline);
        let changes = plan(&info, &build_tags(&entry, album, track), &artists, args.overwrite_tags);

        // Cover: add one if the file has none; with --overwrite-tags, replace
        // it with a larger one.
        let mut cover: Option<(PathBuf, u32)> = None;
        if !common.no_artwork {
            let cached = album.zip(fetcher.as_ref()).and_then(|(a, f)| f.cache().artwork_path(a));
            if let Some(full) = cached {
                // The size it will have once scaled to --artwork-max-size.
                let full_width = std::fs::read(&full).ok().as_deref().and_then(image_width).unwrap_or(0);
                let max = common.artwork_max_size;
                let width = if max > 0 { full_width.min(max) } else { full_width };
                let wanted = match info.cover.as_deref() {
                    None => true,
                    Some(c) => args.overwrite_tags && image_width(c).is_some_and(|w| width > w),
                };
                if wanted {
                    cover = Some((full, width));
                }
            }
        }

        let mut what: Vec<String> = changes.iter().map(Change::describe).collect();
        if let Some((_, w)) = &cover {
            what.push(format!("cover {w}px"));
        }
        let mut strip = !args.keep_purchase_info && (!info.purchase_tags.is_empty() || info.purchase_sinf);
        if strip && info.purchase_sinf {
            // Encrypted audio needs its purchase-info box to play. Only remove
            // it when the audio can be decoded without it.
            let d = match decoded.take() {
                Some(d) => d,
                None if ffmpeg_missing => None,
                None => silence::decode(&args.ffmpeg, src).map(|d| decode_result(&d)),
            };
            match d {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    strip = false;
                    if args.no_decode_check {
                        attention.push(format!(
                            "the audio couldn't be decoded ({e}): the file may be damaged or still encrypted, and may \
                             not play everywhere; its purchase info was left in place"
                        ));
                    } else {
                        attention.push("its purchase info was left in place, since the audio may need it".into());
                    }
                }
                None => {
                    strip = false;
                    attention.push(format!(
                        "{} couldn't be run to check the audio isn't copy-protected; its purchase info was left in place",
                        args.ffmpeg.display()
                    ));
                }
            }
        }
        if strip {
            let mut removed = Vec::new();
            if info.purchase_tags.contains(&"apID") {
                removed.push("Apple ID email");
            }
            if info.purchase_tags.contains(&"ownr") {
                removed.push("account name");
            }
            if info.purchase_sinf {
                removed.push("purchase info with the buyer's name and account ID");
            }
            what.push(format!("removed {}", removed.join(", ")));
        }
        let copying = src != dest;
        let verb = if common.dry_run { "would change:" } else { "changed:" };
        let shown = if copying { format!("{} -> {}", src.display(), dest.display()) } else { label.clone() };
        if what.is_empty() {
            out!("[{num}] {shown}: nothing to add");
        } else {
            out!("[{num}] {shown}: {verb} {}", what.join(", "));
        }
        for a in &attention {
            out!("      {a}");
        }

        if common.dry_run {
            if what.is_empty() {
                report.unchanged += 1;
            } else {
                report.written += 1;
            }
            report.attend(num, &label, attention);
            continue;
        }

        if copying {
            if dest.exists() && !common.overwrite {
                out!("[{num}] {} exists, skipping (use -y to overwrite)", dest.display());
                report.existing += 1;
                continue;
            }
            if let Some(dir) = dest.parent() {
                if let Err(e) = std::fs::create_dir_all(dir) {
                    report.fail(num, &label, format!("cannot create {}: {e}", dir.display()));
                    continue;
                }
            }
            if let Err(e) = std::fs::copy(src, dest) {
                report.fail(num, &label, format!("cannot copy to {}: {e}", dest.display()));
                continue;
            }
        }
        let cover_bytes = match &cover {
            Some((full, _)) => {
                let path = scaler.fit(full, true).unwrap_or_else(|e| {
                    attention.push(format!("{e}; cover embedded at full size"));
                    full.clone()
                });
                match std::fs::read(&path) {
                    Ok(b) => Some(b),
                    Err(e) => {
                        report.fail(num, &label, format!("cannot read {}: {e}", path.display()));
                        continue;
                    }
                }
            }
            None => None,
        };
        if what.is_empty() {
            report.unchanged += 1;
        } else {
            let strip_tags: &[&str] = if strip { &info.purchase_tags } else { &[] };
            let mut result = write_tags(dest, &ext, &changes, cover_bytes.as_deref(), strip_tags);
            if result.is_ok() && strip && info.purchase_sinf {
                // Located again: writing tags can move the metadata.
                result = crate::m4a::find_purchase_sinf(dest).and_then(|b| crate::m4a::blank_boxes(dest, &b));
            }
            if let Err(e) = result {
                report.fail(num, &label, e);
                continue;
            }
            report.written += 1;
        }
        report.attend(num, &label, attention);
    }

    crate::spotify_notice(fetcher.as_ref(), &mut report);
    report.print_as(
        "file(s)",
        if common.dry_run { "would be changed" } else { "repaired" },
        "had nothing to add",
    );
    if report.failed.is_empty() {
        Ok(())
    } else {
        Err(format!("{} file(s) failed", report.failed.len()))
    }
}

/// Identifies albums, remembering results within the run.
#[derive(Default)]
struct Identifier {
    by_apple_id: HashMap<String, Result<Rc<AlbumInfo>, String>>,
    by_cover: HashMap<String, Result<Rc<AlbumInfo>, String>>,
    by_name: HashMap<String, Rc<AlbumInfo>>,
    /// Albums whose missing ISRCs were looked for on Deezer, by key.
    completed: HashMap<String, Rc<AlbumInfo>>,
}

impl Identifier {
    /// Identify the file's album, then (when online) fill in its missing
    /// ISRCs from Deezer.
    fn identify(
        &mut self,
        f: &mut Fetcher,
        info: &FileInfo,
        offline: bool,
        refresh: bool,
    ) -> Result<(Rc<AlbumInfo>, Matched), String> {
        let (album, matched) = self.find(f, info, offline, refresh)?;
        if offline {
            return Ok((album, matched));
        }
        let album = self
            .completed
            .entry(album.key.clone())
            .or_insert_with(|| crate::completed_album(f, &album, refresh))
            .clone();
        Ok((album, matched))
    }

    fn find(
        &mut self,
        f: &mut Fetcher,
        info: &FileInfo,
        offline: bool,
        refresh: bool,
    ) -> Result<(Rc<AlbumInfo>, Matched), String> {
        let q = Query {
            artist: &info.artist,
            album_artist: &info.album_artist,
            album: &info.album,
            title: &info.title,
            duration: info.duration,
        };
        let mut reasons = Vec::new();
        let alias = lookup::alias(&q);
        let has_names = !q.album.trim().is_empty() && !q.title.trim().is_empty();
        let sum = info.cover.as_deref().map(checksum);

        // 1. The cache: by cover, then by name (earlier files in this run first).
        if !refresh {
            if let (Some(cover), Some(sum)) = (&info.cover, &sum) {
                if let Some(Ok(a)) = self.by_cover.get(sum) {
                    return Ok((a.clone(), Matched::Artwork));
                }
                if let Some(a) = f.cached_bytes(cover, &q) {
                    let a = Rc::new(a);
                    self.by_cover.insert(sum.clone(), Ok(a.clone()));
                    self.by_name.entry(alias.clone()).or_insert_with(|| a.clone());
                    return Ok((a, Matched::Artwork));
                }
            }
            if has_names {
                if let Some(a) = self.by_name.get(&alias) {
                    return Ok((a.clone(), Matched::SameRecording));
                }
                if let Some(a) = f.cached_by_name(&q) {
                    let a = Rc::new(a);
                    self.by_name.insert(alias, a.clone());
                    return Ok((a, Matched::Cache));
                }
            }
        }

        // 2. Apple's IDs: the album ID, else the track ID.
        let apple = [
            info.apple_album_id.map(|id| (format!("album {id}"), id, true)),
            info.apple_track_id.map(|id| (format!("track {id}"), id, false)),
        ];
        for (key, id, is_album) in apple.into_iter().flatten() {
            let r = self.by_apple_id.entry(key.clone()).or_insert_with(|| {
                let cached = if is_album {
                    f.cache().album(&format!("itunes-{id}"))
                } else {
                    f.cached_itunes_track(id)
                };
                let outcome = match cached {
                    Some(a) if !refresh => Outcome::Found { album: Box::new(a), cached: true },
                    _ if offline => Outcome::NotFound { reason: format!("Apple {key} isn't in the cache") },
                    _ if is_album => f.lookup_itunes_id(id, &q, refresh),
                    _ => f.lookup_itunes_track(id, &q, refresh),
                };
                outcome_to_result(outcome)
            });
            match r {
                Ok(a) => return Ok((a.clone(), Matched::AppleId)),
                Err(e) => reasons.push(e.clone()),
            }
        }

        if offline {
            reasons.push("not in the cache".into());
            return Err(reasons.join("; "));
        }

        // 3. Online, by cover.
        if let (Some(cover), Some(sum)) = (&info.cover, sum) {
            let r = self
                .by_cover
                .entry(sum)
                .or_insert_with(|| outcome_to_result(f.lookup_bytes(cover, &q, refresh)));
            match r {
                Ok(a) => {
                    self.by_name.entry(alias.clone()).or_insert_with(|| a.clone());
                    return Ok((a.clone(), Matched::Artwork));
                }
                Err(e) => reasons.push(format!("by cover: {e}")),
            }
        }

        // 4. Online, by name.
        if !has_names {
            reasons.push("no album name and title to match by name".into());
            return Err(reasons.join("; "));
        }
        match f.lookup_by_name(&q, refresh) {
            Outcome::Found { album, .. } => {
                let a = Rc::new(*album);
                self.by_name.insert(alias, a.clone());
                Ok((a, Matched::Online))
            }
            Outcome::NotFound { reason } => {
                reasons.push(reason);
                Err(reasons.join("; "))
            }
        }
    }
}

fn outcome_to_result(o: Outcome) -> Result<Rc<AlbumInfo>, String> {
    match o {
        Outcome::Found { album, .. } => Ok(Rc::new(*album)),
        Outcome::NotFound { reason } => Err(reason),
    }
}

/// Decide what to change. Title, artist and album are the file's own and are
/// never changed, except that artist lists get the space missing after their
/// commas ("A,B" becomes "A, B"). Album artist is only ever filled in, or
/// spaced the same way. `artists` is the list for the ARTISTS tag, added when
/// the file has none (or replaced with `overwrite`).
fn plan(info: &FileInfo, desired: &[(&'static str, String)], artists: &[String], overwrite: bool) -> Vec<Change> {
    let mut changes = Vec::new();
    let spaced = cache::space_commas(&info.artist);
    if spaced != info.artist {
        changes.push(Change::Text("artist", spaced));
    }
    if let Some(aa) = info.text.get("album_artist") {
        let spaced = cache::space_commas(aa);
        if spaced != *aa {
            changes.push(Change::Text("album_artist", spaced));
        }
    }
    if !artists.is_empty() && (info.artists.is_empty() || (overwrite && info.artists != artists)) {
        changes.push(Change::Artists(artists.to_vec()));
    }
    let merge = |cur: (Option<u32>, Option<u32>), new: (Option<u32>, Option<u32>)| {
        if overwrite {
            (new.0.or(cur.0), new.1.or(cur.1))
        } else {
            (cur.0.or(new.0), cur.1.or(new.1))
        }
    };
    for (key, value) in desired {
        match *key {
            "track" | "disc" => {
                let mut parts = value.split('/').map(|p| p.trim().parse::<u32>().ok());
                let new = (parts.next().flatten(), parts.next().flatten());
                let cur = if *key == "track" { info.track } else { info.disc };
                let merged = merge(cur, new);
                if merged != cur {
                    changes.push(if *key == "track" {
                        Change::Track(merged.0, merged.1)
                    } else {
                        Change::Disc(merged.0, merged.1)
                    });
                }
            }
            k if TEXT_KEYS.contains(&k) => {
                let cur = info.text.get(k);
                let replace = overwrite && k != "album_artist" && cur != Some(value);
                if cur.is_none() || replace {
                    changes.push(Change::Text(k, value.clone()));
                }
            }
            _ => {}
        }
    }
    changes
}

fn extension(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// The files to repair, each with where the result goes.
fn collect_files(paths: &[PathBuf], output: Option<&Path>) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut files = Vec::new();
    for p in paths {
        if p.is_dir() {
            let mut found = Vec::new();
            walk(p, &mut found).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
            found.sort();
            let top = p.file_name().map(PathBuf::from).unwrap_or_default();
            for f in found {
                let dest = match output {
                    Some(o) => o.join(&top).join(f.strip_prefix(p).unwrap_or(&f)),
                    None => f.clone(),
                };
                files.push((f, dest));
            }
        } else if p.is_file() {
            if !EXTENSIONS.contains(&extension(p).as_str()) {
                return Err(format!("{}: not an .m4a, .mp3 or .flac file", p.display()));
            }
            let dest = match output {
                Some(o) => o.join(p.file_name().unwrap_or_default()),
                None => p.clone(),
            };
            files.push((p.clone(), dest));
        } else {
            return Err(format!("{} not found", p.display()));
        }
    }
    Ok(files)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let hidden = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if hidden {
            continue;
        }
        if path.is_dir() {
            walk(&path, out)?;
        } else if EXTENSIONS.contains(&extension(&path).as_str()) {
            out.push(path);
        }
    }
    Ok(())
}

/// Ok if the audio decoded without errors, otherwise a short description.
fn decode_result(d: &silence::Decoded) -> Result<(), String> {
    if d.clean() {
        return Ok(());
    }
    let lines: Vec<&str> = d.errors.iter().map(String::as_str).collect();
    Err(decode_error(&lines))
}

/// A short description of ffmpeg's decode errors: the first message without
/// its "[aac @ 0x...]" prefix, and how many there were.
fn decode_error(lines: &[&str]) -> String {
    let first = lines.first().map_or("ffmpeg failed", |l| match l.strip_prefix('[') {
        Some(rest) => rest.split_once("] ").map_or(*l, |(_, msg)| msg),
        None => l,
    });
    let first = first.trim_end_matches('.');
    match lines.len() {
        0 | 1 => first.to_string(),
        n => format!("{first}, and {} more", n - 1),
    }
}

fn image_width(bytes: &[u8]) -> Option<u32> {
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
        .map(|(w, _)| w)
}

fn read_info(path: &Path, ext: &str) -> Result<FileInfo, String> {
    let err = |e: &dyn std::fmt::Display| format!("cannot read {}: {e}", path.display());
    let tagged = lofty::read_from_path(path).map_err(|e| err(&e))?;
    let mut info = FileInfo::default();
    let secs = tagged.properties().duration().as_secs_f64();
    info.duration = (secs > 0.0).then_some(secs);

    if let Some(t) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        let s = |v: Option<std::borrow::Cow<'_, str>>| v.map(|c| c.trim().to_string()).unwrap_or_default();
        info.title = s(t.title());
        info.artist = s(t.artist());
        info.artists = t.get_strings(ItemKey::TrackArtists).map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
        info.album = s(t.album());
        info.album_artist = t.get_string(ItemKey::AlbumArtist).unwrap_or_default().trim().to_string();
        for k in TEXT_KEYS {
            let mut v = item_key(k).and_then(|ik| t.get_string(ik));
            if k == "publisher" {
                // ID3's TPUB is read back as Publisher rather than Label.
                v = v.or_else(|| t.get_string(ItemKey::Publisher));
            }
            if let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) {
                info.text.insert(k, v.to_string());
            }
        }
        info.track = (t.track(), t.track_total());
        info.disc = (t.disk(), t.disk_total());
        let pics = t.pictures();
        info.cover = pics
            .iter()
            .find(|p| p.pic_type() == PictureType::CoverFront)
            .or(pics.first())
            .map(|p| p.data().to_vec());
    }

    if matches!(ext, "m4a" | "m4b" | "mp4") {
        let mut file = std::fs::File::open(path).map_err(|e| err(&e))?;
        let mp4 = Mp4File::read_from(&mut file, ParseOptions::new()).map_err(|e| err(&e))?;
        let id = |fourcc: &[u8; 4]| {
            mp4.ilst()
                .and_then(|ilst| ilst.get(&AtomIdent::Fourcc(*fourcc)))
                .and_then(|atom| atom.data().find_map(atom_int))
        };
        info.apple_album_id = id(b"plID");
        info.apple_track_id = id(b"cnID");
        for tag in PURCHASE_TAGS {
            let fourcc: [u8; 4] = tag.as_bytes().try_into().expect("4-byte atom name");
            if mp4.ilst().is_some_and(|i| i.get(&AtomIdent::Fourcc(fourcc)).is_some()) {
                info.purchase_tags.push(tag);
            }
        }
        info.purchase_sinf = !crate::m4a::find_purchase_sinf(path)?.is_empty();
    }
    Ok(info)
}

fn atom_int(d: &AtomData) -> Option<u64> {
    match d {
        AtomData::SignedInteger(i) => u64::try_from(*i).ok(),
        AtomData::UnsignedInteger(u) => Some(*u as u64),
        AtomData::Unknown { data, .. } if !data.is_empty() && data.len() <= 8 => {
            Some(data.iter().fold(0u64, |acc, b| (acc << 8) | *b as u64))
        }
        _ => None,
    }
    .filter(|&n| n > 0)
}

/// Apply the changes (and cover) to the file in place.
/// Add an ARTISTS tag to a file TrackSplitter just wrote (.m4a, .mp3, .flac).
pub(crate) fn write_artists(path: &Path, names: &[String]) -> Result<(), String> {
    write_tags(path, &extension(path), &[Change::Artists(names.to_vec())], None, &[])
}

fn write_tags(
    path: &Path,
    ext: &str,
    changes: &[Change],
    cover: Option<&[u8]>,
    remove_atoms: &[&str],
) -> Result<(), String> {
    let err = |e: &dyn std::fmt::Display| format!("cannot write tags to {}: {e}", path.display());
    let picture = match cover {
        Some(bytes) => {
            let mut p = Picture::from_reader(&mut &bytes[..]).map_err(|e| err(&e))?;
            p.set_pic_type(PictureType::CoverFront);
            Some(p)
        }
        None => None,
    };
    // .m4a: ARTISTS goes in one freeform item holding every name. Through
    // lofty's generic tag each name would become an item of its own.
    let is_mp4 = matches!(ext, "m4a" | "m4b" | "mp4");
    let edit = |tag: &mut Tag| {
        for c in changes {
            match c {
                Change::Artists(_) if is_mp4 => {}
                Change::Text(k, v) => {
                    if let Some(ik) = item_key(k) {
                        tag.insert_text(ik, v.clone());
                    }
                }
                Change::Artists(names) => {
                    tag.remove_key(ItemKey::TrackArtists);
                    for n in names {
                        tag.push(TagItem::new(ItemKey::TrackArtists, ItemValue::Text(n.clone())));
                    }
                }
                Change::Track(n, t) => {
                    if let Some(n) = n {
                        tag.set_track(*n);
                    }
                    if let Some(t) = t {
                        tag.set_track_total(*t);
                    }
                }
                Change::Disc(n, t) => {
                    if let Some(n) = n {
                        tag.set_disk(*n);
                    }
                    if let Some(t) = t {
                        tag.set_disk_total(*t);
                    }
                }
            }
        }
        if let Some(p) = &picture {
            // Replace the front cover. .m4a covers have no picture type.
            tag.remove_picture_type(PictureType::CoverFront);
            tag.remove_picture_type(PictureType::Other);
            tag.push_picture(p.clone());
        }
    };

    let mut file = std::fs::File::open(path).map_err(|e| err(&e))?;
    match ext {
        "m4a" | "m4b" | "mp4" => {
            let mut mp4 = Mp4File::read_from(&mut file, ParseOptions::new()).map_err(|e| err(&e))?;
            drop(file);
            let mut ilst = mp4.remove_ilst().unwrap_or_default();
            for atom in remove_atoms {
                if let Ok(fourcc) = <[u8; 4]>::try_from(atom.as_bytes()) {
                    ilst.remove(&AtomIdent::Fourcc(fourcc)).for_each(drop);
                }
            }
            let (rest, mut tag) = ilst.split_tag();
            edit(&mut tag);
            let mut ilst = rest.merge_tag(tag);
            if let Some(names) = changes.iter().find_map(|c| match c {
                Change::Artists(n) => Some(n),
                _ => None,
            }) {
                let ident = AtomIdent::Freeform { mean: "com.apple.iTunes".into(), name: "ARTISTS".into() };
                ilst.remove(&ident).for_each(drop);
                let data = names.iter().map(|n| AtomData::UTF8(n.clone())).collect();
                if let Some(atom) = Atom::from_collection(ident, data) {
                    ilst.insert(atom);
                }
            }
            ilst.save_to_path(path, WriteOptions::default()).map_err(|e| err(&e))
        }
        "mp3" => {
            let mut mp3 = MpegFile::read_from(&mut file, ParseOptions::new()).map_err(|e| err(&e))?;
            drop(file);
            let (rest, mut tag) = mp3.remove_id3v2().unwrap_or_default().split_tag();
            edit(&mut tag);
            rest.merge_tag(tag).save_to_path(path, WriteOptions::default()).map_err(|e| err(&e))
        }
        _ => {
            // FLAC: vorbis comments keep every field through lofty's generic
            // tag, and the file's pictures are carried in it.
            drop(file);
            let mut tagged = lofty::read_from_path(path).map_err(|e| err(&e))?;
            if tagged.tag(TagType::VorbisComments).is_none() {
                tagged.insert_tag(Tag::new(TagType::VorbisComments));
            }
            let tag = tagged.tag_mut(TagType::VorbisComments).ok_or_else(|| err(&"no tag"))?;
            edit(tag);
            tagged.save_to_path(path, WriteOptions::default()).map_err(|e| err(&e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn info(text: &[(&'static str, &str)], track: (Option<u32>, Option<u32>)) -> FileInfo {
        FileInfo {
            text: text.iter().map(|(k, v)| (*k, v.to_string())).collect(),
            track,
            ..FileInfo::default()
        }
    }

    fn desired() -> Vec<(&'static str, String)> {
        vec![
            ("title", "T".into()),
            ("album_artist", "AA".into()),
            ("track", "22/62".into()),
            ("date", "2017-02-21".into()),
            ("genre", "Soundtrack".into()),
        ]
    }

    #[test]
    fn fills_only_missing_values() {
        let i = info(&[("genre", "Mine"), ("album_artist", "Me")], (Some(5), None));
        let c = plan(&i, &desired(), &[], false);
        assert_eq!(
            c,
            vec![Change::Track(Some(5), Some(62)), Change::Text("date", "2017-02-21".into())],
            "keeps the file's track number, genre and album artist"
        );
    }

    #[test]
    fn overwrite_replaces_values_except_album_artist() {
        let i = info(&[("genre", "Mine"), ("album_artist", "Me"), ("date", "2017-02-21")], (Some(5), None));
        let c = plan(&i, &desired(), &[], true);
        assert_eq!(c, vec![Change::Track(Some(22), Some(62)), Change::Text("genre", "Soundtrack".into())]);
    }

    #[test]
    fn artists_tag_round_trips_in_every_format() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-artists-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let names = vec!["Earth, Wind & Fire".to_string(), "Neko Hacker".to_string(), "Rika".to_string()];
        for ext in ["m4a", "mp3", "flac"] {
            let path = dir.join(format!("a.{ext}"));
            if !ffmpeg(&["-metadata", "artist=A"], &path) {
                eprintln!("ffmpeg not available; skipping");
                return;
            }
            write_artists(&path, &names).unwrap();
            write_artists(&path, &names).unwrap();
            assert_eq!(read_info(&path, ext).unwrap().artists, names, "{ext}");
            if ext == "m4a" {
                let bytes = std::fs::read(&path).unwrap();
                assert_eq!(bytes.windows(7).filter(|w| w == b"ARTISTS").count(), 1, "one item holds every name");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn adds_artists_tag_when_missing() {
        let names = vec!["Neko Hacker".to_string(), "Rika".to_string()];
        let mut i = info(&[], (None, None));
        assert_eq!(plan(&i, &[], &names, false), vec![Change::Artists(names.clone())]);
        i.artists = vec!["Someone".into(), "Else".into()];
        assert!(plan(&i, &[], &names, false).is_empty(), "keeps the file's own");
        assert_eq!(plan(&i, &[], &names, true), vec![Change::Artists(names.clone())]);
    }

    #[test]
    fn spaces_sidify_artist_lists() {
        let mut i = info(&[("album_artist", "Pure 100%,Dorothy")], (None, None));
        i.artist = "Pure 100%,Dorothy".into();
        assert_eq!(
            plan(&i, &[], &[], false),
            vec![
                Change::Text("artist", "Pure 100%, Dorothy".into()),
                Change::Text("album_artist", "Pure 100%, Dorothy".into()),
            ]
        );
        i.artist = "Earth, Wind & Fire".into();
        i.text.clear();
        assert!(plan(&i, &[], &[], false).is_empty(), "already spaced");
    }

    #[test]
    fn complete_file_needs_nothing() {
        let i = info(
            &[("album_artist", "AA"), ("date", "2017-02-21"), ("genre", "Soundtrack")],
            (Some(22), Some(62)),
        );
        assert!(plan(&i, &desired(), &[], false).is_empty());
        assert!(plan(&i, &desired(), &[], true).is_empty());
    }

    fn ffmpeg(args: &[&str], out: &Path) -> bool {
        Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
            .args(args)
            .arg(out)
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn summarizes_decode_errors() {
        assert_eq!(decode_error(&[]), "ffmpeg failed");
        assert_eq!(
            decode_error(&["[aac @ 0x7f8] Number of bands (20) exceeds limit (14)."]),
            "Number of bands (20) exceeds limit (14)"
        );
        assert_eq!(
            decode_error(&["[aac @ 0x1] channel element 0.0 is not allocated", "[aac @ 0x1] Error", "x"]),
            "channel element 0.0 is not allocated, and 2 more"
        );
        assert_eq!(decode_error(&["Invalid data found"]), "Invalid data found");
    }

    fn decodes(path: &Path) -> bool {
        Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-f", "null", "-"])
            .output()
            .is_ok_and(|o| o.status.success() && o.stderr.is_empty())
    }

    fn png(color: [u8; 3], size: u32) -> Vec<u8> {
        let mut out = Vec::new();
        image::RgbImage::from_pixel(size, size, image::Rgb(color))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// Writes tags into real files made by ffmpeg and checks nothing else is
    /// lost: Apple's album ID in .m4a, the audio, and the existing tags.
    /// Needs ffmpeg on the PATH; skipped otherwise.
    #[test]
    fn writes_tags_and_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-repair-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tags = ["-metadata", "title=Song", "-metadata", "artist=Band", "-metadata", "album=Record"];
        let changes = vec![
            Change::Track(Some(3), Some(9)),
            Change::Disc(Some(1), Some(2)),
            Change::Text("isrc", "JPE561703332".into()),
            Change::Text("publisher", "Label Co".into()),
            Change::Text("date", "2017-11-08".into()),
        ];
        let cover = png([10, 200, 10], 32);

        for ext in ["m4a", "mp3", "flac"] {
            let path = dir.join(format!("t.{ext}"));
            let codec: &[&str] = match ext {
                "m4a" => &["-c:a", "aac"],
                "mp3" => &["-c:a", "libmp3lame"],
                _ => &["-c:a", "flac"],
            };
            if !ffmpeg(&[codec, &tags].concat(), &path) {
                err!("ffmpeg not available; skipping");
                return;
            }
            if ext == "m4a" {
                let mut t = mp4ameta::Tag::read_from_path(&path).unwrap();
                t.set_data(mp4ameta::Fourcc(*b"plID"), mp4ameta::Data::BeSigned(1465490842u64.to_be_bytes().to_vec()));
                t.write_to_path(&path).unwrap();
            }

            write_tags(&path, ext, &changes, Some(&cover), &[]).unwrap();

            let i = read_info(&path, ext).unwrap();
            assert_eq!((i.title.as_str(), i.artist.as_str(), i.album.as_str()), ("Song", "Band", "Record"), "{ext}");
            assert_eq!(i.track, (Some(3), Some(9)), "{ext}");
            assert_eq!(i.disc, (Some(1), Some(2)), "{ext}");
            assert_eq!(i.text.get("isrc").map(String::as_str), Some("JPE561703332"), "{ext}");
            assert_eq!(i.text.get("publisher").map(String::as_str), Some("Label Co"), "{ext}");
            assert!(i.text.get("date").is_some_and(|d| d.starts_with("2017")), "{ext}: {:?}", i.text.get("date"));
            assert_eq!(i.cover.as_deref().and_then(image_width), Some(32), "{ext}");
            assert!(decodes(&path), "{ext}: audio no longer decodes");
            if ext == "m4a" {
                assert_eq!(i.apple_album_id, Some(1465490842), "Apple's album ID must survive");
                let t = mp4ameta::Tag::read_from_path(&path).unwrap();
                assert_eq!(t.isrc(), Some("JPE561703332"), "ISRC as ----:com.apple.iTunes:ISRC");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Old iTunes Plus purchases carry the buyer's email in an apID tag and
    /// the account name in ownr. Needs ffmpeg on the PATH; skipped otherwise.
    #[test]
    fn removes_apple_id_email_and_name_tags() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-apid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.m4a");
        if !ffmpeg(&["-c:a", "aac", "-metadata", "title=Song", "-metadata", "artist=Band"], &path) {
            err!("ffmpeg not available; skipping");
            return;
        }
        let mut t = mp4ameta::Tag::read_from_path(&path).unwrap();
        t.set_data(mp4ameta::Fourcc(*b"apID"), mp4ameta::Data::Utf8("buyer@example.com".into()));
        t.set_data(mp4ameta::Fourcc(*b"ownr"), mp4ameta::Data::Utf8("Jane Buyer".into()));
        t.set_data(mp4ameta::Fourcc(*b"cnID"), mp4ameta::Data::BeSigned(426878348u32.to_be_bytes().to_vec()));
        t.write_to_path(&path).unwrap();

        let before = read_info(&path, "m4a").unwrap();
        assert_eq!(before.purchase_tags, vec!["apID", "ownr"]);

        write_tags(&path, "m4a", &[], None, &before.purchase_tags).unwrap();

        let after = read_info(&path, "m4a").unwrap();
        assert!(after.purchase_tags.is_empty());
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(17).any(|w| w == b"buyer@example.com"), "email is gone from the file");
        assert!(!bytes.windows(10).any(|w| w == b"Jane Buyer"), "name is gone from the file");
        assert_eq!(after.apple_track_id, Some(426878348), "Apple's track ID is kept");
        assert_eq!((after.title.as_str(), after.artist.as_str()), ("Song", "Band"));
        assert!(decodes(&path));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
