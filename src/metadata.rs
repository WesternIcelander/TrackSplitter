//! The metadata command: look up and fill in missing metadata of existing
//! audio files, or look up tags given on the command line.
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
//! IDs, ...) are kept as they were.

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
#[group(id = "destination", multiple = false, args = ["output", "in_place"])]
pub struct MetadataArgs {
    /// Audio files, or folders to search for .m4a, .mp3 and .flac files.
    /// Without any, the track given by --title, --artist and --album is looked
    /// up and its metadata printed as JSON.
    paths: Vec<PathBuf>,

    /// Write updated copies to this folder; folders keep their structure
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Edit the files themselves instead of writing copies
    #[arg(long)]
    in_place: bool,

    /// Print each file's metadata as JSON on stdout (other output goes to
    /// stderr). Without --output or --in-place, no files are changed.
    #[arg(long)]
    json: bool,

    /// Look up albums online (iTunes, Deezer, MusicBrainz, Spotify) as well
    /// as in the cache. By default only the cache is used.
    #[arg(long, overrides_with = "no_lookup")]
    lookup: bool,

    /// Don't identify albums at all, not even from the cache: only the
    /// files' own tags and the tags given are used
    #[arg(long, overrides_with = "lookup")]
    no_lookup: bool,

    /// The track's title. With files, it replaces each file's own title, for
    /// the lookup and in what is written. An empty value ("") removes the
    /// tag; likewise for every tag below.
    #[arg(long, value_name = "TEXT")]
    title: Option<String>,

    /// The track's artist, like --title. Give it once per artist for a
    /// track with several: ARTISTS gets each, ARTIST all of them joined by
    /// ", ".
    #[arg(long, value_name = "TEXT")]
    artist: Vec<String>,

    /// The track's album, like --title
    #[arg(long, value_name = "TEXT")]
    album: Option<String>,

    /// The album's artist, like --title
    #[arg(long, value_name = "TEXT")]
    album_artist: Option<String>,

    /// Track number. This and the tags below can't be used with --lookup.
    #[arg(long, value_name = "N")]
    track: Option<String>,

    /// Number of tracks on the disc
    #[arg(long, value_name = "N")]
    track_total: Option<String>,

    /// Disc number
    #[arg(long, value_name = "N")]
    disc: Option<String>,

    /// Number of discs
    #[arg(long, value_name = "N")]
    disc_total: Option<String>,

    /// The recording's ISRC
    #[arg(long, value_name = "TEXT")]
    isrc: Option<String>,

    /// Release date, e.g. 2020-01-31 or 2020
    #[arg(long, value_name = "TEXT")]
    date: Option<String>,

    #[arg(long, value_name = "TEXT")]
    genre: Option<String>,

    /// Copyright line
    #[arg(long, value_name = "TEXT")]
    copyright: Option<String>,

    /// Record label
    #[arg(long, value_name = "TEXT")]
    label: Option<String>,

    /// The album's UPC or EAN
    #[arg(long, value_name = "TEXT")]
    barcode: Option<String>,

    /// A cover image of the track's album, used to identify it. Without
    /// files, it's the track's artwork in the JSON when the album's cover
    /// isn't in the cache. With files (not with --lookup), it replaces each
    /// file's cover, embedded as it is (--artwork-max-size doesn't apply).
    /// The image isn't copied into the cache. An empty value ("") removes
    /// the files' covers.
    #[arg(long, value_name = "IMAGE", conflicts_with = "no_artwork", value_parser = clap::value_parser!(std::ffi::OsString))]
    artwork: Option<std::ffi::OsString>,

    /// Without --album, list at most this many of the albums with the track
    #[arg(long, value_name = "N", default_value_t = 10)]
    limit: usize,

    /// Also replace values the files already have. A cover is only replaced
    /// by a larger one.
    #[arg(long)]
    overwrite_tags: bool,

