//! TrackSplitter: split an OBS recording into per-track audio files using the
//! accompanying `*.media.json` description. Requires `ffmpeg` on the PATH (or
//! passed via `--ffmpeg`).

/// Like println!/eprintln!, but a failed write is ignored. If whatever reads
/// the output stops early (e.g. `| head`), the run still finishes its work
/// instead of stopping partway through a file. With JSON output on, `out!`
/// writes to stderr, keeping stdout for the JSON. Lines from both macros also
/// go to the log file, if one is open (see `open_log`).
macro_rules! out {
    () => { out!("") };
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let line = format!($($t)*);
        if $crate::json_output() {
            let _ = writeln!(std::io::stderr(), "{line}");
        } else {
            let _ = writeln!(std::io::stdout(), "{line}");
        }
        $crate::log_line(&line);
    }};
}
macro_rules! err {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let line = format!($($t)*);
        let _ = writeln!(std::io::stderr(), "{line}");
        $crate::log_line(&line);
    }};
}

mod artwork;
mod cache;
mod lookup;
mod m4a;
#[cfg(test)]
mod mock;
mod metadata;
mod silence;
mod spotify;

use clap::{Parser, ValueEnum};
use serde::Deserialize;
use cache::{AlbumInfo, Cache, TrackInfo};
use artwork::Scaler;
use lookup::{Fetcher, Outcome, Query};
use std::collections::HashMap;
use std::rc::Rc;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    video: String,
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    start: Option<String>,
    end: Option<String>,
    start_seconds: Option<f64>,
    end_seconds: Option<f64>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    album_artist: String,
    artwork: Option<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Format {
    /// AAC in an .m4a container (re-encoded)
    M4a,
    /// MP3 (re-encoded, LAME)
    Mp3,
    /// FLAC (lossless encode of the decoded source audio)
    Flac,
    /// Uncompressed WAV (no metadata or artwork)
    Wav,
}

impl Format {
    fn ext(self) -> &'static str {
        match self {
            Format::M4a => "m4a",
            Format::Mp3 => "mp3",
            Format::Flac => "flac",
            Format::Wav => "wav",
        }
    }
    fn supports_artwork(self) -> bool {
        !matches!(self, Format::Wav)
    }
    fn supports_tags(self) -> bool {
        !matches!(self, Format::Wav)
    }
}

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Split an OBS recording into audio tracks using its media JSON file",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,

    #[command(flatten)]
    split: SplitArgs,
}

#[derive(clap::Subcommand, Debug)]
enum Cmd {
    /// Fill in missing metadata (track numbers, release date, cover, ...) of
    /// existing audio files, whether or not TrackSplitter made them, or look
    /// up the metadata of a track given by --title, --artist and --album
    #[command(alias = "repair")]
    Metadata(metadata::MetadataArgs),
}

#[derive(clap::Args, Debug)]
struct SplitArgs {
    /// Path to the recording's .media.json file
    #[arg(required = true)]
    json: Option<PathBuf>,

    /// Output directory [default: "<json name>.tracks" next to the JSON file]
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Output audio format
    #[arg(short, long, value_enum, default_value_t = Format::M4a)]
    format: Format,

    /// Bitrate for lossy formats (m4a, mp3)
    #[arg(short, long, default_value = "256k")]
    bitrate: String,

    /// Skip entries shorter than this many seconds (e.g. partial tracks)
    #[arg(long, default_value_t = 0.0)]
    min_duration: f64,

    /// Don't check each track's part of the recording for dropouts (moments
    /// where the recording lost its audio)
    #[arg(long)]
    no_dropout_check: bool,

    /// ffmpeg executable to use
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: PathBuf,

    /// Don't look up albums online. By default each album is identified
    /// (iTunes, Deezer, MusicBrainz, Spotify) using its artwork, to add
    /// track/disc numbers, release date, genre, etc. and the full-size cover.
    /// Results are cached and shared between runs.
    #[arg(long, conflicts_with = "refresh_lookup")]
    no_lookup: bool,

    #[command(flatten)]
    common: Common,
}

/// Options shared by splitting and the metadata command.
#[derive(clap::Args, Debug)]
struct Common {
    /// Don't embed artwork
    #[arg(long)]
    no_artwork: bool,

    /// Scale embedded artwork down so its longest side is at most this many
    /// pixels (0 = no limit). Cached full-size covers are kept unchanged.
    #[arg(long, value_name = "PX", default_value_t = 1400)]
    artwork_max_size: u32,

    /// No online lookup: set from split's --no-lookup, or the metadata
    /// command's default (it looks up only with --lookup).
    #[arg(skip)]
    no_lookup: bool,

    /// Ignore cached lookup results and search online again
    #[arg(long)]
    refresh_lookup: bool,

    /// iTunes Store country to look in first, as a two-letter code (e.g. ca),
    /// before the US store. Use your Apple account's country: some albums are
    /// only sold in some countries.
    #[arg(long, value_name = "CC", value_parser = parse_country)]
    itunes_country: Option<String>,

    /// Least time between Spotify requests, in milliseconds. Spotify blocks
    /// apps that send too many requests, sometimes for many hours, and doesn't
    /// publish its limit; the default is a cautious pace for large runs.
    #[arg(long, value_name = "MS", default_value_t = spotify::DEFAULT_INTERVAL_MS)]
    spotify_interval: u64,

