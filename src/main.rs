//! TrackSplitter: split an OBS recording into per-track audio files using the
//! accompanying `*.media.json` description. Requires `ffmpeg` on the PATH (or
//! passed via `--ffmpeg`).

use clap::{Parser, ValueEnum};
use serde::Deserialize;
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
}

#[derive(Parser, Debug)]
#[command(version, about = "Split an OBS recording into audio tracks using its media JSON file")]
struct Cli {
    /// Path to the recording's .media.json file
    json: PathBuf,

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

    /// Don't embed artwork
    #[arg(long)]
    no_artwork: bool,

    /// Overwrite existing output files
    #[arg(short = 'y', long)]
    overwrite: bool,

    /// Print what would be done without running ffmpeg
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// ffmpeg executable to use
    #[arg(long, default_value = "ffmpeg")]
    ffmpeg: PathBuf,
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let text = std::fs::read_to_string(&cli.json)
        .map_err(|e| format!("cannot read {}: {e}", cli.json.display()))?;
    let rec: Recording = serde_json::from_str(&text)
        .map_err(|e| format!("cannot parse {}: {e}", cli.json.display()))?;

    // Paths inside the JSON are relative to the JSON file's directory.
    let base = cli
        .json
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let video = base.join(&rec.video);
    if !video.is_file() {
        return Err(format!("recording not found: {}", video.display()));
    }

    let out_dir = cli.output.clone().unwrap_or_else(|| {
        let name = cli.json.file_name().unwrap_or_default().to_string_lossy();
        let stem = name
            .strip_suffix(".media.json")
            .or_else(|| name.strip_suffix(".json"))
            .unwrap_or(&name);
        base.join(format!("{stem}.tracks"))
    });

    if rec.entries.is_empty() {
        println!("No entries in {}", cli.json.display());
        return Ok(());
    }
    if !cli.dry_run {
        std::fs::create_dir_all(&out_dir)
            .map_err(|e| format!("cannot create {}: {e}", out_dir.display()))?;
    }

    let width = rec.entries.len().to_string().len().max(2);
    let mut failures = 0;
    for (i, entry) in rec.entries.iter().enumerate() {
        let num = i + 1;
        let (start, end) = match entry_times(entry) {
            Some(t) => t,
            None => {
                eprintln!("[{num}] skipped: missing or invalid start/end time");
                failures += 1;
                continue;
            }
        };
        let duration = end - start;
        let label = display_name(entry, num);
        if duration <= 0.0 {
            eprintln!("[{num}] skipped \"{label}\": end is not after start");
            failures += 1;
            continue;
        }
        if duration < cli.min_duration {
            println!("[{num}] skipped \"{label}\": {duration:.1}s is shorter than --min-duration");
            continue;
        }

        let file_name = format!(
            "{:0width$} - {}.{}",
            num,
            sanitize(&label),
            cli.format.ext()
        );
        let out_path = out_dir.join(file_name);
        if out_path.exists() && !cli.overwrite && !cli.dry_run {
            println!("[{num}] exists, skipping (use -y to overwrite): {}", out_path.display());
            continue;
        }

        let artwork = if cli.no_artwork || !cli.format.supports_artwork() {
            None
        } else {
            entry.artwork.as_ref().map(|a| base.join(a)).filter(|p| {
                let ok = p.is_file();
                if !ok {
                    eprintln!("[{num}] warning: artwork not found: {}", p.display());
                }
                ok
            })
        };

        let args = ffmpeg_args(&cli, &video, start, duration, entry, num, rec.entries.len(), artwork.as_deref(), &out_path);
        println!(
            "[{num}] {} -> {} ({})",
            fmt_time(start),
            fmt_time(end),
            out_path.display()
        );
        if cli.dry_run {
            println!("     {} {}", cli.ffmpeg.display(), shell_join(&args));
            continue;
        }

        let status = Command::new(&cli.ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("failed to run {}: {e} (is ffmpeg installed?)", cli.ffmpeg.display()))?;
        if !status.success() {
            eprintln!("[{num}] ffmpeg failed ({status})");
            failures += 1;
        }
    }

    if failures > 0 {
        Err(format!("{failures} track(s) failed"))
    } else {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn ffmpeg_args(
    cli: &Cli,
    video: &Path,
    start: f64,
    duration: f64,
    entry: &Entry,
    num: usize,
    total: usize,
    artwork: Option<&Path>,
    out: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    a.push(if cli.overwrite { "-y" } else { "-n" }.into());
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
    if !matches!(cli.format, Format::Wav) {
        let tags = [
            ("title", &entry.title),
            ("artist", &entry.artist),
            ("album", &entry.album),
            ("album_artist", &entry.album_artist),
        ];
        for (k, v) in tags {
            if !v.trim().is_empty() {
                a.extend(["-metadata".into(), format!("{k}={v}")]);
            }
        }
        a.extend(["-metadata".into(), format!("track={num}/{total}")]);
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
    match (e.artist.trim(), e.title.trim()) {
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
