# TrackSplitter

Splits an OBS recording into per-track audio files using its `*.media.json` file.
Each entry becomes one file, tagged with title, artist, album, album artist and
track number, with its artwork embedded.

Requires `ffmpeg` on the `PATH`, or pass its location with `--ffmpeg`.

## Build

Install Rust (https://rustup.rs), then:

```
cargo build --release
```

The binary is `target/release/tracksplitter` (`tracksplitter.exe` on Windows).
The same source builds on macOS, Windows and Linux.

## Usage

```
tracksplitter "2026-11-15 21-39-57.media.json"
```

Output goes to `<name>.tracks/` next to the JSON file. The `video` and `artwork`
paths in the JSON are read relative to the JSON file.

| Option | Description |
|---|---|
| `-o, --output <DIR>` | Output directory |
| `-f, --format <m4a\|mp3\|flac\|wav>` | Output format (default `m4a`) |
| `-b, --bitrate <RATE>` | Bitrate for m4a/mp3 (default `256k`) |
| `--min-duration <SECS>` | Skip entries shorter than this (for example, partial tracks) |
| `--no-artwork` | Don't embed artwork |
| `-y, --overwrite` | Overwrite existing files (by default they are skipped) |
| `-n, --dry-run` | Print the ffmpeg commands without running them |
| `--ffmpeg <PATH>` | ffmpeg executable to use |