    /// User-Agent sent to the lookup services. MusicBrainz asks that it name
    /// the application and a way to contact whoever runs it, such as
    /// "MyTool/1.0 ( contact-url-or-email )".
    #[arg(
        long,
        value_name = "TEXT",
        env = "TRACKSPLITTER_USER_AGENT",
        default_value = lookup::DEFAULT_USER_AGENT,
        value_parser = parse_user_agent
    )]
    user_agent: String,

    /// Where TrackSplitter keeps its cache and Spotify credentials file
    /// [default: $TRACKSPLITTER_DIR if set, else ~/.cache/tracksplitter, or
    /// %USERPROFILE%\.cache\tracksplitter on Windows]
    #[arg(long)]
    cache_dir: Option<PathBuf>,

    /// Show each album candidate that was checked during lookup
    #[arg(short, long)]
    verbose: bool,

    /// Overwrite existing output files
    #[arg(short = 'y', long)]
    overwrite: bool,

    /// Show what would be done without writing anything
    #[arg(short = 'n', long)]
    dry_run: bool,
}

/// The summary's sections: each track on its own line, with each of its
/// problems on a line below it, indented two more spaces.
fn summary_lines(
    failed: &[(String, Vec<String>)],
    attention: &[(String, Vec<String>)],
    notices: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    for (title, tracks) in [("Failed", failed), ("Check these tracks", attention)] {
        if tracks.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(format!("{title} ({}):", tracks.len()));
        for (track, problems) in tracks {
            lines.push(format!("  {track}"));
            lines.extend(problems.iter().map(|p| format!("    {p}")));
        }
    }
    if !notices.is_empty() {
        lines.push(String::new());
        lines.push(format!("Notices ({}):", notices.len()));
        lines.extend(notices.iter().map(|n| format!("  {n}")));
    }
    lines
}

