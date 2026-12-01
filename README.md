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

Everything printed, the summary, warnings and ffmpeg's errors included, is
also written to `_log.txt` in the output directory. Each run is added to the
end under a line with its time (UTC) and command line, so a later run that
skips existing tracks keeps what an earlier one found. `-n` writes no log.

| Option | Description |
|---|---|
| `-o, --output <DIR>` | Output directory |
| `-f, --format <m4a\|mp3\|flac\|wav>` | Output format (default `m4a`) |
| `-b, --bitrate <RATE>` | Bitrate for m4a/mp3 (default `256k`) |
| `--min-duration <SECS>` | Skip entries shorter than this (for example, partial tracks) |
| `--no-artwork` | Don't embed artwork |
| `--artwork-max-size <PX>` | Scale embedded artwork so its longest side is at most this (default `1400`, `0` = no limit) |
| `--no-lookup` | Don't look up album metadata and full-size artwork online (see below). `metadata` doesn't look up online unless given `--lookup` |
| `--refresh-lookup` | Ignore cached lookup results and search online again |
| `--spotify-interval <MS>` | Least time between Spotify requests (default `1000`) |
| `--user-agent <TEXT>` | User-Agent sent to the lookup services; MusicBrainz asks for a contact, as in `MyTool/1.0 ( contact-url-or-email )` (default from `$TRACKSPLITTER_USER_AGENT`, else `TrackSplitter/<version> (album lookup)`) |
| `--cache-dir <DIR>` | Use a different cache directory (see [Cache](#cache)) |
| `-v, --verbose` | Show each album candidate that was checked |
| `-y, --overwrite` | Overwrite existing files (by default they are skipped) |
| `-n, --dry-run` | Print the ffmpeg commands without running them |
| `--no-dropout-check` | Don't check the recording for dropouts (see [Dropouts](#dropouts)) |
| `--ffmpeg <PATH>` | ffmpeg executable to use |

## Metadata of existing files

`tracksplitter metadata` fills in missing metadata of existing .m4a, .mp3 and
.flac files, whether or not TrackSplitter made them. Use it after a round
trip through iTunes Match drops tags, or to complete a library before moving
it to another music player. It can also just look a track up, without any
files. (`tracksplitter repair`, its old name, still works.)

```
tracksplitter metadata <files or folders...> -o <output folder>
tracksplitter metadata <files or folders...> --in-place
tracksplitter metadata <files or folders...> --json
tracksplitter metadata --lookup --artist <artist> --album <album> --title <title> [--artwork <image>]
tracksplitter metadata --lookup --artist <artist> --title <title> [--limit <n>]
tracksplitter metadata <files...> --in-place --genre Pop --track-total "" --artwork cover.jpg
```

`metadata` identifies albums from what's already in the cache, without going
online, unless told otherwise:

- `--lookup` also looks albums up online.
- `--no-lookup` doesn't identify albums at all, not even from the cache: only
  the files' own tags and the tags given on the command line are used.

Splitting is the other way round: it looks up online unless given
`--no-lookup`.

- `-o <folder>` writes updated copies, keeping the folder structure.
  `--in-place` edits the files themselves. With files, one of the two is
  required unless `--json` is given; `--json` alone changes no files.
- Only missing values are added. `--overwrite-tags` also replaces values the
  files already have (except album artist), and replaces the cover if the new
  one is larger. Title, artist and album are never changed, except for the
  artist spacing described under [Tags](#tags), or when given on the
  command line.
- Any tag can be given on the command line, as in the [JSON](#json-output)
  `tags`: `--title`, `--artist`, `--album`, `--album-artist`, `--track`,
  `--track-total`, `--disc`, `--disc-total`, `--isrc`, `--date`, `--genre`,
  `--copyright`, `--label` and `--barcode`. With files, they replace each
  file's own: the names also for identifying the album, and every tag in what
  is written. Without files, the track is looked up and its metadata printed
  as JSON, with the given tags in place of what was found.
- For a track with several artists, give `--artist` once per artist:
  `--artist "Neko Hacker" --artist Rika` writes `Neko Hacker, Rika` as the
  artist and each name in the ARTISTS tag.
- An empty value removes the tag, as in `--genre ""`; `--artwork ""` removes
  the cover.
- With `--lookup`, only `--title`, `--artist`, `--album`, `--album-artist`
  and, without files, `--artwork` can be given, and not empty: they're what
  the album is found by.
- Without `--album`, the albums with the track are listed instead, to pick
  one from: give `--title` and `--artist` (or `--album-artist`), then look
  the track up again with the chosen album. See
  [Tracks without an album](#tracks-without-an-album).
- `--artwork <image>` gives the album's cover. It identifies the album the
  same way a file's embedded cover does. Without files, the JSON gives it as
  the track's artwork when the album's cover isn't in the cache. With files, it replaces each file's cover (not with
  `--lookup`). It's embedded exactly as given, without scaling
  (`--artwork-max-size` doesn't apply), so give it at the size you want. The
  image is never copied into the cache.
- `--json` prints each file's metadata as JSON (see [JSON output](#json-output)).
- `-n` shows what would change without writing anything.
- `--lookup` also looks albums up online; `--refresh-lookup` (which needs
  `--lookup`) ignores what's cached.
- In .m4a files, the `moov` box (the index of the audio, and the tags) is
  moved in front of the audio if it comes after it, as ffmpeg's
  `-movflags +faststart` does, so players can start without reading the
  whole file. Tracks made by splitting already have it in front. If the
  move would push audio past 4 GB, the 32-bit chunk offset tables (`stco`)
  are widened to 64-bit (`co64`).
- Each file's audio is decoded with ffmpeg to check it isn't damaged or
  copy-protected, and has no [dropouts](#dropouts). Files that fail are
  flagged in the summary with ffmpeg's error. `--no-decode-check` skips this,
  which is faster for large folders.

Each file's album is identified from, in order: the cache (by embedded
cover, then by name), Apple's album or track ID (stored in files from the
iTunes Store and iTunes Match), the embedded cover online, or the names,
using the same rules as for recordings. The cache comes first because it
holds what TrackSplitter originally found, including ISRC and barcode, which
Apple doesn't provide. Tags are edited without re-encoding the audio, and tags
TrackSplitter doesn't know about, such as Apple's IDs, are kept.

### Purchase info

Files bought from the iTunes Store can identify the buyer. `metadata` removes
this from .m4a files by default (`--keep-purchase-info` keeps it):

- the `apID` (Apple ID email), `ownr` (account name), `purd` (purchase date),
  `sfID` (store country) and `akID` (account type) tags
- the purchase-info box in the audio track (`pinf`, or `sinf` in older iTunes
  Plus purchases), which holds the buyer's name and an account ID. It's
  removed and the file is rewritten with the audio's offsets fixed, as when
  `moov` is moved to the front, so nothing shows a box was there.
  Copy-protected files need this box to play and are left alone: the box is
  only removed after ffmpeg has decoded the audio without errors, even with
  `--no-decode-check`. Files that fail that check are flagged in the
  summary.

Apple's catalog IDs (`cnID`, `plID`, `atID`) are kept.

### Tracks without an album

Without `--album` (and without files), TrackSplitter lists the albums with a
track of that title by that artist, as [JSON](#json-output):

- iTunes and Deezer are searched for the track, one request each. Spotify is
  only asked when neither finds anything, and then only searched once: its
  results already name the album, so nothing else counts against its daily
  quota.
- The list comes from the search results alone. No album details are
  fetched, so tags such as copyright, label and barcode are missing, and
  Deezer's results have no track numbers or dates. `artwork` is the cover's
  address on the service; nothing is downloaded.
- A track is listed when its title matches, ignoring a bracketed suffix
  (versions such as `(Live)` are listed after the exact title), and one of
  its artists matches. Each album is listed once, iTunes first, up to
  `--limit` albums (10 by default).
- The search is cached for 30 days, so asking again costs nothing.
  Without `--lookup`, only what's cached from an earlier search is listed;
  `--no-lookup` can't be used, since there would be nothing to list.
- Other tags given (such as `--genre`) replace each listed album's, as for a
  track looked up with `--album`; the title and artists stay as each album
  has them, to tell them apart. `--artwork` replaces each album's cover
  address with the given image's path (`--artwork ""` leaves it out). Covers
  aren't compared, so the image doesn't narrow the list.

With `--lookup`, exit code 1 when no album has the track.

### JSON output

With `--json`, or when looking up a track given on the command line, stdout
holds a single JSON document; progress and the summary go to stderr instead.

```json
{
  "tracks": [
    {
      "path": "Music/K'naan/Troubadour/07 Wavin' Flag.m4a",
      "tags": {
        "title": "Wavin' Flag",
        "artist": "K'naan",
        "album": "Troubadour",
        "albumArtist": "K'naan",
        "track": 7,
        "trackTotal": 17,
        "date": "2010-01-01",
        "genre": "Hip-Hop/Rap",
        "copyright": "℗ 2010 Interscope Records"
      },
      "artwork": "/Users/me/.cache/tracksplitter/artwork/itunes-1443296809.jpg",
      "album": {
        "source": "iTunes",
        "id": "1443296809",
        "url": "https://music.apple.com/us/album/troubadour/1443296809",
        "artist": "K'naan",
        "title": "Troubadour",
        "matchedBy": "name",
        "namesOnly": false
      },
      "changes": ["album artist", "track 7/17", "date", "genre", "copyright"],
      "written": true
    }
  ],
  "notices": []
}
```

- `tracks` has one entry per file, in order, a single entry for a track
  given on the command line, or one per album without `--album`.
- `path` is the file read, and `output` where its copy went with `-o`. Both
  are left out for a track given on the command line.
- `tags` holds every tag the file has once updated (or would have, without
  `-o` or `--in-place`). Tags with no value are left out. The other keys are
  `artists` (a list, the `ARTISTS` tag), `disc`, `discTotal`, `isrc`,
  `label` and `barcode`.
- `artwork` is the album's cover in the cache, or else the image given with
  `--artwork`. Without `--album`, it's the cover's address on the service. For files, it's the given image whenever there is one. It's left out when there's neither, or with `--no-artwork`.
  Read or copy it, but don't move or change it.
- `album` is the album the track was identified as, left out when it wasn't.
  `matchedBy` is `artwork`, `appleId` or `name`. `namesOnly` means it was
  matched by name with no cover to compare, so it's worth checking.
- `changes` lists what was (or would be) changed, and `written` says whether
  the file was written. `warnings` lists anything worth checking, such as an
  album that wasn't identified, and `error` why a file failed.
- `notices` holds messages about the whole run, such as Spotify rate limiting.

## Exit codes

TrackSplitter never asks for input, so it can run unattended. Progress and
the summary go to stdout (stderr with [JSON output](#json-output)); warnings
and errors go to stderr.

| Code | Meaning |
|---|---|
| 0 | Success. Includes dry runs, files skipped because they already exist, albums that couldn't be identified (except for a track given on the command line), and anything else listed under "Check these tracks" or "Notices" in the summary. `--help` and `--version` also exit with 0. |
| 1 | Something failed. The other tracks or files are still processed, and the summary lists what failed. |
| 2 | Invalid command line: an unknown option, a bad value, or a missing argument. Nothing is processed. |

Exit code 1 when splitting:

- the JSON file can't be read or parsed, or the recording it names is missing
- the output folder can't be created
- ffmpeg can't be started
- ffmpeg fails for a track, or a track has missing or invalid start/end times

Exit code 1 with `metadata`:

- a path doesn't exist, or a file given directly isn't .m4a, .mp3 or .flac
- no audio files are found
- a file's tags can't be read or written, or a copy can't be made
- neither files nor tags are given, files are given without `-o`,
  `--in-place` or `--json`, a tag's value is invalid (such as `--track x`), or
  tags other than the names are given with `--lookup`
- with `--lookup`, a track given on the command line isn't identified, or
  without `--album` no album has it (the JSON is still printed)

If the process is stopped from outside, the usual codes apply, for example
130 after Ctrl-C.

## Tags

Every file gets title, artist, album and album artist from the JSON file.
Artist lists written without a space after the comma, such as
`Neko Hacker,Rika` from Sidify Music Converter, get the space added:
`Neko Hacker, Rika`. Commas between digits, as in `10,000 Maniacs`, are left
alone.

Tracks with more than one artist also get an `ARTISTS` tag with each name as a
separate value, the convention MusicBrainz Picard uses and players such as
foobar2000, MusicBee, Navidrome, Jellyfin, Kodi and Plexamp read (Apple Music
ignores it). It's stored as `----:com.apple.iTunes:ARTISTS` in .m4a,
`TXXX:ARTISTS` in .mp3 and repeated `ARTISTS` fields in .flac. The names come
from Spotify or MusicBrainz when the album was found there, otherwise from
the file's own artist list:

- A comma without a space always separates names (Sidify's
  `Earth, Wind & Fire,Someone` is two artists).
- A list joined with ", " is ambiguous, since names like `Earth, Wind & Fire`
  contain ", " too. The names are checked on MusicBrainz (by name or alias),
  longest first: `Earth, Wind & Fire, Neko Hacker` is tried whole, then
  `Earth, Wind & Fire` (an artist), then `Neko Hacker`. A name MusicBrainz
  doesn't have is checked on Spotify, if it's set up. A piece only counts
  when there's an artist with exactly that name, and the list is only split
  when every piece is confirmed. Each name's result is cached, along with
  every artist a search returns. A miss is checked again after 30 days, or
  on Spotify once Spotify is available.

`metadata` adds the tag to files without one; `--overwrite-tags` replaces it.

TrackSplitter also identifies each album online and adds what it finds:

- track number and the number of tracks on the disc (`22/62`)
- disc number and disc count, only when the album has more than one disc
- release date, genre, copyright, label, barcode and ISRC, when the source has
  them. In .m4a files, ISRC, label and barcode are stored as
  `----:com.apple.iTunes:ISRC`, `LABEL` and `BARCODE`, the convention used by
  iTunes, MusicBrainz Picard, foobar2000 and Mp3tag. See [ISRCs](#isrcs).
- album artist, if the player didn't supply one
- the full-size cover in place of the recorded artwork

A value is only written when it's known. With `--no-lookup`, or when an album
can't be identified, tracks get no track number at all rather than a guessed
one. WAV files get no tags.

## Summary

Every run ends with a summary that repeats anything worth checking, so it
isn't lost in the scroll: tracks that failed, tracks recorded without artwork,
albums matched by name, albums that weren't identified, tracks not found on
their album's track list, dropouts, and other warnings.

## Dropouts

A recording can lose bits of audio, for example when the player or OBS skips
a buffer. When splitting, each track's part of the recording is decoded and
checked for these (the recording rather than the finished track, since
encoding the track blurs a dropout's edges); `metadata` checks each file. Every
dropout is listed with its position in the track:

```
the audio drops out at 1:33.22 (68 ms); the recording may have lost audio there
```

A dropout is a sudden cut from loud audio to digital silence, and an equally
sudden return. Lossy formats such as AAC blur the edges, leaving up to about
40 ms of fading sound after the cut and faint "pre-echo" before the return.
So a dropout is at least 15 ms of near-silence (below -54 dBFS) holding at
least 1 ms of exact silence, with the audio falling (and rising again) by
about 10 dB or more within a millisecond, no more than 50 ms from it. In AAC,
dropouts of about 60 ms or longer are found reliably, and most of 45 ms;
shorter ones can be blurred away entirely. Silence in music almost always
fades out first or still carries a little noise, so it isn't reported, and
neither is silence in the first or last second of a track. Hard stops in electronic music can still look
like dropouts, so listen to check. Dropouts are in the recording itself, so
splitting again won't fix them.

## How albums are identified

The artwork captured with a recording comes from the system's media player API
and is often small (for example 300×300). TrackSplitter searches iTunes, then
Deezer, then MusicBrainz / Cover Art Archive, and accepts an album only if its
cover looks the same as the recorded artwork. A different edition or an
unrelated album with the same name is rejected. When several editions share a
cover, it prefers one whose track list includes the track.

Players don't always report artwork. A track recorded without artwork is
matched by name instead, in this order:

1. the album identified for another track with the same artist and album name
   in the same recording
2. an album in the cache found under the same artist and album name
3. iTunes, then Deezer: the album name and artist must match exactly, the
   track must be on the album, and the recording can't be more than 10 seconds
   longer than the track. With no cover to compare, these albums are marked
   "by names only" and flagged every time they're used.
4. Spotify, if set up (see below): title, an artist and album name must match
   exactly. Spotify comes last because of its small daily quota, and an album
   it has nothing for isn't searched again for the album's other tracks.

"Exactly" ignores case and punctuation. Track titles also treat "Pt." and
"Part" as the same word, and a track is found in an album's track list even
when one side adds a bracketed or " - " suffix such as "(Remastered)".

### Spotify

With Spotify app credentials (see [Cache](#cache)), Spotify is searched too:

- for a track with artwork that iTunes, Deezer and MusicBrainz couldn't
  identify, for example because the player reported translated names. The
  album is accepted only if its cover matches the recorded artwork.
- for a track recorded without artwork that iTunes and Deezer can't match by
  name either. The title, an artist and the album name must all match
  exactly.

Spotify returns names in the requested language ("Sharou" in English,
"しゃろう" in Japanese), and players report names in the language of their
interface. TrackSplitter compares names in your system language, then English,
then Spotify's default.

Spotify covers are at most 640×640, so a larger matching cover is looked for on
iTunes (by name) and Deezer (by ISRC). Spotify doesn't provide genres or
labels to apps like this one, and gives an ISRC only for the matched track.

Spotify limits apps in its free development mode in two ways: a short-term
rate limit, and a daily quota shared by all of a developer's apps. In
practice the quota is the one that matters. It's undocumented, but came to
roughly 740 requests in 24 hours, counted from the first request of the
window. TrackSplitter waits at least 1 second between Spotify requests
(`--spotify-interval <MS>` changes this) and honours short waits Spotify asks
for. The time of the last request is kept in the cache, so the spacing also
holds across runs, and between TrackSplitter processes running at the same
time with the same cache: they take turns.

To make the quota last, Spotify is asked last, artist names are checked on
MusicBrainz first, and an album Spotify has nothing for isn't searched again
for its other tracks. A whole library can still take several days of
Spotify lookups. Once the quota is used up, Spotify answers with a long
pause (`QUOTA_EXCEEDED`). Spotify is then skipped until that pause ends, in
that run and later ones, and the summary says when it's available again.
Everything else still runs, and what couldn't be found without Spotify is
searched again on the next run.

### ISRCs

Apple's search API has no ISRCs, and Spotify gives only the matched track's. So
when an album from iTunes, Spotify or MusicBrainz is missing ISRCs, the same
album is looked up on Deezer and its ISRCs copied, along with the barcode and
label if those are missing too. Deezer's album must have the same name and
number of tracks, and its cover must match the album's; with no cover to
compare, the artist and every track title must match as well. Each ISRC goes
only to the track with the same disc, number and title.

This happens once per album, and the result is cached. Albums Deezer doesn't
have are tried again after 30 days, or right away with `--refresh-lookup`.
Some releases, especially smaller Japanese ones, aren't on Deezer at all, and
their tracks get no ISRC.

The only data sent to these services is the artist and album name, plus the
track title for Spotify, and artist names when checking an artist list.

## Cache

Lookups are cached in `~/.cache/tracksplitter` on macOS and Linux and in
`%USERPROFILE%\.cache\tracksplitter` on Windows, and are shared by all
recordings. To keep them somewhere else, set the `TRACKSPLITTER_DIR`
environment variable, or pass `--cache-dir` (which takes precedence). That lets
an automated tool keep its own cache and Spotify credentials apart from yours.

```
albums/<source>-<id>.json   album metadata, including the full track list
artwork/<source>-<id>.jpg   full-size cover
lookups/<checksum>.json     which album a recorded artwork image belongs to
scaled/<checksum>-<max>.jpg covers scaled down for embedding
artists.json                artist names checked on MusicBrainz and Spotify
spotify-rate-limit.json     time of the last Spotify request, and any block and its reason
spotify-requests.log        Spotify requests from the last 48 hours: time, endpoint, status,
                            and for a 429 its Retry-After and reason
```

Once an album is cached, any other track from it, in any recording, is tagged
without going online. That includes the same album captured from a different
player: it's matched by name and checked against the cached cover.

The cache directory also holds `spotify-app-token.json`, created with empty
values the first time TrackSplitter runs with lookup enabled:

```json
{
  "clientId": "",
  "clientSecret": ""
}
```

Fill in the Client ID and Client Secret of an app created at
https://developer.spotify.com/dashboard (choose the Web API; the redirect URI
isn't used). The file is never overwritten, and on macOS and Linux it's
readable only by you. Albums that weren't found before Spotify was set up are
searched again.

Instead of the file, the credentials can come from the environment variables
`TRACKSPLITTER_SPOTIFY_CLIENT_ID` and `TRACKSPLITTER_SPOTIFY_CLIENT_SECRET`.
When both are set they're used, and the file is neither read nor created. If
only one is set, TrackSplitter warns and falls back to the file.

Albums that couldn't be identified aren't searched again for 30 days unless you
pass `--refresh-lookup`. Delete the directory to clear the cache.

Full-size covers can be several megabytes (iTunes serves up to 3000×3000).
Before embedding, artwork larger than `--artwork-max-size` (1400 pixels by
default) is scaled down to a JPEG copy in `scaled/`; the full-size cover in
`artwork/` is kept unchanged. Use `--artwork-max-size 0` to embed covers at
full size.
