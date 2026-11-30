//! Decode audio with ffmpeg and look for dropouts: moments where a recording
//! lost its audio, such as when the player or OBS skipped a buffer.
//!
//! A dropout is exact digital silence that cuts in and out abruptly: loud audio
//! right up to the gap and right after it. Silence in music almost never looks
//! like that. It fades out first, or still carries a little noise or dither.
//!
//! Lossy codecs smear the gap's edges: AAC encoders (ffmpeg's newer ones, and
//! Apple's) leave up to about 40 ms of fading sound after the cut, and faint
//! "pre-echo" before the audio comes back, so the gap decodes as near-silence
//! with only a little exact silence in it. The edges are found by looking out
//! from the near-silence for where the sound suddenly fell and rose again.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

/// Sample rate the audio is analyzed at.
const RATE: u32 = 48_000;
/// Shortest run of near-silence that can be a dropout (15 ms).
const MIN_GAP: usize = RATE as usize * 15 / 1000;
/// "Near-silence": a peak of at most -54 dBFS.
const QUIET: u16 = 64;
/// How far on each side of the silence the gap's edges are looked for
/// (50 ms): the sound a codec smears into the gap.
const TAIL: usize = RATE as usize / 20;
/// The edges are found a millisecond at a time. The near-silence must also
/// hold this much exact silence (1 ms), which a noise floor or dither never
/// has.
const BLOCK: usize = RATE as usize / 1000;
/// At the edges, the sound falls (or rises) at least this many times (about
/// 10 dB) within a millisecond, and stays quieter all the way to the
/// silence. Fades change far more gradually. AAC at 128 kbit/s can ring at
/// only 10 dB below the music for 20 ms after a cut.
const DROP: u16 = 3;
/// "Loud": a peak above -40 dBFS.
const LOUD: u16 = 328;
/// Gaps this close to either end of the track are ignored (1 s): tracks can
/// begin or end on silence.
const MARGIN: usize = RATE as usize;

/// A dropout, in seconds from the start of the file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gap {
    pub start: f64,
    pub len: f64,
}

/// The result of decoding a whole file.
pub struct Decoded {
    /// ffmpeg's error messages, empty if the audio decoded cleanly.
    pub errors: Vec<String>,
    /// Whether ffmpeg exited successfully.
    pub success: bool,
    pub dropouts: Vec<Gap>,
}

impl Decoded {
    pub fn clean(&self) -> bool {
        self.success && self.errors.is_empty()
    }
}

/// Decode the first audio stream of `path`, collecting decode errors and
/// dropouts. None if ffmpeg can't be run.
pub fn decode(ffmpeg: &Path, path: &Path) -> Option<Decoded> {
    decode_range(ffmpeg, path, None)
}

