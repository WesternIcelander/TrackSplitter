//! Decode audio with ffmpeg and look for dropouts: moments where a recording
//! lost its audio, such as when the player or OBS skipped a buffer.
//!
//! A dropout is exact digital silence that cuts in and out abruptly: loud audio
//! right up to the gap and right after it. Silence in music almost never looks
//! like that. It fades out first, or still carries a little noise or dither.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

/// Sample rate the audio is analyzed at.
const RATE: u32 = 48_000;
/// Shortest gap reported (20 ms).
const MIN_GAP: usize = RATE as usize / 50;
/// How close to a gap, on each side, audio must be loud (10 ms). Lossy codecs
/// leave a few milliseconds of faint ringing between the audio and the
/// silence, so this can't be much shorter.
const EDGE: usize = RATE as usize / 100;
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
    let mut child = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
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
    /// Peaks of the last `EDGE` samples, as a ring buffer.
    recent: Vec<u16>,
    /// Start of the current run of zero samples, and the peak before it.
    run: Option<(usize, u16)>,
    /// A run that has ended, waiting for `EDGE` samples after it:
    /// (start, end, peak before, peak after so far).
    pending: Option<(usize, usize, u16, u16)>,
    found: Vec<(usize, usize)>,
}

impl Scanner {
    fn push(&mut self, s: i16) {
        let a = s.unsigned_abs();
        if let Some((start, end, before, after)) = &mut self.pending {
            *after = (*after).max(a);
            if self.pos - *end + 1 >= EDGE {
                if *before >= LOUD && *after >= LOUD {
                    self.found.push((*start, *end));
                }
                self.pending = None;
            }
        }
        if s == 0 {
            if self.run.is_none() {
                let before = if self.recent.len() == EDGE { self.recent.iter().copied().max().unwrap_or(0) } else { 0 };
                self.run = Some((self.pos, before));
            }
        } else if let Some((start, before)) = self.run.take() {
            if self.pos - start >= MIN_GAP && start >= MARGIN && self.pending.is_none() {
                self.pending = Some((start, self.pos, before, a));
            }
        }
        if self.recent.len() < EDGE {
            self.recent.push(a);
        } else {
            self.recent[self.pos % EDGE] = a;
        }
        self.pos += 1;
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
        assert!((gaps[0].start - 3.0).abs() < 0.001 && (gaps[0].len - 0.069).abs() < 0.001);
        assert!((gaps[1].start - 6.0).abs() < 0.001);
        assert_eq!(describe(&gaps), "0:03.00 (69 ms), 0:06.00 (64 ms)");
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

    #[test]
    fn finds_dropouts_in_an_encoded_file() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-silence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.m4a");
        // 6 s of noise with 60 ms cut out at 2.5 s, encoded to AAC.
        let made = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("anoisesrc=d=6:a=0.3:r=48000,volume='if(between(t,2.5,2.56),0,1)':eval=frame")
            .args(["-af", "asetnsamples=48"])
            .args(["-c:a", "aac", "-b:a", "256k"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let d = decode(Path::new("ffmpeg"), &path).unwrap();
        assert!(d.clean(), "{:?}", d.errors);
        assert_eq!(d.dropouts.len(), 1, "{:?}", d.dropouts);
        assert!((d.dropouts[0].start - 2.5).abs() < 0.03, "{:?}", d.dropouts);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