/// Exit codes: 0 on success, 1 if anything failed, 2 for invalid arguments
/// (clap's standard). See "Exit codes" in the README.
static JSON_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether stdout is reserved for JSON output.
pub(crate) fn json_output() -> bool {
    JSON_OUTPUT.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn set_json_output(on: bool) {
    JSON_OUTPUT.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Where `out!` copies its lines, if anywhere.
static LOG: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

/// Copy everything `out!` and `err!` print into `path` from now on. Runs are added to
/// the end, each under a line with its time and command line, so a later run
/// that skips existing tracks doesn't lose what an earlier one found.
fn open_log(path: &Path) -> Result<(), String> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    let separator = if file.metadata().is_ok_and(|m| m.len() > 0) { "\n" } else { "" };
    let header = format!("{separator}=== {} UTC: {}", utc_time(cache::now()), shell_join(&args));
    writeln!(file, "{header}").map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    Ok(())
}

/// Add a line to the log, if one is open. A failed write is ignored, like a
/// failed write to stdout.
pub(crate) fn log_line(line: &str) {
    use std::io::Write as _;
    if let Some(file) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(file, "{line}");
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Some(Cmd::Metadata(args)) => metadata::run(args),
        None => run(cli.split),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            err!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Add a notice when Spotify is rate limiting this app, so it's clear why
/// Spotify lookups were skipped and when to run again.
pub(crate) fn spotify_notice(fetcher: Option<&Fetcher>, report: &mut Report) {
    if let Some(until) = fetcher.and_then(Fetcher::spotify_blocked_until) {
        let now = cache::now();
        let reason = spotify::reason_text(fetcher.and_then(Fetcher::spotify_block_reason));
        report.notice(format!(
            "Spotify is rate limiting this app{reason} for another {} (until {} UTC), so Spotify lookups were skipped. \
             Run again after that to fill in what's missing.",
            spotify::wait_text(until.saturating_sub(now)),
            utc_time(until)
        ));
    }
}

/// "2026-11-17 16:55:03.123" for a Unix time in milliseconds (UTC).
pub(crate) fn utc_timestamp(ms: u64) -> String {
    format!("{}:{:02}.{:03}", utc_time(ms / 1000), ms / 1000 % 60, ms % 1000)
}

/// "2026-11-17 16:55" for a Unix time.
fn utc_time(secs: u64) -> String {
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let rem = secs % 86_400;
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

/// The names for a track's ARTISTS tag (see `cache::track_artists`). A list
/// joined with ", " is split by checking the names on Spotify, when online and
/// the album's source didn't list the track's artists.
pub(crate) fn artists_for(
    fetcher: Option<&mut Fetcher>,
    artist: &str,
    track: Option<&TrackInfo>,
    online: bool,
) -> Vec<String> {
    let names = cache::track_artists(artist, track);
    if !names.is_empty() || !online || track.is_some_and(|t| !t.artists.is_empty()) {
        return names;
    }
    fetcher.and_then(|f| f.split_artist_list(artist)).unwrap_or_default()
}

/// "the audio drops out at 1:33.22 (69 ms)", for the summary.
pub(crate) fn dropout_message(gaps: &[silence::Gap]) -> String {
    format!(
        "the audio drops out at {}; the recording may have lost audio there",
        silence::describe(gaps)
    )
}

fn run(mut cli: SplitArgs) -> Result<(), String> {
    cli.common.no_lookup = cli.no_lookup;
    let json = cli.json.clone().ok_or("no .media.json file given")?;
    let text = std::fs::read_to_string(&json).map_err(|e| format!("cannot read {}: {e}", json.display()))?;
    let rec: Recording =
        serde_json::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", json.display()))?;

    // Paths inside the JSON are relative to the JSON file's directory.
    let base = json
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let video = base.join(&rec.video);
    if !video.is_file() {
        return Err(format!("recording not found: {}", video.display()));
    }

    let out_dir = cli.output.clone().unwrap_or_else(|| {
        let name = json.file_name().unwrap_or_default().to_string_lossy();
        let stem = name
            .strip_suffix(".media.json")
            .or_else(|| name.strip_suffix(".json"))
            .unwrap_or(&name);
        base.join(format!("{stem}.tracks"))
    });

    if rec.entries.is_empty() {
        out!("No entries in {}", json.display());
        return Ok(());
    }
    if !cli.common.dry_run {
        std::fs::create_dir_all(&out_dir)
            .map_err(|e| format!("cannot create {}: {e}", out_dir.display()))?;
        if let Err(e) = open_log(&out_dir.join("_log.txt")) {
            err!("warning: {e}");
        }
    }

    let mut report = Report::default();
    let cache_dir = cli.common.cache_dir.clone().or_else(Cache::default_dir);
    let mut fetcher = make_fetcher(&cli.common, &mut report);
    let albums = match fetcher.as_mut() {
        Some(f) => {
            let mut albums = resolve_albums(&cli.common, &rec.entries, &base, f);
            if !cli.common.dry_run {
                complete_isrcs(&mut albums, f, cli.common.refresh_lookup);
            }
            albums
        }
        None => Vec::new(),
    };
    let mut cache = fetcher;

    let mut scaler = Scaler::new(
        &cache_dir.unwrap_or_else(|| std::env::temp_dir().join("tracksplitter")),
        cli.common.artwork_max_size,
    );

    let width = rec.entries.len().to_string().len().max(2);
    for (i, entry) in rec.entries.iter().enumerate() {
        let num = i + 1;
        let label = display_name(entry, num);
        let (start, end) = match entry_times(entry) {
            Some(t) => t,
            None => {
                report.fail(num, &label, "missing or invalid start/end time");
                continue;
            }
        };
        let duration = end - start;
        if duration <= 0.0 {
            report.fail(num, &label, "end is not after start");
            continue;
        }
        if duration < cli.min_duration {
            out!("[{num}] skipped \"{label}\": {duration:.1}s is shorter than --min-duration");
            report.short += 1;
            continue;
        }

        let file_name = format!(
            "{:0width$} - {}.{}",
            num,
            sanitize(&label),
            cli.format.ext()
        );
        let out_path = out_dir.join(file_name);
        if out_path.exists() && !cli.common.overwrite && !cli.common.dry_run {
            out!("[{num}] exists, skipping (use -y to overwrite): {}", out_path.display());
            report.existing += 1;
            continue;
        }

        let mut attention = Vec::new();
        let recorded_art = entry.artwork.as_ref().map(|a| base.join(a)).filter(|p| {
            let ok = p.is_file();
            if !ok {
                attention.push(format!("recorded artwork file is missing: {}", p.display()));
            }
            ok
        });
        let resolution = albums.get(i);
        let resolved = resolution.and_then(|r| r.as_ref().ok());
        let album = resolved.map(|r| r.album.as_ref());
        let track = album.and_then(|a| a.find_track(&entry.title, Some(duration)));

        let artwork = if cli.common.no_artwork || !cli.format.supports_artwork() {
            None
        } else {
            album
                .zip(cache.as_ref())
                .and_then(|(a, f)| f.cache().artwork_path(a))
                .or(recorded_art)
                .map(|p| {
                    scaler.fit(&p, !cli.common.dry_run).unwrap_or_else(|e| {
                        attention.push(format!("{e}; artwork embedded at full size"));
                        p
                    })
                })
        };

        let tags = if cli.format.supports_tags() { build_tags(entry, album, track) } else { Vec::new() };
        let artists = if cli.format.supports_tags() {
            artists_for(cache.as_mut(), &entry.artist, track, !cli.common.dry_run)
        } else {
            Vec::new()
        };
        // ffmpeg drops ISRC, label and barcode from .m4a; they're added afterwards.
        let (tags, freeform) = match cli.format {
            Format::M4a => m4a::split_tags(tags),
            _ => (tags, Vec::new()),
        };
        let args = ffmpeg_args(&cli, &video, start, duration, &tags, artwork.as_deref(), &out_path);
        let mut notes = Vec::new();
        if let (Some(a), Some(t)) = (album, track) {
            let mut n = format!("track {}", t.number);
            if let Some(total) = a.track_count(t.disc) {
                n.push_str(&format!("/{total}"));
            }
            if a.disc_count() > 1 {
                n.push_str(&format!(", disc {}/{}", t.disc, a.disc_count()));
            }
            notes.push(n);
        }
        if entry.artwork.is_none() {
            attention.push("no artwork recorded".into());
        }
        match resolution {
            Some(Ok(r)) => {
                if let Some(how) = r.matched.describe(&r.album) {
                    attention.push(how);
                }
                if track.is_none() {
                    attention.push(format!(
                        "not found in the track list of {} - {} ({}), so it has no track number",
                        r.album.artist, r.album.title, r.album.source
                    ));
                }
            }
            Some(Err(reason)) => attention.push(format!("album not identified ({reason})")),
            None => {}
        }
        notes.extend(attention.iter().cloned());
        let track_note = if notes.is_empty() { String::new() } else { format!(" [{}]", notes.join("; ")) };
        out!(
            "[{num}] {} -> {} ({}){track_note}",
            fmt_time(start),
            fmt_time(end),
            out_path.display()
        );
        if cli.common.dry_run {
            out!("     {} {}", cli.ffmpeg.display(), shell_join(&args));
            if !freeform.is_empty() {
                let list: Vec<String> = freeform.iter().map(|(k, v)| format!("{k}={v}")).collect();
                out!("     then add to the .m4a: {}", list.join(", "));
            }
            report.attend(num, &label, attention);
            report.written += 1;
            continue;
        }

        // ffmpeg's errors are passed on through err!, so they're logged too.
        let ran = Command::new(&cli.ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("failed to run {}: {e} (is ffmpeg installed?)", cli.ffmpeg.display()))?;
        for line in String::from_utf8_lossy(&ran.stderr).lines() {
            err!("{line}");
        }
        let status = ran.status;
        if !status.success() {
            err!("[{num}] ffmpeg failed ({status})");
            report.fail(num, &label, format!("ffmpeg failed ({status})"));
            continue;
        }
        if !freeform.is_empty() {
            if let Err(e) = m4a::write_freeform(&out_path, &freeform) {
                err!("[{num}] warning: {e}");
                attention.push(format!("{e}; ISRC/label/barcode not saved"));
            }
        }
        if !artists.is_empty() {
            if let Err(e) = metadata::write_artists(&out_path, &artists) {
                err!("[{num}] warning: {e}");
                attention.push(format!("{e}; ARTISTS not saved"));
            }
        }
        // ffmpeg writes moov first (+faststart) and the tag writers keep it
        // there; this makes sure.
        if matches!(cli.format, Format::M4a) {
            if let Err(e) = m4a::move_moov_first(&out_path) {
                err!("[{num}] warning: {e}");
                attention.push(e);
            }
        }
        // The recording is checked rather than the finished track: lossy
        // encoders smear a dropout's edges, which makes it harder to find.
        if !cli.no_dropout_check {
            if let Some(d) = silence::decode_range(&cli.ffmpeg, &video, Some((start, duration))) {
                if !d.dropouts.is_empty() {
                    let msg = dropout_message(&d.dropouts);
                    out!("     {msg}");
                    attention.push(msg);
                }
            }
        }
        report.attend(num, &label, attention);
        report.written += 1;
    }

    spotify_notice(cache.as_ref(), &mut report);
    report.print(cli.common.dry_run);
    if report.failed.is_empty() {
        Ok(())
    } else {
        Err(format!("{} track(s) failed", report.failed.len()))
    }
}

/// Set up album lookup: the cache directory and Spotify credentials. None when
/// lookup is turned off or there's no cache directory.
fn make_fetcher(common: &Common, report: &mut Report) -> Option<Fetcher> {
    if common.no_lookup {
        return None;
    }
    let Some(dir) = common.cache_dir.clone().or_else(Cache::default_dir) else {
        report.notice("cannot find your home directory for the cache; album lookup was skipped (pass --cache-dir to enable it)");
        return None;
    };
    let creds = match spotify::load_or_create(&dir) {
        Ok(spotify::Status::Created(p)) => {
            report.notice(format!("created {}: fill in clientId and clientSecret from your Spotify app", p.display()));
            None
        }
        Ok(spotify::Status::Empty(p)) => {
            if common.verbose {
                out!("spotify: no credentials in {}", p.display());
            }
            None
        }
        Ok(spotify::Status::Ready(c)) => Some(c),
        Err(e) => {
            report.notice(e);
            None
        }
    };
    let mut fetcher = Fetcher::with_user_agent(Cache::new(dir), common.verbose, creds, &common.user_agent);
    if let Some(c) = &common.itunes_country {
        fetcher.set_itunes_country(c);
    }
    fetcher.set_spotify_interval(std::time::Duration::from_millis(common.spotify_interval));
    Some(fetcher)
}

fn parse_user_agent(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.is_empty() || s.chars().any(char::is_control) {
        Err("must be non-empty text on one line".into())
    } else {
        Ok(s.to_string())
    }
}

fn parse_country(s: &str) -> Result<String, String> {
    let c = s.trim().to_lowercase();
    if c.len() == 2 && c.chars().all(|ch| ch.is_ascii_lowercase()) {
        Ok(c)
    } else {
        Err("expected a two-letter country code, such as ca or us".into())
    }
}

/// Things to repeat at the end of the run, so they aren't lost in the scroll.
#[derive(Default)]
pub(crate) struct Report {
    written: usize,
    unchanged: usize,
    existing: usize,
    short: usize,
    /// Tracks that failed or need checking: "[num] label", and its problems.
    failed: Vec<(String, Vec<String>)>,
    attention: Vec<(String, Vec<String>)>,
    notices: Vec<String>,
}

impl Report {
    pub(crate) fn notice(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        err!("warning: {msg}");
        self.notices.push(msg);
    }

    pub(crate) fn fail(&mut self, num: usize, label: &str, why: impl std::fmt::Display) {
        err!("[{num}] {label}: {why}");
        self.failed.push((format!("[{num}] {label}"), vec![why.to_string()]));
    }

    pub(crate) fn attend(&mut self, num: usize, label: &str, items: Vec<String>) {
        if !items.is_empty() {
            self.attention.push((format!("[{num}] {label}"), items));
        }
    }

    fn print(&self, dry_run: bool) {
        self.print_as("track(s)", if dry_run { "would be written" } else { "written" }, "");
    }

    /// Print the summary; `noun`/`done` describe the main count, e.g. "file(s)"
    /// "repaired", and `unchanged` the files left as they were.
    pub(crate) fn print_as(&self, noun: &str, done: &str, unchanged: &str) {
        out!();
        out!("Summary");
        out!("-------");
        let mut line = format!("{} {noun} {done}", self.written);
        if self.unchanged > 0 {
            line.push_str(&format!(", {} {unchanged}", self.unchanged));
        }
        if !self.failed.is_empty() {
            line.push_str(&format!(", {} failed", self.failed.len()));
        }
        if self.existing > 0 {
            line.push_str(&format!(", {} skipped because they exist (use -y to overwrite)", self.existing));
        }
        if self.short > 0 {
            line.push_str(&format!(", {} skipped as shorter than --min-duration", self.short));
        }
        out!("{line}");
        for line in summary_lines(&self.failed, &self.attention, &self.notices) {
            out!("{line}");
        }
        if self.failed.is_empty() && self.attention.is_empty() && self.notices.is_empty() {
            out!("Nothing needs attention.");
        }
    }
}

/// The album identified for one entry.
struct Resolved {
    album: Rc<AlbumInfo>,
    matched: Matched,
}

/// How an entry's album was identified.
enum Matched {
    /// By the entry's recorded artwork.
    Artwork,
    /// By Apple's album ID in the file (metadata command).
    AppleId,
    /// By name, to the album of another entry in this recording.
    SameRecording,
    /// By name, to an album in the cache.
    Cache,
    /// By name, searched online for this entry.
    Online,
}

impl Matched {
    /// What the summary should say about the match, if anything.
    fn describe(&self, album: &AlbumInfo) -> Option<String> {
        let how = match self {
            Matched::Artwork | Matched::AppleId if !album.name_only => return None,
            Matched::Artwork => "album matched by artwork".to_string(),
            Matched::AppleId => "album matched by Apple's album ID".to_string(),
            Matched::SameRecording => "album matched by name to another track in this recording".to_string(),
            Matched::Cache => "album matched by name to a cached album".to_string(),
            Matched::Online => format!("album found by name on {}", album.source),
        };
        if album.name_only {
            // Say which album, so it can be checked.
            Some(format!(
                "{how}, by names only with no cover to compare; check it: {} - {} ({})",
                album.artist, album.title, album.source
            ))
        } else {
            Some(how)
        }
    }
}

fn query(entry: &Entry) -> Query<'_> {
    Query {
        artist: &entry.artist,
        album_artist: &entry.album_artist,
        album: &entry.album,
        title: &entry.title,
        duration: entry_times(entry).map(|(s, e)| e - s),
    }
}

/// Identify the album for each entry. Entries with recorded artwork are looked
/// up by it (once per distinct image). Entries without artwork reuse an album
/// identified under the same artist and album name, in this recording or in
/// the cache.
/// Fill in missing ISRCs of each identified album from Deezer (see
/// `Fetcher::complete_isrcs`), once per album.
fn complete_isrcs(albums: &mut [Result<Resolved, String>], fetcher: &mut Fetcher, refresh: bool) {
    let mut done: HashMap<String, Rc<AlbumInfo>> = HashMap::new();
    for r in albums.iter_mut().flatten() {
        let album = done
            .entry(r.album.key.clone())
            .or_insert_with(|| completed_album(fetcher, &r.album, refresh))
            .clone();
        r.album = album;
    }
}

/// `album` with its missing ISRCs filled in from Deezer, if any were found.
pub(crate) fn completed_album(fetcher: &mut Fetcher, album: &Rc<AlbumInfo>, refresh: bool) -> Rc<AlbumInfo> {
    match fetcher.complete_isrcs(album, refresh) {
        Some((updated, added)) => {
            if added > 0 {
                out!("album: {} - {}: {added} ISRC(s) added from Deezer", updated.artist, updated.title);
            }
            Rc::new(updated)
        }
        None => album.clone(),
    }
}

fn resolve_albums(
    cli: &Common,
    entries: &[Entry],
    base: &Path,
    fetcher: &mut Fetcher,
) -> Vec<Result<Resolved, String>> {
    let mut by_art: HashMap<PathBuf, Result<Rc<AlbumInfo>, String>> = HashMap::new();
    let mut by_name: HashMap<String, Rc<AlbumInfo>> = HashMap::new();
    let mut missing = 0;
    out!("album cache: {}", fetcher.cache().dir().display());

    let recorded = |e: &Entry| e.artwork.as_ref().map(|a| base.join(a)).filter(|p| p.is_file());

    for entry in entries {
        let Some(recorded) = recorded(entry) else { continue };
        if let Some(found) = by_art.get(&recorded) {
            if let Ok(a) = found {
                by_name.entry(lookup::alias(&query(entry))).or_insert_with(|| a.clone());
            }
            continue;
        }
        let label = album_label(entry);
        let q = query(entry);

        let outcome = if cli.dry_run {
            match fetcher.cached(&recorded, &q) {
                Some(a) => Outcome::Found { album: Box::new(a), cached: true },
                None => {
                    out!("album: {label}: would search online");
                    by_art.insert(recorded, Err("not in the cache; a real run would search online".into()));
                    continue;
                }
            }
        } else {
            if cli.refresh_lookup || fetcher.cached(&recorded, &q).is_none() {
                out!("album: {label}: searching...");
            }
            fetcher.lookup(&recorded, &q, cli.refresh_lookup)
        };

        match outcome {
            Outcome::Found { album, cached } => {
                out!(
                    "album: {label}: {} ({}, {})",
                    if cached { "cached" } else { "found" },
                    album.source,
                    album_summary(&album)
                );
                let album = Rc::new(*album);
                by_name.entry(lookup::alias(&q)).or_insert_with(|| album.clone());
                by_art.insert(recorded, Ok(album));
            }
            Outcome::NotFound { reason } => {
                out!("album: {label}: {reason}");
                by_art.insert(recorded, Err(reason));
                missing += 1;
            }
        }
    }

    // Entries recorded without artwork: match by name, in this recording
    // first, then the cache, then online (Spotify, then iTunes and Deezer).
    let mut from_cache: HashMap<String, Option<Rc<AlbumInfo>>> = HashMap::new();
    let mut online: HashMap<String, Result<Rc<AlbumInfo>, String>> = HashMap::new();
    let mut result = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(p) = recorded(entry) {
            let r = by_art.get(&p).cloned().unwrap_or_else(|| Err("not looked up".into()));
            result.push(r.map(|album| Resolved { album, matched: Matched::Artwork }));
            continue;
        }
        let q = query(entry);
        if q.album.trim().is_empty() {
            // A name match on the track title alone is too weak.
            result.push(Err("no artwork and no album name to match".into()));
            continue;
        }
        let alias = lookup::alias(&q);
        if let Some(album) = by_name.get(&alias) {
            result.push(Ok(Resolved { album: album.clone(), matched: Matched::SameRecording }));
            continue;
        }
        if let Some(Ok(album)) = online.get(&alias) {
            result.push(Ok(Resolved { album: album.clone(), matched: Matched::Online }));
            continue;
        }
        if !cli.refresh_lookup {
            let cached = from_cache
                .entry(alias.clone())
                .or_insert_with(|| {
                    let a = fetcher.cached_by_name(&q).map(Rc::new);
                    if let Some(a) = &a {
                        out!(
                            "album: {}: cached ({}, {}), matched by name",
                            album_label(entry),
                            a.source,
                            album_summary(a)
                        );
                    }
                    a
                })
                .clone();
            if let Some(album) = cached {
                result.push(Ok(Resolved { album, matched: Matched::Cache }));
                continue;
            }
        }

        let label = format!("{} - {}", album_label(entry), entry.title.trim());
        if cli.dry_run {
            out!("album: {label}: no artwork recorded; would search by name online");
            result.push(Err("not in the cache; a real run would search by name online".into()));
            continue;
        }
        out!("album: {label}: no artwork recorded; searching by name...");
        match fetcher.lookup_by_name(&q, cli.refresh_lookup) {
            Outcome::Found { album, cached } => {
                out!(
                    "album: {label}: {} ({}, {}){}",
                    if cached { "cached" } else { "found" },
                    album.source,
                    album_summary(&album),
                    if album.name_only { ", by names only" } else { "" }
                );
                let album = Rc::new(*album);
                online.insert(alias, Ok(album.clone()));
                result.push(Ok(Resolved { album, matched: Matched::Online }));
            }
            Outcome::NotFound { reason } => {
                out!("album: {label}: {reason}");
                missing += 1;
                // Other tracks of the same album may still match by their own title.
                result.push(Err(reason));
            }
        }
    }

    if missing > 0 {
        out!("album: {missing} album(s) not identified; their tracks keep the recorded tags and artwork");
    }
    result
}

fn album_label(entry: &Entry) -> String {
    match (entry.album_artist.trim(), entry.artist.trim(), entry.album.trim()) {
        (_, _, "") => display_name(entry, 0),
        ("", a, al) | (a, _, al) => format!("{a} - {al}"),
    }
}

fn album_summary(album: &AlbumInfo) -> String {
    let mut info = format!("{} tracks", album.tracks.len());
    if album.disc_count() > 1 {
        info.push_str(&format!(" on {} discs", album.disc_count()));
    }
    match &album.artwork {
        Some(a) => info.push_str(&format!(", cover {}x{}", a.width, a.height)),
        None => info.push_str(", no larger cover"),
    }
    info
}

/// Tags for one output file. Only values that are known and meaningful are
/// included: no track number unless the track was found on its album, and no
/// disc number for single-disc albums.
fn build_tags(entry: &Entry, album: Option<&AlbumInfo>, track: Option<&TrackInfo>) -> Vec<(&'static str, String)> {
    let mut tags = Vec::new();
    let mut add = |k: &'static str, v: Option<&str>| {
        if let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) {
            tags.push((k, v.to_string()));
        }
    };
    add("title", Some(&entry.title));
    add("artist", Some(&cache::space_commas(&entry.artist)));
    add("album", Some(&entry.album));
    let album_artist = Some(entry.album_artist.as_str())
        .filter(|s| !s.trim().is_empty())
        .or(album.map(|a| a.artist.as_str()))
        .map(cache::space_commas);
    add("album_artist", album_artist.as_deref());

    let Some(a) = album else { return tags };
    if let Some(t) = track {
        let n = match a.track_count(t.disc) {
            Some(total) => format!("{}/{total}", t.number),
            None => t.number.to_string(),
        };
        add("track", Some(&n));
        if a.disc_count() > 1 {
            add("disc", Some(&format!("{}/{}", t.disc, a.disc_count())));
        }
        add("isrc", t.isrc.as_deref());
    }
    add("date", a.release_date.as_deref());
    add("genre", a.genre.as_deref());
    add("copyright", a.copyright.as_deref());
    add("publisher", a.label.as_deref());
    add("barcode", a.barcode.as_deref());
    tags
}