    /// Keep the purchase info in .m4a files. By default it's removed: the
    /// apID (Apple ID email), ownr (account name), purd (purchase date), sfID
    /// (store country) and akID (account type) tags, and the purchase-info box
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

/// .m4a tags about the purchase and the buyer's account, and what the
/// summary calls them.
const PURCHASE_TAGS: [(&str, &str); 5] = [
    ("apID", "Apple ID email"),
    ("ownr", "account name"),
    ("purd", "purchase date"),
    ("sfID", "store country"),
    ("akID", "account type"),
];

/// Text tags the metadata command can fill in, by the key `build_tags` uses.
fn item_key(key: &str) -> Option<ItemKey> {
    Some(match key {
        "title" => ItemKey::TrackTitle,
        "album" => ItemKey::AlbumTitle,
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
    /// Purchase tags present (see `PURCHASE_TAGS`).
    purchase_tags: Vec<&'static str>,
    /// Purchaser info in the audio track's pinf/sinf box.
    purchase_sinf: bool,
    /// .m4a: `moov` comes after the audio, to be moved to the front.
    moov_last: bool,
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
    /// Remove a tag given as "": a text tag's key, "artists", "track",
    /// "track_total", "disc", "disc_total", or "cover".
    Remove(&'static str),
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
            Change::Text(k, _) => tag_name(k).into(),
            Change::Remove(k) => format!("removed {}", tag_name(k)),
            Change::Artists(names) => format!("artists ({})", names.join("; ")),
            Change::Track(n, t) => format!("track {}", pair((n, t))),
            Change::Disc(n, t) => format!("disc {}", pair((n, t))),
        }
    }
}

/// A tag's name in what the summary says was changed.
fn tag_name(key: &str) -> &str {
    match key {
        "album_artist" => "album artist",
        "isrc" => "ISRC",
        "publisher" => "label",
        "track" => "track number",
        "track_total" => "track total",
        "disc" => "disc number",
        "disc_total" => "disc total",
        k => k,
    }
}

/// The option that gives a tag, by the key `build_tags` uses.
fn flag(key: &str) -> String {
    format!("--{}", if key == "publisher" { "label" } else { key }.replace('_', "-"))
}

/// The tags lookups use to find a track's album.
const LOOKUP_KEYS: [&str; 4] = ["title", "artist", "album", "album_artist"];

/// The tags given on the command line. An empty value removes the tag.
#[derive(Debug, Default)]
struct Given {
    /// Text tags by the key `build_tags` uses, the artist list joined by ", ".
    text: Vec<(&'static str, String)>,
    /// Each artist given, when --artist is.
    artists: Option<Vec<String>>,
    /// Track and disc numbers and totals; None removes.
    numbers: Vec<(&'static str, Option<u32>)>,
    /// The image given with --artwork; Some(None) removes the cover.
    artwork: Option<Option<PathBuf>>,
}

impl Given {
    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.numbers.is_empty() && self.artwork.is_none()
    }

    /// A text tag's given value.
    fn get(&self, key: &str) -> Option<&str> {
        self.text.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
    }

    fn number(&self, key: &str) -> Option<Option<u32>> {
        self.numbers.iter().find(|(k, _)| *k == key).map(|(_, n)| *n)
    }

    /// Why these tags can't be used with --lookup, if they can't: only the
    /// names that find the album can, and a cover to identify it by.
    fn lookup_conflict(&self, with_files: bool) -> Option<String> {
        for (k, v) in &self.text {
            if !LOOKUP_KEYS.contains(k) {
                return Some(format!("{} can't be used with --lookup", flag(k)));
            }
            if v.is_empty() {
                return Some(format!("an empty {} (which removes the tag) can't be used with --lookup", flag(k)));
            }
        }
        if let Some((k, _)) = self.numbers.first() {
            return Some(format!("{} can't be used with --lookup", flag(k)));
        }
        match &self.artwork {
            Some(None) => Some("an empty --artwork (which removes the cover) can't be used with --lookup".into()),
            Some(Some(_)) if with_files => Some("--artwork with files can't be used with --lookup".into()),
            _ => None,
        }
    }
}

impl MetadataArgs {
    /// Settle what the options mean together: the metadata command only
    /// looks up online with --lookup.
    fn resolve(&mut self) {
        self.common.no_lookup = !self.lookup;
    }

    /// The tags given on the command line.
    fn given(&self) -> Result<Given, String> {
        let mut g = Given::default();
        let trim = |v: &Option<String>| v.as_deref().map(|v| v.trim().to_string());
        if let Some(v) = trim(&self.title) {
            g.text.push(("title", v));
        }
        if !self.artist.is_empty() {
            let names: Vec<String> = self.artist.iter().map(|a| a.trim().to_string()).collect();
            let empty = names.iter().filter(|n| n.is_empty()).count();
            if empty == names.len() {
                g.text.push(("artist", String::new()));
                g.artists = Some(Vec::new());
            } else if empty > 0 {
                return Err("an empty --artist removes the artist, so it can't be given with other artists".into());
            } else {
                g.text.push(("artist", names.join(", ")));
                g.artists = Some(names);
            }
        }
        for (k, v) in [
            ("album", &self.album),
            ("album_artist", &self.album_artist),
            ("isrc", &self.isrc),
            ("date", &self.date),
            ("genre", &self.genre),
            ("copyright", &self.copyright),
            ("publisher", &self.label),
            ("barcode", &self.barcode),
        ] {
            if let Some(v) = trim(v) {
                g.text.push((k, v));
            }
        }
        for (k, v) in [
            ("track", &self.track),
            ("track_total", &self.track_total),
            ("disc", &self.disc),
            ("disc_total", &self.disc_total),
        ] {
            let Some(v) = trim(v) else { continue };
            let n = match v.as_str() {
                "" => None,
                v => Some(v.parse::<u32>().ok().filter(|&n| n > 0).ok_or_else(|| {
                    format!("{} needs a number from 1 up (or \"\" to remove it), not {v:?}", flag(k))
                })?),
            };
            g.numbers.push((k, n));
        }
        g.artwork = self.artwork.as_ref().map(|a| Some(PathBuf::from(a)).filter(|p| !p.as_os_str().is_empty()));
        Ok(g)
    }
}

/// The fetcher for lookups; without online lookup, one that only reads the
/// cache; none with --no-lookup.
fn open_fetcher(args: &MetadataArgs, report: &mut Report) -> Option<Fetcher> {
    if args.no_lookup {
        return None;
    }
    let common = &args.common;
    match make_fetcher(common, report) {
        Some(f) => Some(f),
        None if common.no_lookup => common
            .cache_dir
            .clone()
            .or_else(Cache::default_dir)
            .map(|d| Fetcher::new(Cache::new(d), common.verbose, None)),
        None => None,
    }
}

pub fn run(mut args: MetadataArgs) -> Result<(), String> {
    args.resolve();
    if args.common.refresh_lookup && !args.lookup {
        return Err("--refresh-lookup needs --lookup".into());
    }
    let given = args.given()?;
    if args.lookup {
        if let Some(e) = given.lookup_conflict(!args.paths.is_empty()) {
            return Err(e);
        }
    }
    let writing = args.output.is_some() || args.in_place;
    if args.paths.is_empty() {
        if given.is_empty() {
            return Err("give audio files or folders, or a track's tags (--title, --artist, --album, ...)".into());
        }
        if writing {
            return Err("--output and --in-place need audio files or folders".into());
        }
        crate::set_json_output(true);
        if args.album.is_none() {
            return search_known(&args, &given);
        }
        return look_up_known(&args, &given);
    }
    if !writing && !args.json {
        return Err("give --output or --in-place, or --json to print metadata without changing files".into());
    }
    crate::set_json_output(args.json);
    // With --json alone, files are only read.
    let no_writes = args.common.dry_run || !writing;

    let common = &args.common;
    let mut report = Report::default();
    let files = collect_files(&args.paths, args.output.as_deref())?;
    if files.is_empty() {
        return Err("no .m4a, .mp3 or .flac files found".into());
    }

    // The given cover replaces each file's own: for identifying the album,
    // and as what is embedded. It's embedded exactly as given, unscaled, so
    // the result doesn't depend on TrackSplitter's image encoder.
    let given_art = match &given.artwork {
        Some(Some(path)) => Some(read_given_art(path)?),
        _ => None,
    };
    let remove_cover = matches!(given.artwork, Some(None));

    // Without online lookup (or in a dry run), the cache is still used.
    let offline = common.no_lookup || common.dry_run;
    let mut fetcher = open_fetcher(&args, &mut report);
    let mut records: Vec<TrackJson> = Vec::new();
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

        let mut info = match read_info(src, &ext) {
            Ok(info) => info,
            Err(e) => {
                records.push(TrackJson { path: Some(label.clone()), error: Some(e.clone()), ..TrackJson::default() });
                report.fail(num, &label, e);
                continue;
            }
        };
        let original = apply_known(&mut info, &given);
        let own_cover = match &given_art {
            Some((bytes, _)) => info.cover.replace(bytes.clone()),
            None => None,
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

        let entry = entry_for(&info);
        let artists = crate::artists_for(fetcher.as_mut(), &info.artist, track, !offline);
        let mut changes = plan(&info, &build_tags(&entry, album, track), &artists, args.overwrite_tags);
        force_given(&mut changes, &info, &given, &original, &artists);

        // Cover: add one if the file has none; with --overwrite-tags, replace
        // it with a larger one.
        let mut cover: Option<(PathBuf, u32)> = None;
        // The given cover, unless the file already has exactly that.
        let given_cover = given_art.as_ref().map(|(bytes, _)| bytes).filter(|b| own_cover.as_ref() != Some(*b));
        if !common.no_artwork && given.artwork.is_none() {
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
        if let Some(e) = given_cover {
            what.push(format!("cover {}px (given)", image_width(e).unwrap_or(0)));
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
            let mut removed: Vec<&str> = PURCHASE_TAGS
                .iter()
                .filter(|(tag, _)| info.purchase_tags.contains(tag))
                .map(|(_, name)| *name)
                .collect();
            if info.purchase_sinf {
                removed.push("purchase info with the buyer's name and account ID");
            }
            what.push(format!("removed {}", removed.join(", ")));
        }
        if info.moov_last {
            // Players can start without reading to the end of the file.
            what.push("moov moved to the front".into());
        }
        let copying = src != dest;
        let verb = if no_writes { "would change:" } else { "changed:" };
        let shown = if copying { format!("{} -> {}", src.display(), dest.display()) } else { label.clone() };
        if what.is_empty() {
            out!("[{num}] {shown}: nothing to add");
        } else {
            out!("[{num}] {shown}: {verb} {}", what.join(", "));
        }
        for a in &attention {
            out!("      {a}");
        }
        records.push(TrackJson {
            path: Some(label.clone()),
            output: copying.then(|| dest.display().to_string()),
            tags: Some(final_tags(&info, &changes)),
            artwork: match &given_art {
                Some((_, shown)) => Some(shown.clone()),
                None if remove_cover => None,
                None => artwork_json(common, fetcher.as_ref(), album),
            },
            album: album.zip(matched).map(|(a, m)| AlbumJson::new(a, m)),
            changes: what.clone(),
            written: Some(false),
            warnings: attention.clone(),
            error: None,
        });

        if no_writes {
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
                set_error(&mut records, format!("{} exists (use -y to overwrite)", dest.display()));
                report.existing += 1;
                continue;
            }
            if let Some(dir) = dest.parent() {
                if let Err(e) = std::fs::create_dir_all(dir) {
                    let e = format!("cannot create {}: {e}", dir.display());
                    set_error(&mut records, e.clone());
                    report.fail(num, &label, e);
                    continue;
                }
            }
            if let Err(e) = std::fs::copy(src, dest) {
                let e = format!("cannot copy to {}: {e}", dest.display());
                set_error(&mut records, e.clone());
                report.fail(num, &label, e);
                continue;
            }
        }
        let cover_bytes = match &cover {
            _ if given_cover.is_some() => given_cover.cloned(),
            Some((full, _)) => {
                let path = scaler.fit(full, true).unwrap_or_else(|e| {
                    attention.push(format!("{e}; cover embedded at full size"));
                    full.clone()
                });
                match std::fs::read(&path) {
                    Ok(b) => Some(b),
                    Err(e) => {
                        let e = format!("cannot read {}: {e}", path.display());
                        set_error(&mut records, e.clone());
                        report.fail(num, &label, e);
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
            let mut result = Ok(());
            if !changes.is_empty() || cover_bytes.is_some() || !strip_tags.is_empty() {
                result = write_tags(dest, &ext, &changes, cover_bytes.as_deref(), strip_tags);
            }
            // Removes the purchase-info box and puts moov first, in one rewrite.
            let strip_box = strip && info.purchase_sinf;
            if result.is_ok() && (strip_box || info.moov_last) {
                result = crate::m4a::rewrite_moov(dest, strip_box).map(drop);
            }
            if let Err(e) = result {
                set_error(&mut records, e.clone());
                report.fail(num, &label, e);
                continue;
            }
            report.written += 1;
            if let Some(r) = records.last_mut() {
                r.written = Some(true);
            }
        }
        if let Some(r) = records.last_mut() {
            r.warnings = attention.clone();
        }
        report.attend(num, &label, attention);
    }

    crate::spotify_notice(fetcher.as_ref(), &mut report);
    report.print_as(
        "file(s)",
        if no_writes { "would be changed" } else { "updated" },
        "had nothing to add",
    );
    if args.json {
        print_json(&records, &report.notices);
    }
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

/// Look up the track given by --title, --artist, --album and --album-artist,
/// and print its metadata as JSON. An error when the album isn't identified,
/// unless only the cache was to be used (--no-lookup).
fn look_up_known(args: &MetadataArgs, given: &Given) -> Result<(), String> {
    let (record, notices) = known_record(args, given)?;
    let found = record.album.is_some();
    print_json(&[record], &notices);
    if found || args.common.no_lookup {
        Ok(())
    } else {
        Err("the track's album wasn't identified".into())
    }
}

/// The metadata of the track given on the command line, and any notices.
fn known_record(args: &MetadataArgs, given: &Given) -> Result<(TrackJson, Vec<String>), String> {
    let common = &args.common;
    let mut info = FileInfo::default();
    let original = apply_known(&mut info, given);
    // The given cover is only read: it identifies the album like a file's
    // embedded cover, and is never copied into the cache.
    let given_art = match &given.artwork {
        Some(Some(path)) => {
            let (bytes, shown) = read_given_art(path)?;
            info.cover = Some(bytes);
            Some(shown)
        }
        _ => None,
    };
    let mut report = Report::default();
    let offline = common.no_lookup || common.dry_run;
    let mut fetcher = open_fetcher(args, &mut report);

    let mut warnings = Vec::new();
    let resolved = fetcher
        .as_mut()
        .map(|f| Identifier::default().identify(f, &info, offline, common.refresh_lookup));
    let (album, matched) = match &resolved {
        Some(Ok((a, m))) => (Some(a.as_ref()), Some(m)),
        Some(Err(reason)) => {
            warnings.push(format!("album not identified ({reason})"));
            (None, None)
        }
        None => (None, None),
    };
    if let (Some(a), Some(m)) = (album, matched) {
        if let Some(how) = m.describe(a) {
            warnings.push(how);
        }
    }
    let track = album.and_then(|a| a.find_track(&info.title, None));
    if let (Some(a), None, false) = (album, track, info.title.is_empty()) {
        warnings.push(format!("not found in the track list of {} - {} ({})", a.artist, a.title, a.source));
    }
    let artists = crate::artists_for(fetcher.as_mut(), &info.artist, track, !offline);
    let mut changes = plan(&info, &build_tags(&entry_for(&info), album, track), &artists, false);
    force_given(&mut changes, &info, given, &original, &artists);
    let artwork = match given.artwork {
        Some(None) => None,
        _ => artwork_json(common, fetcher.as_ref(), album).or(given_art),
    };
    let record = TrackJson {
        tags: Some(final_tags(&info, &changes)),
        artwork,
        album: album.zip(matched).map(|(a, m)| AlbumJson::new(a, m)),
        warnings,
        ..TrackJson::default()
    };
    crate::spotify_notice(fetcher.as_ref(), &mut report);
    Ok((record, report.notices))
}

/// List the albums with the track given by --artist (or --album-artist) and
/// --title, as JSON, from search results alone. An error when there are none,
/// unless only the cache was to be used (--no-lookup).
fn search_known(args: &MetadataArgs, given: &Given) -> Result<(), String> {
    let (records, notices) = search_records(args, given)?;
    let found = !records.is_empty();
    print_json(&records, &notices);
    if found || args.common.no_lookup {
        Ok(())
    } else {
        Err("no album with the track was found".into())
    }
}

/// The albums with the track given on the command line, and any notices.
fn search_records(args: &MetadataArgs, given: &Given) -> Result<(Vec<TrackJson>, Vec<String>), String> {
    let field = |k: &str| given.get(k).unwrap_or("").to_string();
    let (artist, album_artist, title) = (field("artist"), field("album_artist"), field("title"));
    if title.is_empty() || (artist.is_empty() && album_artist.is_empty()) {
        return Err("without --album, give --title and --artist to list the albums with the track".into());
    }
    let given_art = match &given.artwork {
        Some(Some(path)) => Some(read_given_art(path)?.1),
        _ => None,
    };
    let common = &args.common;
    let mut report = Report::default();
    if args.no_lookup {
        return Err("without --album, the albums with the track are listed from the cache or online, which \
                    --no-lookup skips"
            .into());
    }
    let Some(mut fetcher) = open_fetcher(args, &mut report) else {
        return Ok((Vec::new(), report.notices));
    };
    let matches = if common.no_lookup || common.dry_run {
        fetcher.cached_track_search(&artist, &album_artist, &title).unwrap_or_else(|| {
            report.notice("this track hasn't been searched for before, so it isn't in the cache");
            Vec::new()
        })
    } else {
        let (matches, errors) = fetcher.search_tracks(&artist, &album_artist, &title, common.refresh_lookup);
        for e in errors {
            report.notice(e);
        }
        matches
    };
    crate::spotify_notice(Some(&fetcher), &mut report);
    let records = matches
        .iter()
        .take(args.limit)
        .map(|m| {
            let mut r = match_record(m, common.no_artwork);
            overlay_given(&mut r, given, given_art.as_deref());
            r
        })
        .collect();
    Ok((records, report.notices))
}

/// A track found by searching, in the JSON output. Its artwork is the cover's
/// address on the service.
fn match_record(m: &cache::TrackMatch, no_artwork: bool) -> TrackJson {
    let text = |s: &str| Some(s.to_string()).filter(|s| !s.is_empty());
    // A disc number only for albums with more than one, as in files.
    let multi_disc = m.disc_total.is_some_and(|n| n > 1);
    TrackJson {
        tags: Some(TagsJson {
            title: text(&m.title),
            artist: text(&m.artist),
            album: text(&m.album),
            album_artist: text(&m.album_artist),
            track: m.track,
            track_total: m.track_total,
            disc: m.disc.filter(|_| multi_disc),
            disc_total: m.disc_total.filter(|_| multi_disc),
            isrc: m.isrc.clone(),
            date: m.date.clone(),
            genre: m.genre.clone(),
            ..TagsJson::default()
        }),
        artwork: m.artwork_url.clone().filter(|_| !no_artwork),
        album: Some(AlbumJson {
            source: m.source.clone(),
            id: m.album_id.clone(),
            url: m.album_url.clone(),
            artist: m.album_artist.clone(),
            title: m.album.clone(),
            matched_by: "name",
            names_only: true,
        }),
        ..TrackJson::default()
    }
}

/// Put the tags given on the command line in place of a listed album's, as
/// for a track looked up with --album. The names searched for are left as
/// each album has them, to tell the albums apart.
fn overlay_given(r: &mut TrackJson, given: &Given, given_art: Option<&str>) {
    let Some(tags) = r.tags.as_mut() else { return };
    let text = |v: &str| Some(v.to_string()).filter(|v| !v.is_empty());
    for (k, v) in &given.text {
        let field = match *k {
            "isrc" => &mut tags.isrc,
            "date" => &mut tags.date,
            "genre" => &mut tags.genre,
            "copyright" => &mut tags.copyright,
            "publisher" => &mut tags.label,
            "barcode" => &mut tags.barcode,
            _ => continue,
        };
        *field = text(v);
    }
    for (k, n) in &given.numbers {
        let field = match *k {
            "track" => &mut tags.track,
            "track_total" => &mut tags.track_total,
            "disc" => &mut tags.disc,
            _ => &mut tags.disc_total,
        };
        *field = *n;
    }
    match &given.artwork {
        Some(None) => r.artwork = None,
        Some(Some(_)) => r.artwork = given_art.map(str::to_string),
        None => {}
    }
}

/// The image given with --artwork, and its full path for the JSON.
fn read_given_art(path: &Path) -> Result<(Vec<u8>, String), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if image_width(&bytes).is_none() {
        return Err(format!("{} isn't an image", path.display()));
    }
    let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok((bytes, full.display().to_string()))
}

/// A file's names as a recording entry, for `build_tags`.
fn entry_for(info: &FileInfo) -> Entry {
    Entry {
        start: None,
        end: None,
        start_seconds: None,
        end_seconds: None,
        title: info.title.clone(),
        artist: info.artist.clone(),
        album: info.album.clone(),
        album_artist: info.album_artist.clone(),
        artwork: None,
    }
}

/// Replace the file's own title, artist, album and album artist with the ones
/// given on the command line, so lookups use them. Returns the file's own
/// values of those.
fn apply_known(info: &mut FileInfo, given: &Given) -> HashMap<&'static str, String> {
    let mut original = HashMap::new();
    for (k, v) in &given.text {
        let field = match *k {
            "title" => &mut info.title,
            "artist" => &mut info.artist,
            "album" => &mut info.album,
            "album_artist" => &mut info.album_artist,
            _ => continue,
        };
        original.insert(*k, std::mem::replace(field, v.clone()));
        if *k == "album_artist" {
            if v.is_empty() {
                info.text.remove("album_artist");
            } else {
                info.text.insert("album_artist", v.clone());
            }
        }
    }
    original
}

/// Make the tags given on the command line what's written, in place of any
/// planned change to them: set where the file's own differ, removed where
/// given as "". `original` holds the file's own names that `apply_known`
/// replaced; `artists` is the ARTISTS list found for the given artist.
fn force_given(
    changes: &mut Vec<Change>,
    info: &FileInfo,
    given: &Given,
    original: &HashMap<&'static str, String>,
    artists: &[String],
) {
    for (k, v) in &given.text {
        let was = original.get(k).or_else(|| info.text.get(k)).map_or("", String::as_str);
        // Artist lists get the usual space after their commas.
        let v = if matches!(*k, "artist" | "album_artist") { cache::space_commas(v) } else { v.clone() };
        changes.retain(|c| !matches!(c, Change::Text(ck, _) | Change::Remove(ck) if ck == k));
        if v.is_empty() {
            if !was.is_empty() {
                changes.push(Change::Remove(k));
            }
        } else if v != was {
            changes.push(Change::Text(k, v));
        }
    }

    if let Some(names) = &given.artists {
        // Several artists given are the list; one is split as usual.
        let want = match names.len() {
            0 => Vec::new(),
            1 => artists.to_vec(),
            _ => names.clone(),
        };
        changes.retain(|c| !matches!(c, Change::Artists(_) | Change::Remove("artists")));
        if want.is_empty() {
            if !info.artists.is_empty() {
                changes.push(Change::Remove("artists"));
            }
        } else if want != info.artists {
            changes.push(Change::Artists(want));
        }
    }

    for (is_track, n_key, t_key) in [(true, "track", "track_total"), (false, "disc", "disc_total")] {
        let (n, t) = (given.number(n_key), given.number(t_key));
        if n.is_none() && t.is_none() {
            continue;
        }
        let ours = |c: &Change| match c {
            Change::Track(n, t) if is_track => Some((*n, *t)),
            Change::Disc(n, t) if !is_track => Some((*n, *t)),
            _ => None,
        };
        let cur = if is_track { info.track } else { info.disc };
        let planned = changes.iter().find_map(ours).unwrap_or(cur);
        let want = (n.unwrap_or(planned.0), t.unwrap_or(planned.1));
        changes.retain(|c| ours(c).is_none() && !matches!(c, Change::Remove(k) if *k == n_key || *k == t_key));
        if want == cur {
            continue;
        }
        if want.0.is_some() || want.1.is_some() {
            changes.push(if is_track { Change::Track(want.0, want.1) } else { Change::Disc(want.0, want.1) });
        }
        if want.0.is_none() && cur.0.is_some() {
            changes.push(Change::Remove(n_key));
        }
        if want.1.is_none() && cur.1.is_some() {
            changes.push(Change::Remove(t_key));
        }
    }

    if matches!(given.artwork, Some(None)) && info.cover.is_some() {
        changes.push(Change::Remove("cover"));
    }
}

/// A track's metadata in the JSON output.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackJson {
    /// The file read; none for a track given on the command line.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// Where the updated copy goes, with --output.
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    /// Every tag the file has (or would have) once updated.
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<TagsJson>,
    /// The album's cover in the cache, else the image given with --artwork.
    /// For reading or copying only: don't move or change it.
    #[serde(skip_serializing_if = "Option::is_none")]
    artwork: Option<String>,
    /// The album the track was identified as.
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<AlbumJson>,
    /// What was (or would be) changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    changes: Vec<String>,
    /// Whether the file (or its copy) was written; none for a track given on
    /// the command line.
    #[serde(skip_serializing_if = "Option::is_none")]
    written: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TagsJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist: Option<String>,
    /// Each of the track's artists (the ARTISTS tag).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artists: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album_artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    track: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    track_total: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disc: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disc_total: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copyright: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    barcode: Option<String>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AlbumJson {
    /// "iTunes", "Deezer", "MusicBrainz" or "Spotify".
    source: String,
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    artist: String,
    title: String,
    /// "artwork", "appleId" or "name".
    matched_by: &'static str,
    /// Identified by names alone, with no cover to compare; worth checking.
    names_only: bool,
}

impl AlbumJson {
    fn new(a: &AlbumInfo, m: &Matched) -> AlbumJson {
        AlbumJson {
            source: a.source.clone(),
            id: a.id.clone(),
            url: a.url.clone(),
            artist: a.artist.clone(),
            title: a.title.clone(),
            matched_by: match m {
                Matched::Artwork => "artwork",
                Matched::AppleId => "appleId",
                Matched::SameRecording | Matched::Cache | Matched::Online => "name",
            },
            names_only: a.name_only,
        }
    }
}

/// The file's tags once `changes` are applied.
fn final_tags(info: &FileInfo, changes: &[Change]) -> TagsJson {
    let mut text: HashMap<&str, String> = info.text.iter().map(|(k, v)| (*k, v.clone())).collect();
    for (k, v) in [("title", &info.title), ("artist", &info.artist), ("album", &info.album)] {
        if !v.is_empty() {
            text.insert(k, v.clone());
        }
    }
    let (mut track, mut disc, mut artists) = (info.track, info.disc, info.artists.clone());
    for c in changes {
        match c {
            Change::Text(k, v) => {
                text.insert(k, v.clone());
            }
            Change::Artists(names) => artists = names.clone(),
            Change::Track(n, t) => track = (*n, *t),
            Change::Disc(n, t) => disc = (*n, *t),
            Change::Remove(k) => match *k {
                "track" => track.0 = None,
                "track_total" => track.1 = None,
                "disc" => disc.0 = None,
                "disc_total" => disc.1 = None,
                "artists" => artists.clear(),
                "cover" => {}
                k => {
                    text.remove(k);
                }
            },
        }
    }
    let mut get = |k: &str| text.remove(k);
    TagsJson {
        title: get("title"),
        artist: get("artist"),
        artists,
        album: get("album"),
        album_artist: get("album_artist"),
        track: track.0,
        track_total: track.1,
        disc: disc.0,
        disc_total: disc.1,
        isrc: get("isrc"),
        date: get("date"),
        genre: get("genre"),
        copyright: get("copyright"),
        label: get("publisher"),
        barcode: get("barcode"),
    }
}

/// The album's cover in the cache, unless --no-artwork.
fn artwork_json(common: &Common, fetcher: Option<&Fetcher>, album: Option<&AlbumInfo>) -> Option<String> {
    if common.no_artwork {
        return None;
    }
    let (a, f) = album.zip(fetcher)?;
    f.cache().artwork_path(a).map(|p| p.display().to_string())
}

fn set_error(records: &mut [TrackJson], e: String) {
    if let Some(r) = records.last_mut() {
        r.error = Some(e);
    }
}

fn print_json(tracks: &[TrackJson], notices: &[String]) {
    use std::io::Write as _;
    #[derive(serde::Serialize)]
    struct Doc<'a> {
        tracks: &'a [TrackJson],
        notices: &'a [String],
    }
    let doc = Doc { tracks, notices };
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer_pretty(&mut out, &doc);
    let _ = writeln!(out);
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

/// The files to update, each with where the result goes.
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
        for (tag, _) in PURCHASE_TAGS {
            let fourcc: [u8; 4] = tag.as_bytes().try_into().expect("4-byte atom name");
            if mp4.ilst().is_some_and(|i| i.get(&AtomIdent::Fourcc(fourcc)).is_some()) {
                info.purchase_tags.push(tag);
            }
        }
        info.purchase_sinf = !crate::m4a::find_purchase_sinf(path)?.is_empty();
        info.moov_last = crate::m4a::moov_after_mdat(path)?;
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
                Change::Remove(k) => match *k {
                    "track" => tag.remove_track(),
                    "track_total" => tag.remove_track_total(),
                    "disc" => tag.remove_disk(),
                    "disc_total" => tag.remove_disk_total(),
                    "artists" => tag.remove_key(ItemKey::TrackArtists),
                    "cover" => {
                        while !tag.pictures().is_empty() {
                            tag.remove_picture(0);
                        }
                    }
                    k => {
                        if let Some(ik) = item_key(k) {
                            tag.remove_key(ik);
                        }
                        if k == "publisher" {
                            // ID3's TPUB is read back as Publisher.
                            tag.remove_key(ItemKey::Publisher);
                        }
                    }
                },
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

    #[derive(clap::Parser)]
    struct Parsed {
        #[command(flatten)]
        args: MetadataArgs,
    }

    fn args(a: &[&str]) -> MetadataArgs {
        use clap::Parser as _;
        let mut args = Parsed::try_parse_from(std::iter::once("metadata").chain(a.iter().copied())).unwrap().args;
        args.resolve();
        args
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tracksplitter-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A cache holding one album, "Artist - Album", with the track "Song"
    /// second of two, and a cover.
    fn cache_with_album(dir: &Path) {
        let cache = Cache::new(dir.to_path_buf());
        let mut a = crate::lookup::empty_album();
        a.key = "itunes-42".into();
        a.source = "iTunes".into();
        a.id = "42".into();
        a.artist = "Artist".into();
        a.title = "Album".into();
        a.release_date = Some("2020-01-02".into());
        a.genre = Some("Pop".into());
        a.discs = vec![cache::DiscInfo { number: 1, track_count: 2 }];
        for (n, t) in [(1, "Intro"), (2, "Song")] {
            a.tracks.push(cache::TrackInfo {
                disc: 1,
                number: n,
                title: t.into(),
                artist: None,
                artists: Vec::new(),
                isrc: Some(format!("ISRC{n}")),
                duration_ms: None,
            });
        }
        let file = cache.save_artwork(&a.key, "jpg", b"not really a jpeg").unwrap();
        a.artwork = Some(cache::ArtworkInfo { file, width: 1, height: 1 });
        cache.save_album(&mut a).unwrap();
    }

    #[test]
    fn known_tags_replace_the_files_own() {
        let mut i = info(&[("album_artist", "Them")], (None, None));
        i.title = "Old".into();
        i.artist = "A, B".into();
        i.album = "Album".into();
        i.album_artist = "Them".into();
        let a = args(&["--title", "New", "--artist", "A,B", "--album-artist", "Us"]);
        let given = a.given().unwrap();
        let original = apply_known(&mut i, &given);
        assert_eq!(original.len(), 3);
        assert_eq!((original["title"].as_str(), original["album_artist"].as_str()), ("Old", "Them"));
        let mut c = plan(&i, &build_tags(&entry_for(&i), None, None), &[], false);
        force_given(&mut c, &i, &given, &original, &[]);
        assert_eq!(
            c,
            vec![Change::Text("title", "New".into()), Change::Text("album_artist", "Us".into())],
            "the artist, spaced as usual, is what the file has"
        );
        let tags = final_tags(&i, &c);
        assert_eq!(
            (tags.title.as_deref(), tags.artist.as_deref(), tags.album.as_deref(), tags.album_artist.as_deref()),
            (Some("New"), Some("A,B"), Some("Album"), Some("Us"))
        );
    }

    #[test]
    fn every_tag_can_be_given_and_empty_removes_it() {
        let mut i = info(
            &[("genre", "Mine"), ("date", "1999"), ("isrc", "OLD"), ("publisher", "Old Label")],
            (Some(3), Some(9)),
        );
        i.disc = (Some(1), Some(2));
        i.artist = "Solo".into();
        i.artists = vec!["Solo".into()];
        i.cover = Some(vec![1]);
        let a = args(&[
            "--artist", "A", "--artist", "B, C", "--genre", "", "--date", "2020-01-02", "--label", "New Label",
            "--barcode", "123", "--track", "4", "--track-total", "", "--disc-total", "3", "--artwork", "",
        ]);
        let given = a.given().unwrap();
        assert_eq!(given.get("artist"), Some("A, B, C"));
        let original = apply_known(&mut i, &given);
        // What the cache would have filled in, which the given tags replace.
        let mut c = vec![Change::Text("date", "2000".into()), Change::Track(Some(3), Some(10))];
        force_given(&mut c, &i, &given, &original, &[]);
        assert_eq!(
            c,
            vec![
                Change::Text("artist", "A, B, C".into()),
                Change::Text("date", "2020-01-02".into()),
                Change::Remove("genre"),
                Change::Text("publisher", "New Label".into()),
                Change::Text("barcode", "123".into()),
                Change::Artists(vec!["A".into(), "B, C".into()]),
                Change::Track(Some(4), None),
                Change::Remove("track_total"),
                Change::Disc(Some(1), Some(3)),
                Change::Remove("cover"),
            ]
        );
        let describe: Vec<String> = c.iter().map(Change::describe).collect();
        assert!(describe.contains(&"removed track total".to_string()), "{describe:?}");
        let tags = final_tags(&i, &c);
        assert_eq!(
            tags,
            TagsJson {
                artist: Some("A, B, C".into()),
                artists: vec!["A".into(), "B, C".into()],
                track: Some(4),
                disc: Some(1),
                disc_total: Some(3),
                isrc: Some("OLD".into()),
                date: Some("2020-01-02".into()),
                label: Some("New Label".into()),
                barcode: Some("123".into()),
                ..TagsJson::default()
            }
        );

        // Removing the artist removes the list too; a value the file already
        // has is no change.
        let a = args(&["--artist", "", "--isrc", "OLD"]);
        let given = a.given().unwrap();
        let original = apply_known(&mut i, &given);
        let mut c = Vec::new();
        force_given(&mut c, &i, &given, &original, &[]);
        assert_eq!(c, vec![Change::Remove("artist"), Change::Remove("artists")]);

        let err = |a: &[&str]| args(a).given().unwrap_err();
        assert!(err(&["--track", "x"]).contains("--track needs a number"));
        assert!(err(&["--disc", "0"]).contains("--disc needs a number"));
        assert!(err(&["--artist", "A", "--artist", ""]).contains("empty --artist"));
    }

    #[test]
    fn only_names_and_artwork_can_be_given_with_lookup() {
        let conflict = |a: &[&str], files| args(a).given().unwrap().lookup_conflict(files);
        assert_eq!(conflict(&["--title", "T", "--artist", "A", "--artist", "B", "--album", "X"], true), None);
        assert_eq!(conflict(&["--title", "T", "--artwork", "a.png"], false), None);
        assert!(conflict(&["--genre", "Pop"], false).unwrap().contains("--genre can't"));
        assert!(conflict(&["--label", "L"], false).unwrap().contains("--label can't"));
        assert!(conflict(&["--disc-total", "2"], false).unwrap().contains("--disc-total can't"));
        assert!(conflict(&["--title", ""], false).unwrap().contains("empty --title"));
        assert!(conflict(&["--artwork", ""], false).unwrap().contains("empty --artwork"));
        assert!(conflict(&["--artwork", "a.png"], true).unwrap().contains("with files"));
    }

    #[test]
    fn looks_up_online_only_with_lookup() {
        let a = args(&[]);
        assert!(a.common.no_lookup, "the metadata command only reads the cache by default");
        assert!(!args(&["--lookup"]).common.no_lookup);
        assert!(args(&["--lookup", "--no-lookup"]).common.no_lookup, "the last one wins");
        assert!(run(args(&["--refresh-lookup", "x.m4a", "--json"])).unwrap_err().contains("needs --lookup"));
    }

    #[test]
    fn final_tags_include_what_the_file_has_and_the_changes() {
        let mut i = info(&[("genre", "Mine")], (Some(3), None));
        i.title = "T".into();
        i.artists = vec!["X".into()];
        let c = vec![
            Change::Track(Some(3), Some(9)),
            Change::Text("publisher", "Label".into()),
            Change::Artists(vec!["Y".into(), "Z".into()]),
        ];
        let tags = final_tags(&i, &c);
        assert_eq!(
            tags,
            TagsJson {
                title: Some("T".into()),
                artists: vec!["Y".into(), "Z".into()],
                track: Some(3),
                track_total: Some(9),
                genre: Some("Mine".into()),
                label: Some("Label".into()),
                ..TagsJson::default()
            }
        );
    }

    #[test]
    fn looks_up_a_track_given_on_the_command_line() {
        let dir = temp_dir("known");
        cache_with_album(&dir);
        let cache_dir = dir.to_str().unwrap();
        let a = args(&["--cache-dir", cache_dir, "--artist", "Artist", "--album", "Album", "--title", "Song"]);
        let (r, notices) = known_record(&a, &a.given().unwrap()).unwrap();
        assert!(notices.is_empty(), "{notices:?}");
        let tags = r.tags.unwrap();
        assert_eq!((tags.track, tags.track_total, tags.isrc.as_deref()), (Some(2), Some(2), Some("ISRC2")));
        assert_eq!((tags.date.as_deref(), tags.album_artist.as_deref()), (Some("2020-01-02"), Some("Artist")));
        let album = r.album.unwrap();
        assert_eq!((album.source.as_str(), album.id.as_str(), album.matched_by), ("iTunes", "42", "name"));
        let art = PathBuf::from(r.artwork.unwrap());
        assert!(art.starts_with(&dir) && art.is_file(), "{}", art.display());
        assert!(r.path.is_none() && r.written.is_none());

        let a = args(&["--cache-dir", cache_dir, "--artist", "Artist", "--album", "Album", "--title", "Song", "--artwork", "", "--genre", ""]);
        let (r, _) = known_record(&a, &a.given().unwrap()).unwrap();
        assert!(r.album.is_some() && r.artwork.is_none(), "an empty --artwork leaves out the cover");
        assert_eq!(r.tags.unwrap().genre, None, "and an empty tag the cached value");

        let a = args(&["--cache-dir", cache_dir, "--artist", "Nobody", "--album", "Nothing", "--title", "Song"]);
        let (r, _) = known_record(&a, &a.given().unwrap()).unwrap();
        assert!(r.album.is_none() && r.artwork.is_none());
        assert!(r.warnings[0].starts_with("album not identified"), "{:?}", r.warnings);
        assert_eq!(r.tags.unwrap().title.as_deref(), Some("Song"));

        let a = args(&["--no-lookup", "--cache-dir", cache_dir, "--artist", "Artist", "--album", "Album", "--title", "Song"]);
        let (r, _) = known_record(&a, &a.given().unwrap()).unwrap();
        assert!(r.album.is_none() && r.warnings.is_empty(), "--no-lookup doesn't read the cache");
        assert_eq!(r.tags.unwrap().track, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_track_not_identified_fails_unless_only_the_cache_was_used() {
        let dir = temp_dir("exit");
        cache_with_album(&dir);
        let cache_dir = dir.to_str().unwrap();
        // --dry-run stays offline even with --lookup.
        let run_for = |artist: &str, how: &[&str]| {
            let base = ["--cache-dir", cache_dir, "--artist", artist, "--album", "Album", "--title", "Song"];
            run(args(&[how, &base[..]].concat()))
        };
        assert!(run_for("Artist", &["--lookup", "--dry-run"]).is_ok());
        assert!(run_for("Nobody", &["--lookup", "--dry-run"]).unwrap_err().contains("identified"));
        assert!(run_for("Nobody", &[]).is_ok(), "only the cache was used");
        assert!(run_for("Nobody", &["--no-lookup"]).is_ok());
        crate::set_json_output(false);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn given_artwork_identifies_the_album_and_is_not_cached() {
        let dir = temp_dir("artwork");
        let cache_dir = dir.join("cache");
        cache_with_album(&cache_dir);
        // A real cover for the cached album, and a different picture.
        let cover = dir.join("cover.png");
        let other = dir.join("other.png");
        image::RgbImage::from_fn(64, 64, |x, _| image::Rgb([(x * 4) as u8, 0, 200])).save(&cover).unwrap();
        image::RgbImage::from_fn(64, 64, |_, y| image::Rgb([0, (y * 4) as u8, 0])).save(&other).unwrap();
        let cache = Cache::new(cache_dir.clone());
        let mut a = cache.album("itunes-42").unwrap();
        a.fingerprint = crate::lookup::fingerprint_hex(&std::fs::read(&cover).unwrap()).unwrap();
        a.name_only = true;
        cache.save_album(&mut a).unwrap();
        let artwork_files = || std::fs::read_dir(cache_dir.join("artwork")).unwrap().count();
        let before = artwork_files();

        let look_up = |art: &Path, artist: &str| {
            let a = args(&[
                "--cache-dir", cache_dir.to_str().unwrap(), "--artist", artist, "--album", "Album",
                "--title", "Song", "--artwork", art.to_str().unwrap(),
            ]);
            known_record(&a, &a.given().unwrap()).unwrap().0
        };
        let r = look_up(&cover, "Artist");
        let album = r.album.unwrap();
        assert_eq!((album.matched_by, album.names_only), ("artwork", false), "the cover confirms the album");
        assert!(r.artwork.unwrap().contains("/cache/artwork/"), "the cached cover comes first");

        let r = look_up(&other, "Nobody");
        assert!(r.album.is_none());
        let given = std::fs::canonicalize(&other).unwrap();
        assert_eq!(r.artwork.as_deref(), Some(given.to_str().unwrap()), "else the given image");
        assert_eq!(artwork_files(), before, "no image was copied into the cache");

        let a = args(&["--no-lookup", "--title", "Song", "--artwork", dir.join("missing.png").to_str().unwrap()]);
        assert!(known_record(&a, &a.given().unwrap()).unwrap_err().contains("cannot read"));
        std::fs::write(dir.join("text.png"), "not an image").unwrap();
        let a = args(&["--no-lookup", "--title", "Song", "--artwork", dir.join("text.png").to_str().unwrap()]);
        assert!(known_record(&a, &a.given().unwrap()).unwrap_err().contains("isn't an image"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn given_artwork_replaces_a_files_cover() {
        let dir = temp_dir("replace");
        let path = dir.join("a.m4a");
        let old = dir.join("old.png");
        let new = dir.join("new.png");
        image::RgbImage::from_pixel(32, 32, image::Rgb([200, 0, 0])).save(&old).unwrap();
        image::RgbImage::from_fn(300, 200, |x, _| image::Rgb([0, x as u8, 0])).save(&new).unwrap();
        let ok = ffmpeg(&["-metadata", "title=T"], &path);
        if !ok {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        write_tags(&path, "m4a", &[], Some(&std::fs::read(&old).unwrap()), &[]).unwrap();
        let cache = dir.join("cache");
        let run_with = |extra: &[&str]| {
            let base = ["--no-lookup", "--no-decode-check", "--cache-dir", cache.to_str().unwrap()];
            run(args(&[&base[..], extra, &[path.to_str().unwrap()]].concat()))
        };
        let art = new.to_str().unwrap();
        run_with(&["--json", "--artwork", art]).unwrap();
        let cover = |p: &Path| read_info(p, "m4a").unwrap().cover.unwrap();
        assert_eq!(cover(&path), std::fs::read(&old).unwrap(), "--json alone changes nothing");

        run_with(&["--in-place", "--artwork-max-size", "150", "--artwork", art]).unwrap();
        assert_eq!(cover(&path), std::fs::read(&new).unwrap(), "embedded exactly as given, unscaled");
        assert!(!cache.join("scaled").exists(), "nothing cached");
        crate::set_json_output(false);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lists_albums_with_a_track_when_no_album_is_given() {
        let dir = temp_dir("search");
        let cache_dir = dir.to_str().unwrap();
        let search = |extra: &[&str]| {
            let base = ["--cache-dir", cache_dir, "--artist", "K'naan", "--title", "Wavin' Flag"];
            let a = args(&[&base[..], extra].concat());
            search_records(&a, &a.given().unwrap())
        };
        let (records, notices) = search(&[]).unwrap();
        assert!(records.is_empty());
        assert!(notices[0].contains("isn't in the cache"), "{notices:?}");

        let m = |album: &str, disc_total| cache::TrackMatch {
            source: "iTunes".into(),
            album_id: album.len().to_string(),
            album: album.into(),
            album_artist: "K'naan".into(),
            title: "Wavin' Flag".into(),
            artist: "K'naan".into(),
            track: Some(7),
            disc: Some(1),
            disc_total: Some(disc_total),
            artwork_url: Some(format!("https://art/{album}.jpg")),
            ..cache::TrackMatch::default()
        };
        let saved = cache::TrackSearch {
            query: String::new(),
            matches: vec![m("Troubadour", 1), m("Deluxe", 2), m("Single", 1)],
            checked_at: cache::now(),
            spotify: false,
        };
        let key = crate::lookup::track_search_key("K'naan", "", "Wavin' Flag");
        Cache::new(dir.clone()).save_track_search(&key, &saved).unwrap();

        let (records, notices) = search(&["--limit", "2"]).unwrap();
        assert!(notices.is_empty(), "{notices:?}");
        assert_eq!(records.len(), 2, "--limit");
        let r = &records[0];
        assert_eq!(r.artwork.as_deref(), Some("https://art/Troubadour.jpg"), "a link, not a cached file");
        let album = r.album.as_ref().unwrap();
        assert_eq!((album.title.as_str(), album.names_only), ("Troubadour", true));
        let tags = |i: usize| records[i].tags.as_ref().unwrap();
        assert_eq!((tags(0).track, tags(0).disc), (Some(7), None), "no disc number on a single disc");
        assert_eq!((tags(1).disc, tags(1).disc_total), (Some(1), Some(2)));

        assert!(search(&["--artwork", "missing.png"]).unwrap_err().contains("cannot read"));
        assert!(search(&["--no-lookup"]).unwrap_err().contains("--no-lookup skips"));
        let no_title = args(&["--cache-dir", cache_dir, "--artist", "K'naan"]);
        assert!(search_records(&no_title, &no_title.given().unwrap()).unwrap_err().contains("--title"));
        let (records, _) = search(&["--genre", "Pop", "--track", ""]).unwrap();
        let tags = records[0].tags.as_ref().unwrap();
        assert_eq!((tags.genre.as_deref(), tags.track), (Some("Pop"), None), "given tags replace the album's");
        assert_eq!(tags.album.as_deref(), Some("Troubadour"), "each album's own names are kept");
        let (records, _) = search(&["--artwork", ""]).unwrap();
        assert!(records.iter().all(|r| r.artwork.is_none()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn needs_files_or_tags_and_somewhere_to_write() {
        let err = |a: &[&str]| run(args(a)).unwrap_err();
        assert!(err(&[]).contains("--title"));
        assert!(err(&["--title", " "]).contains("give --title and --artist"), "an empty title can't be searched for");
        assert!(err(&["--title", "T", "--in-place"]).contains("need audio files"));
        assert!(err(&["some.m4a"]).contains("--json"));
        assert!(err(&["some.m4a", "--json", "--lookup", "--artwork", "a.jpg"]).contains("can't be used with --lookup"));
    }

    #[test]
    fn json_alone_changes_no_files_and_known_tags_are_written() {
        let dir = temp_dir("json");
        let path = dir.join("a.m4a");
        if !ffmpeg(&["-metadata", "title=Old", "-metadata", "artist=Artist", "-metadata", "album=Album"], &path) {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let cache = dir.join("cache");
        cache_with_album(&cache);
        let before = std::fs::read(&path).unwrap();
        let file = path.to_str().unwrap();
        let common = ["--no-decode-check", "--cache-dir", cache.to_str().unwrap()];
        let run_with = |extra: &[&str]| run(args(&[&common[..], extra, &[file]].concat()));
        run_with(&["--json", "--title", "Song"]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before, "--json alone only reads");

        // The cached cover isn't a real image, so it can't be embedded.
        run_with(&["--in-place", "--no-artwork", "--title", "Song"]).unwrap();
        let after = read_info(&path, "m4a").unwrap();
        assert_eq!((after.title.as_str(), after.track), ("Song", (Some(2), Some(2))), "found by the given title");

        // --no-lookup doesn't use the cache either.
        let path = dir.join("b.m4a");
        ffmpeg(&["-metadata", "title=Song", "-metadata", "artist=Artist", "-metadata", "album=Album"], &path);
        let file = path.to_str().unwrap();
        run(args(&[&common[..], &["--no-lookup", "--in-place", "--no-artwork", "--genre", "Pop", file]].concat())).unwrap();
        let after = read_info(&path, "m4a").unwrap();
        assert_eq!(after.track, (None, None), "nothing from the cached album");
        assert_eq!(after.text.get("genre").map(String::as_str), Some("Pop"), "the given tags are still written");
        crate::set_json_output(false);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn moves_moov_to_the_front() {
        let dir = temp_dir("moov");
        let path = dir.join("a.m4a");
        // Without +faststart, ffmpeg writes moov after the audio.
        if !ffmpeg(&["-metadata", "title=Song"], &path) {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let file = path.to_str().unwrap();
        let info = read_info(&path, "m4a").unwrap();
        assert!(info.moov_last);
        let before = std::fs::read(&path).unwrap();
        let run_with = |extra: &[&str]| run(args(&[&["--no-lookup", "--no-decode-check"][..], extra, &[file]].concat()));

        run_with(&["--json"]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before, "--json alone only reads");

        run_with(&["--in-place"]).unwrap();
        let after = read_info(&path, "m4a").unwrap();
        assert!(!after.moov_last, "moved even with no tags to add");
        assert_eq!(after.title, "Song");
        assert!(decodes(&path));
        let moved = std::fs::read(&path).unwrap();
        run_with(&["--in-place"]).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), moved, "nothing left to do");
        crate::set_json_output(false);
        std::fs::remove_dir_all(&dir).unwrap();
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

    /// Tags given as "" are removed from the file. Needs ffmpeg on the PATH;
    /// skipped otherwise.
    #[test]
    fn removes_tags_in_every_format() {
        let dir = temp_dir("remove");
        let tags = ["-metadata", "title=Song", "-metadata", "artist=Band", "-metadata", "album=Record"];
        let set = vec![
            Change::Track(Some(3), Some(9)),
            Change::Disc(Some(1), Some(2)),
            Change::Text("genre", "Pop".into()),
            Change::Text("publisher", "Label Co".into()),
            Change::Artists(vec!["A".into(), "B".into()]),
        ];
        let remove = ["track_total", "disc", "disc_total", "genre", "publisher", "artists", "album", "cover"];
        for ext in ["m4a", "mp3", "flac"] {
            let path = dir.join(format!("t.{ext}"));
            if !ffmpeg(&tags, &path) {
                eprintln!("ffmpeg not available; skipping");
                return;
            }
            write_tags(&path, ext, &set, Some(&png([1, 2, 3], 16)), &[]).unwrap();
            let changes: Vec<Change> = remove.iter().map(|k| Change::Remove(k)).collect();
            write_tags(&path, ext, &changes, None, &[]).unwrap();
            let i = read_info(&path, ext).unwrap();
            assert_eq!(i.track, (Some(3), None), "{ext}");
            assert_eq!(i.disc, (None, None), "{ext}");
            assert!(!i.text.contains_key("genre") && !i.text.contains_key("publisher"), "{ext}: {:?}", i.text);
            assert!(i.artists.is_empty() && i.album.is_empty() && i.cover.is_none(), "{ext}");
            assert_eq!((i.title.as_str(), i.artist.as_str()), ("Song", "Band"), "{ext}: the rest is kept");
            if ext == "m4a" {
                assert!(!std::fs::read(&path).unwrap().windows(7).any(|w| w == b"ARTISTS"), "no ARTISTS item");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Old iTunes Plus purchases carry the buyer's email in an apID tag and
    /// the account name in ownr; purchases also have the purchase date
    /// (purd), store (sfID) and account type (akID). Needs ffmpeg on the
    /// PATH; skipped otherwise.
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
        t.set_data(mp4ameta::Fourcc(*b"purd"), mp4ameta::Data::Utf8("2021-03-29 12:34:56".into()));
        t.set_data(mp4ameta::Fourcc(*b"sfID"), mp4ameta::Data::BeSigned(143455u32.to_be_bytes().to_vec()));
        t.set_data(mp4ameta::Fourcc(*b"akID"), mp4ameta::Data::BeSigned(vec![1]));
        t.set_data(mp4ameta::Fourcc(*b"cnID"), mp4ameta::Data::BeSigned(426878348u32.to_be_bytes().to_vec()));
        t.write_to_path(&path).unwrap();

        let before = read_info(&path, "m4a").unwrap();
        assert_eq!(before.purchase_tags, vec!["apID", "ownr", "purd", "sfID", "akID"]);

        write_tags(&path, "m4a", &[], None, &before.purchase_tags).unwrap();

        let after = read_info(&path, "m4a").unwrap();
        assert!(after.purchase_tags.is_empty());
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(17).any(|w| w == b"buyer@example.com"), "email is gone from the file");
        assert!(!bytes.windows(10).any(|w| w == b"Jane Buyer"), "name is gone from the file");
        assert!(!bytes.windows(19).any(|w| w == b"2021-03-29 12:34:56"), "purchase date is gone from the file");
        for tag in [b"purd", b"sfID", b"akID"] {
            assert!(!bytes.windows(4).any(|w| w == tag), "{} is gone", String::from_utf8_lossy(tag));
        }
        assert_eq!(after.apple_track_id, Some(426878348), "Apple's track ID is kept");
        assert_eq!((after.title.as_str(), after.artist.as_str()), ("Song", "Band"));
        assert!(decodes(&path));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