/// Like `decode`, but only `duration` seconds from `start`, when given.
/// Dropouts are timed from `start`.
pub fn decode_range(ffmpeg: &Path, path: &Path, range: Option<(f64, f64)>) -> Option<Decoded> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-v", "error"]);
    if let Some((start, duration)) = range {
        cmd.args(["-ss", &format!("{start:.3}"), "-t", &format!("{duration:.3}")]);
    }
    let mut child = cmd
        .arg("-i")
        .arg(path)
        .args(["-map", "0:a:0", "-ac", "1", "-ar"])
        .arg(RATE.to_string())
        .args(["-f", "s16le", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // Read stderr on its own thread: a badly damaged file can produce enough
    // errors to fill the pipe while we're reading the audio.
    let mut stderr = child.stderr.take()?;
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let mut scanner = Scanner::default();
    let mut stdout = child.stdout.take()?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut odd: Option<u8> = None;
    loop {
        let n = match stdout.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let mut bytes = &buf[..n];
        if let Some(lo) = odd.take() {
            scanner.push(i16::from_le_bytes([lo, bytes[0]]));
            bytes = &bytes[1..];
        }
        let (pairs, rest) = bytes.as_chunks::<2>();
        for &p in pairs {
            scanner.push(i16::from_le_bytes(p));
        }
        odd = rest.first().copied();
    }
    let success = child.wait().ok()?.success();
    let errors = errors.join().unwrap_or_default();
    Some(Decoded {
        errors: errors.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect(),
        success,
        dropouts: scanner.finish(),
    })
}

/// Finds dropouts in a stream of mono samples at `RATE`, without keeping
/// the audio in memory.
#[derive(Default)]
struct Scanner {
    /// Samples seen so far.
    pos: usize,
    /// Peaks of the last `TAIL + MIN_GAP` samples, as a ring buffer: by the
    /// time a run of near-silence is long enough to check, it still holds the
    /// `TAIL` samples before the run.
    recent: Vec<u16>,
    /// The current run of near-silence.
    run: Option<Run>,
    /// A run that was cut into and has ended, waiting for `TAIL` samples
    /// after it: (cut, end).
    pending: Option<(usize, usize)>,
    found: Vec<(usize, usize)>,
}

#[derive(Clone, Copy)]
struct Run {
    start: usize,
    /// Zero samples in a row, so far.
    zeros: usize,
    /// Whether it has held `BLOCK` zero samples in a row.
    silent: bool,
    /// Once the run is `MIN_GAP` long, where the sound was cut (None: no
    /// cut, so not a dropout).
    cut: Option<Option<usize>>,
}

const CAP: usize = TAIL + MIN_GAP;

impl Scanner {
    fn push(&mut self, s: i16) {
        let a = s.unsigned_abs();
        if self.recent.len() < CAP {
            self.recent.push(a);
        } else {
            self.recent[self.pos % CAP] = a;
        }
        if a <= QUIET {
            let pos = self.pos;
            let run = self.run.get_or_insert(Run { start: pos, zeros: 0, silent: false, cut: None });
            run.zeros = if a == 0 { run.zeros + 1 } else { 0 };
            run.silent |= run.zeros >= BLOCK;
            let start = run.start;
            if pos + 1 - start == MIN_GAP {
                let cut = self.find_cut(start);
                if let Some(run) = &mut self.run {
                    run.cut = Some(cut);
                }
            }
        } else if let Some(Run { silent: true, cut: Some(Some(cut)), .. }) = self.run.take() {
            if cut >= MARGIN && self.pending.is_none() {
                self.pending = Some((cut, self.pos));
            }
        }
        if let Some((cut, end)) = self.pending {
            if self.pos + 1 - end >= TAIL {
                if let Some(rise) = self.find_rise(end) {
                    self.found.push((cut, rise));
                }
                self.pending = None;
            }
        }
        self.pos += 1;
    }

    fn at(&self, i: usize) -> u16 {
        self.recent[i % CAP]
    }

    /// Where the sound was cut before the near-silence starting at `start`:
    /// just after a loud millisecond, the sound falls `DROP` times quieter
    /// within the next millisecond and stays there until the near-silence.
    /// Of those within `TAIL`, the loudest: a codec's fading sound can have
    /// sudden steps of its own. None if the sound faded out instead.
    fn find_cut(&self, start: usize) -> Option<usize> {
        let mut best: Option<(u16, usize)> = None;
        for j in 0..TAIL / BLOCK {
            let Some(begin) = start.checked_sub((j + 1) * BLOCK) else { break };
            let end = begin + BLOCK;
            let peak = (begin..end).map(|i| self.at(i)).max().unwrap_or(0);
            if peak < LOUD || best.is_some_and(|(p, _)| peak <= p) {
                continue;
            }
            let last = (begin..start).rev().find(|&i| self.at(i) > peak / DROP).unwrap_or(begin);
            if last < end + BLOCK {
                best = Some((peak, last + 1));
            }
        }
        best.map(|(_, cut)| cut)
    }

    /// Where the sound came back after the near-silence ending at `end`, the
    /// mirror image of `find_cut`. The `TAIL` samples after `end` must have
    /// been seen. None if it faded in.
    fn find_rise(&self, end: usize) -> Option<usize> {
        let mut best: Option<(u16, usize)> = None;
        for j in 0..TAIL / BLOCK {
            let begin = end + j * BLOCK;
            let stop = begin + BLOCK;
            let peak = (begin..stop).map(|i| self.at(i)).max().unwrap_or(0);
            if peak < LOUD || best.is_some_and(|(p, _)| peak <= p) {
                continue;
            }
            let first = (end..stop).find(|&i| self.at(i) > peak / DROP).unwrap_or(begin);
            if first + BLOCK >= begin {
                best = Some((peak, first));
            }
        }
        best.map(|(_, rise)| rise)
    }

    fn finish(self) -> Vec<Gap> {
        let total = self.pos;
        self.found
            .into_iter()
            .filter(|&(_, end)| end + MARGIN <= total)
            .map(|(start, end)| Gap { start: start as f64 / RATE as f64, len: (end - start) as f64 / RATE as f64 })
            .collect()
    }
}

/// "1:33.22 (69 ms), 2:05.10 (64 ms)"
pub fn describe(gaps: &[Gap]) -> String {
    gaps.iter()
        .map(|g| {
            let cs = (g.start * 100.0).round() as u64;
            format!("{}:{:02}.{:02} ({} ms)", cs / 6000, cs / 100 % 60, cs % 100, (g.len * 1000.0).round() as u64)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: usize = RATE as usize / 1000;

    /// A loud tone with stretches of silence: (start ms, length ms, fade).
    fn signal(total_ms: usize, gaps: &[(usize, usize, bool)]) -> Vec<i16> {
        let mut x: Vec<i16> =
            (0..total_ms * MS).map(|i| ((i as f64 * 0.05).sin() * 8000.0) as i16).collect();
        for &(start, len, fade) in gaps {
            if fade {
                // The music fades out over 50 ms before going silent.
                for i in 0..50 * MS {
                    let p = start * MS - 50 * MS + i;
                    x[p] = (x[p] as f64 * (1.0 - i as f64 / (50 * MS) as f64).powi(4)) as i16;
                }
            }
            x[start * MS..(start + len) * MS].fill(0);
        }
        x
    }

    fn scan(x: &[i16]) -> Vec<Gap> {
        let mut s = Scanner::default();
        for &v in x {
            s.push(v);
        }
        s.finish()
    }

    #[test]
    fn finds_abrupt_gaps() {
        let mut x = signal(10_000, &[(3_000, 69, false), (6_000, 64, false)]);
        // Codec ringing: 4 ms of faint audio on both sides of the first gap.
        for i in (2_996 * MS..3_000 * MS).chain(3_069 * MS..3_073 * MS) {
            x[i] = (x[i] / 400).max(1);
        }
        let gaps = scan(&x);
        assert_eq!(gaps.len(), 2);
        // The ringing on both sides of the first gap counts as part of it.
        assert!((gaps[0].start - 2.996).abs() < 0.001 && (gaps[0].len - 0.077).abs() < 0.001, "{gaps:?}");
        assert!((gaps[1].start - 6.0).abs() < 0.001 && (gaps[1].len - 0.064).abs() < 0.001, "{gaps:?}");
        assert_eq!(describe(&gaps), "0:03.00 (77 ms), 0:06.00 (64 ms)");
    }

    #[test]
    fn finds_gaps_a_codec_smeared() {
        // AAC fills the first 36 ms of a 60 ms gap with sound fading from
        // -20 dB, leaving 24 ms of exact silence.
        let mut x = signal(10_000, &[(4_000, 60, false)]);
        for i in 0..36 * MS {
            let fade = 0.1 * (-(i as f64) / (6.0 * MS as f64)).exp();
            x[4_000 * MS + i] = (((i as f64) * 0.05).sin() * 8000.0 * fade) as i16;
        }
        let gaps = scan(&x);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!((gaps[0].start - 4.0).abs() < 0.001 && (gaps[0].len - 0.060).abs() < 0.001, "{gaps:?}");

        // And with the faint "pre-echo" that comes before the audio returns,
        // leaving only 4 ms of exact silence in near-silence.
        let mut z = x.clone();
        for i in 0..20 * MS {
            let level = 40.0 * (i as f64 / (20 * MS) as f64);
            z[4_040 * MS + i] = (((i as f64) * 0.05).sin() * level) as i16;
        }
        let gaps = scan(&z);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!((gaps[0].start - 4.0).abs() < 0.001 && (gaps[0].len - 0.060).abs() < 0.001, "{gaps:?}");

        // Pre-echo with a step of its own: the gap ends where the music
        // returns, not at the step.
        let mut w = z.clone();
        for (i, v) in w.iter_mut().enumerate().take(4_060 * MS).skip(4_050 * MS) {
            *v = ((i as f64 * 0.05).sin() * 400.0) as i16;
        }
        let gaps = scan(&w);
        assert_eq!(gaps.len(), 1, "{gaps:?}");
        assert!((gaps[0].len - 0.060).abs() < 0.001, "{gaps:?}");

        // Music fading back in over 50 ms isn't a dropout either.
        let mut v = x.clone();
        for i in 0..50 * MS {
            let p = 4_060 * MS + i;
            v[p] = (v[p] as f64 * (i as f64 / (50 * MS) as f64).powi(4)) as i16;
        }
        assert!(scan(&v).is_empty());

        // The same with a 50 ms fade-out before it is music.
        let mut y = signal(10_000, &[(4_000, 60, true)]);
        y[4_000 * MS..4_036 * MS].copy_from_slice(&x[4_000 * MS..4_036 * MS]);
        assert!(scan(&y).is_empty());
    }

    #[test]
    fn ignores_musical_silence() {
        assert!(scan(&signal(10_000, &[(3_000, 500, true)])).is_empty(), "fade-out");
        assert!(scan(&signal(10_000, &[(3_000, 10, false)])).is_empty(), "too short");
        assert!(scan(&signal(10_000, &[(500, 69, false), (9_500, 69, false)])).is_empty(), "near the ends");
        // Silence with dither noise isn't digital silence.
        let mut x = signal(10_000, &[]);
        for (i, v) in x[3_000 * MS..3_100 * MS].iter_mut().enumerate() {
            *v = if i % 7 == 0 { 1 } else { 0 };
        }
        assert!(scan(&x).is_empty(), "dither");
    }

    /// Needs ffmpeg on the PATH; skipped otherwise.
    #[test]
    fn finds_dropouts_in_encoded_files() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-silence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 9 s of noise with 60 ms cut out at 2.5 s and 6.5 s. The volume is
        // decided per frame, so the frames are made 1 ms long. Where the
        // gaps fall against AAC's frames, ffmpeg 9 leaves about 18 ms of
        // exact silence in the first and 2 ms in the second.
        let source = "anoisesrc=d=9:a=0.3:r=48000:nb_samples=48,\
                      volume='if(between(t,2.5,2.56)+between(t,6.5,6.56),0,1)':eval=frame";
        // FLAC keeps the cut exact; AAC smears it.
        for (ext, codec, tolerance) in [("flac", "flac", 0.001), ("m4a", "aac", 0.005)] {
            let path = dir.join(format!("t.{ext}"));
            let made = Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", source, "-c:a", codec])
                .arg(&path)
                .status()
                .is_ok_and(|s| s.success());
            if !made {
                eprintln!("ffmpeg not available; skipping");
                return;
            }
            let d = decode(Path::new("ffmpeg"), &path).unwrap();
            assert!(d.clean(), "{:?}", d.errors);
            assert_eq!(d.dropouts.len(), 2, "{ext}: {:?}", d.dropouts);
            for (g, at) in d.dropouts.iter().zip([2.5, 6.5]) {
                assert!((g.start - at).abs() < tolerance && (g.len - 0.06).abs() < 0.003, "{ext}: {g:?}");
            }

            // A range is timed from its start.
            let d = decode_range(Path::new("ffmpeg"), &path, Some((5.0, 4.0))).unwrap();
            assert_eq!(d.dropouts.len(), 1, "{ext}: {:?}", d.dropouts);
            assert!((d.dropouts[0].start - 1.5).abs() < tolerance + 0.002, "{ext}: {:?}", d.dropouts);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