#[allow(clippy::too_many_arguments)]
fn ffmpeg_args(
    cli: &SplitArgs,
    video: &Path,
    start: f64,
    duration: f64,
    tags: &[(&str, String)],
    artwork: Option<&Path>,
    out: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    a.push(if cli.common.overwrite { "-y" } else { "-n" }.into());
    // Input seeking is frame-accurate when transcoding audio.
    a.extend(["-ss".into(), format!("{start:.3}"), "-t".into(), format!("{duration:.3}")]);
    a.extend(["-i".into(), video.to_string_lossy().into_owned()]);
    if let Some(art) = artwork {
        a.extend(["-i".into(), art.to_string_lossy().into_owned()]);
    }
    a.extend(["-map".into(), "0:a:0".into()]);
    if artwork.is_some() {
        a.extend([
            "-map".into(), "1:v:0".into(),
            "-c:v".into(), "copy".into(),
            "-disposition:v:0".into(), "attached_pic".into(),
            "-metadata:s:v".into(), "title=Album cover".into(),
            "-metadata:s:v".into(), "comment=Cover (front)".into(),
        ]);
    }
    match cli.format {
        Format::M4a => a.extend(["-c:a".into(), "aac".into(), "-b:a".into(), cli.bitrate.clone()]),
        Format::Mp3 => a.extend([
            "-c:a".into(), "libmp3lame".into(), "-b:a".into(), cli.bitrate.clone(),
            "-id3v2_version".into(), "3".into(),
        ]),
        Format::Flac => a.extend(["-c:a".into(), "flac".into()]),
        Format::Wav => a.extend(["-c:a".into(), "pcm_s16le".into()]),
    }
    // Drop metadata/chapters inherited from the recording, then set our own.
    a.extend(["-map_metadata".into(), "-1".into(), "-map_chapters".into(), "-1".into()]);
    for (k, v) in tags {
        a.extend(["-metadata".into(), format!("{k}={v}")]);
    }
    if matches!(cli.format, Format::M4a) {
        a.extend(["-movflags".into(), "+faststart".into()]);
    }
    a.push(out.to_string_lossy().into_owned());
    a
}

fn entry_times(e: &Entry) -> Option<(f64, f64)> {
    let start = e.start_seconds.or_else(|| e.start.as_deref().and_then(parse_ts))?;
    let end = e.end_seconds.or_else(|| e.end.as_deref().and_then(parse_ts))?;
    (start.is_finite() && end.is_finite() && start >= 0.0).then_some((start, end))
}

/// Parse "HH:MM:SS.mmm", "MM:SS.mmm" or plain seconds.
fn parse_ts(s: &str) -> Option<f64> {
    s.trim()
        .split(':')
        .try_fold(0.0, |acc, part| part.parse::<f64>().ok().map(|v| acc * 60.0 + v))
}

fn fmt_time(secs: f64) -> String {
    let ms = (secs * 1000.0).round() as u64;
    format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

fn display_name(e: &Entry, num: usize) -> String {
    let artist = cache::space_commas(&e.artist);
    match (artist.trim(), e.title.trim()) {
        ("", "") => format!("Track {num}"),
        ("", t) => t.to_string(),
        (a, "") => a.to_string(),
        (a, t) => format!("{a} - {t}"),
    }
}

/// Make a string safe to use as a file name on Windows, macOS and Linux.
fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows dislikes trailing dots/spaces; leading dots make hidden files on Unix.
    out = out.trim_end_matches(['.', ' ']).trim_start_matches(['.', ' ']).to_string();
    if out.chars().count() > 150 {
        out = out.chars().take(150).collect::<String>().trim_end_matches(['.', ' ']).to_string();
    }
    if out.is_empty() {
        out.push_str("track");
    }
    out
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            if a.is_empty() || a.chars().any(|c| c.is_whitespace() || "\"'$`\\&;|<>()*?!#".contains(c)) {
                format!("'{}'", a.replace('\'', r"'\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timestamps() {
        assert_eq!(parse_ts("00:02:12.718"), Some(132.718));
        assert_eq!(parse_ts("1:05"), Some(65.0));
        assert_eq!(parse_ts("bogus"), None);
    }

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize("re:treat / a?b"), "re_treat _ a_b");
        assert_eq!(sanitize(".anxious. - x."), "anxious. - x");
        assert_eq!(sanitize("..."), "track");
    }
}

#[cfg(test)]
mod tag_tests {
    use super::*;

    #[test]
    fn formats_utc_times() {
        assert_eq!(utc_time(0), "1970-01-01 00:00");
        assert_eq!(utc_time(1_795_392_900), "2026-11-23 00:15");
        assert_eq!(utc_time(951_782_400), "2000-02-29 00:00");
        assert_eq!(utc_timestamp(1_795_392_903_045), "2026-11-23 00:15:03.045");
        assert_eq!(spotify::wait_text(44_000), "12 h 13 min");
        assert_eq!(spotify::wait_text(90), "2 min");
    }

    #[test]
    fn summary_lists_problems_below_each_track() {
        let failed = vec![("[2] A - B".to_string(), vec!["ffmpeg failed".to_string()])];
        let attention = vec![(
            "[5] C - D".to_string(),
            vec!["no artwork recorded".to_string(), "the audio drops out at 1:33.22 (68 ms)".to_string()],
        )];
        let notices = vec!["Spotify isn't set up".to_string()];
        assert_eq!(
            summary_lines(&failed, &attention, &notices).join("\n"),
            "\nFailed (1):\n  [2] A - B\n    ffmpeg failed\n\
             \nCheck these tracks (1):\n  [5] C - D\n    no artwork recorded\n    the audio drops out at 1:33.22 (68 ms)\n\
             \nNotices (1):\n  Spotify isn't set up"
        );
    }
    use cache::DiscInfo;

    fn entry() -> Entry {
        serde_json::from_str(r#"{"title":"T","artist":"A","album":"Al","startSeconds":0,"endSeconds":1}"#).unwrap()
    }

    fn album(discs: &[u32]) -> AlbumInfo {
        let mut a: AlbumInfo = serde_json::from_str(
            r#"{"key":"k","source":"s","id":"1","title":"Al","artist":"AA","release_date":"2020-01-02",
                "discs":[],"tracks":[{"disc":2,"number":3,"title":"T","isrc":"X1"}],"fingerprint":"","fetched_at":0}"#,
        )
        .unwrap();
        a.discs = discs.iter().enumerate().map(|(i, &n)| DiscInfo { number: i as u32 + 1, track_count: n }).collect();
        a
    }

    fn get<'a>(tags: &'a [(&str, String)], k: &str) -> Option<&'a str> {
        tags.iter().find(|(key, _)| *key == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn describes_how_albums_were_matched() {
        let mut a = album(&[12]);
        assert_eq!(Matched::Artwork.describe(&a), None, "artwork matches need no attention");
        assert_eq!(Matched::Online.describe(&a).unwrap(), "album found by name on s");
        a.name_only = true;
        let d = Matched::Cache.describe(&a).unwrap();
        assert!(d.contains("by names only") && d.contains("AA - Al (s)"), "{d}");
        assert!(Matched::Artwork.describe(&a).is_some());
    }

    #[test]
    fn tags_without_album_have_no_numbers() {
        let tags = build_tags(&entry(), None, None);
        assert_eq!(get(&tags, "title"), Some("T"));
        assert_eq!(get(&tags, "track"), None);
        assert_eq!(get(&tags, "album_artist"), None);
    }

    #[test]
    fn disc_tag_only_for_multi_disc_albums() {
        let e = entry();
        let multi = album(&[10, 12]);
        let tags = build_tags(&e, Some(&multi), multi.find_track("T", None));
        assert_eq!(get(&tags, "track"), Some("3/12"));
        assert_eq!(get(&tags, "disc"), Some("2/2"));
        assert_eq!(get(&tags, "isrc"), Some("X1"));
        assert_eq!(get(&tags, "album_artist"), Some("AA"));
        assert_eq!(get(&tags, "date"), Some("2020-01-02"));

        let single = album(&[12]);
        let tags = build_tags(&e, Some(&single), single.find_track("T", None));
        assert_eq!(get(&tags, "disc"), None);
    }

    #[test]
    fn track_not_on_album_gets_album_tags_only() {
        let a = album(&[12]);
        let mut e = entry();
        e.title = "Other".into();
        let tags = build_tags(&e, Some(&a), a.find_track(&e.title, None));
        assert_eq!(get(&tags, "track"), None);
        assert_eq!(get(&tags, "date"), Some("2020-01-02"));
    }
}
