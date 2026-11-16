//! Tags that ffmpeg can't write to .m4a files.
//!
//! MP4 has no standard atoms for ISRC, label or barcode. The common
//! convention (iTunes, MusicBrainz Picard, foobar2000, Mp3tag) is a freeform
//! atom, `----:com.apple.iTunes:<NAME>`, which ffmpeg's muxer doesn't write.
//! These are added to the finished file with `mp4ameta`.

use mp4ameta::{Data, FreeformIdent, Tag};
use std::path::Path;

/// ffmpeg tag keys that are moved to freeform atoms, and the atom names.
const FREEFORM: [(&str, &str); 3] = [("isrc", "ISRC"), ("publisher", "LABEL"), ("barcode", "BARCODE")];

/// (key, value) tag pairs.
pub type Tags = Vec<(&'static str, String)>;

/// Split tags into those ffmpeg writes and freeform (atom name, value) pairs.
pub fn split_tags(tags: Tags) -> (Tags, Tags) {
    let mut ffmpeg = Vec::new();
    let mut freeform = Vec::new();
    for (k, v) in tags {
        match FREEFORM.iter().find(|(key, _)| *key == k) {
            Some((_, name)) => freeform.push((*name, v)),
            None => ffmpeg.push((k, v)),
        }
    }
    (ffmpeg, freeform)
}

/// Add freeform `com.apple.iTunes` atoms to an existing .m4a file, keeping
/// its other tags, artwork and audio.
pub fn write_freeform(path: &Path, tags: &[(&str, String)]) -> Result<(), String> {
    let mut tag = Tag::read_from_path(path).map_err(|e| format!("cannot read tags of {}: {e}", path.display()))?;
    for (name, value) in tags {
        tag.set_data(FreeformIdent::new_borrowed("com.apple.iTunes", name), Data::Utf8(value.clone()));
    }
    tag.write_to_path(path).map_err(|e| format!("cannot write tags to {}: {e}", path.display()))
}

/// A box in the file: where it starts and how long it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxPos {
    pub offset: u64,
    pub size: u64,
}

/// Purchase-info boxes in unprotected audio sample entries (`mp4a`): `pinf`
/// in recent iTunes Store purchases, `sinf` in older iTunes Plus ones. They
/// hold the buyer's name, an account ID and purchase rights, and nothing needs
/// them to play the audio. Entries for protected audio (`drms`, `enca`) need
/// their `sinf` to play and are not looked into.
pub fn find_purchase_sinf(path: &Path) -> Result<Vec<BoxPos>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let err = |e: &dyn std::fmt::Display| format!("cannot read {}: {e}", path.display());
    let mut file = std::fs::File::open(path).map_err(|e| err(&e))?;
    let len = file.metadata().map_err(|e| err(&e))?.len();

    // Find moov at the top level, then read it into memory (it holds only
    // metadata; the audio is in mdat).
    let mut off = 0u64;
    while off + 8 <= len {
        let mut hdr = [0u8; 16];
        file.seek(SeekFrom::Start(off)).map_err(|e| err(&e))?;
        let n = file.read(&mut hdr).map_err(|e| err(&e))?;
        if n < 8 {
            break;
        }
        let (size, _) = box_size(&hdr, len - off);
        if size < 8 {
            break;
        }
        if &hdr[4..8] == b"moov" {
            let mut moov = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(off)).map_err(|e| err(&e))?;
            file.read_exact(&mut moov).map_err(|e| err(&e))?;
            let mut found = Vec::new();
            walk_for_sinf(&moov, 0, moov.len(), &mut found, false);
            return Ok(found.into_iter().map(|p| BoxPos { offset: off + p.offset, size: p.size }).collect());
        }
        off += size;
    }
    Ok(Vec::new())
}

/// (box size, header length); size 0 means "to the end".
fn box_size(hdr: &[u8], remaining: u64) -> (u64, u64) {
    let small = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    match small {
        1 if hdr.len() >= 16 => (u64::from_be_bytes(hdr[8..16].try_into().unwrap()), 16),
        0 => (remaining, 8),
        n => (n, 8),
    }
}

fn walk_for_sinf(d: &[u8], mut off: usize, end: usize, found: &mut Vec<BoxPos>, in_audio_entry: bool) {
    while off + 8 <= end {
        let (size, hdr) = box_size(&d[off..end.min(off + 16)], (end - off) as u64);
        let size = size as usize;
        if size < 8 || off + size > end {
            return;
        }
        let typ = &d[off + 4..off + 8];
        let body = off + hdr as usize;
        match typ {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => walk_for_sinf(d, body, off + size, found, false),
            // Full box: version/flags and entry count before the entries.
            b"stsd" => walk_for_sinf(d, body + 8, off + size, found, false),
            b"mp4a" if body + 10 <= off + size => {
                // Audio sample entry: 8 bytes, then a sound description whose
                // length depends on its version.
                let version = u16::from_be_bytes([d[body + 8], d[body + 9]]);
                let fields = match version {
                    0 => 28,
                    1 => 44,
                    2 => 64,
                    _ => return,
                };
                walk_for_sinf(d, off + 8 + fields, off + size, found, true);
            }
            b"sinf" | b"pinf" if in_audio_entry => found.push(BoxPos { offset: off as u64, size: size as u64 }),
            _ => {}
        }
        off += size;
    }
}

/// Turn each box into an empty `free` box of the same size, so nothing else
/// in the file moves.
pub fn blank_boxes(path: &Path, boxes: &[BoxPos]) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    let err = |e: &dyn std::fmt::Display| format!("cannot write {}: {e}", path.display());
    let mut file = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| err(&e))?;
    for b in boxes {
        if b.size < 8 || b.size > u32::MAX as u64 {
            return Err(err(&format!("unexpected box size {}", b.size)));
        }
        let mut blank = vec![0u8; b.size as usize];
        blank[..4].copy_from_slice(&(b.size as u32).to_be_bytes());
        blank[4..8].copy_from_slice(b"free");
        file.seek(SeekFrom::Start(b.offset)).map_err(|e| err(&e))?;
        file.write_all(&blank).map_err(|e| err(&e))?;
    }
    file.sync_all().map_err(|e| err(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn splits_freeform_tags() {
        let (ff, free) = split_tags(vec![
            ("title", "T".into()),
            ("isrc", "X1".into()),
            ("publisher", "L".into()),
            ("barcode", "123".into()),
        ]);
        assert_eq!(ff, vec![("title", "T".to_string())]);
        assert_eq!(
            free,
            vec![("ISRC", "X1".to_string()), ("LABEL", "L".to_string()), ("BARCODE", "123".to_string())]
        );
    }

    /// Needs ffmpeg on the PATH; skipped otherwise.
    #[test]
    fn adds_freeform_tags_and_keeps_the_rest() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-m4a-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cover = dir.join("cover.png");
        image::RgbImage::from_pixel(64, 64, image::Rgb([200, 30, 30])).save(&cover).unwrap();
        let out = dir.join("t.m4a");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-i"])
            .arg(&cover)
            .args(["-map", "0:a", "-map", "1:v", "-c:v", "copy", "-disposition:v:0", "attached_pic"])
            .args(["-c:a", "aac", "-metadata", "title=Song", "-metadata", "track=3/9", "-movflags", "+faststart"])
            .arg(&out)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("ffmpeg not available; skipping");
            return;
        }
        let before = Tag::read_from_path(&out).unwrap();

        write_freeform(&out, &[("ISRC", "JPE561703332".into()), ("LABEL", "Some Label".into())]).unwrap();

        let tag = Tag::read_from_path(&out).unwrap();
        assert_eq!(tag.isrc(), Some("JPE561703332"));
        assert_eq!(
            tag.strings_of(&FreeformIdent::new_static("com.apple.iTunes", "LABEL")).next(),
            Some("Some Label")
        );
        assert_eq!(tag.title(), Some("Song"));
        assert_eq!(tag.track(), (Some(3), Some(9)));
        assert_eq!(tag.artwork().map(|a| a.data.len()), before.artwork().map(|a| a.data.len()));
        assert_eq!(tag.duration(), before.duration());
        // The audio still decodes from start to end.
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&out)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success() && decoded.stderr.is_empty(), "{:?}", decoded);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn bx(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(typ);
        v.extend_from_slice(body);
        v
    }

    /// moov/trak/mdia/minf/stbl/stsd/<entry>/sinf with buyer info, as in
    /// iTunes Plus purchases.
    fn file_with_sinf(entry: &[u8; 4]) -> Vec<u8> {
        file_with(entry, b"sinf")
    }

    fn file_with(entry: &[u8; 4], info_box: &[u8; 4]) -> Vec<u8> {
        let sinf = bx(info_box, &[bx(b"frma", b"mp4a"), bx(b"schi", &bx(b"name", b"Jane Buyer jane@example.com"))].concat());
        let mut sound = vec![0u8; 28]; // version 0 sound description
        sound[7] = 1; // data reference index
        let esds = bx(b"esds", &[0u8; 20]);
        let mp4a = bx(entry, &[sound, esds, sinf].concat());
        let stsd = bx(b"stsd", &[vec![0, 0, 0, 0, 0, 0, 0, 1], mp4a].concat());
        let moov = bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"minf", &bx(b"stbl", &stsd)))));
        [bx(b"ftyp", b"M4A \0\0\0\0"), moov, bx(b"mdat", &[7u8; 64])].concat()
    }

    #[test]
    fn blanks_purchase_sinf_in_place() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-sinf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.m4a");
        let original = file_with_sinf(b"mp4a");
        std::fs::write(&path, &original).unwrap();

        let found = find_purchase_sinf(&path).unwrap();
        assert_eq!(found.len(), 1);
        blank_boxes(&path, &found).unwrap();

        let after = std::fs::read(&path).unwrap();
        assert_eq!(after.len(), original.len(), "nothing moves");
        let (o, n) = (found[0].offset as usize, found[0].size as usize);
        assert_eq!(&after[o + 4..o + 8], b"free");
        assert!(after[o + 8..o + n].iter().all(|&b| b == 0));
        assert_eq!(&after[..o], &original[..o], "bytes before are unchanged");
        assert_eq!(&after[o + n..], &original[o + n..], "bytes after are unchanged");
        assert!(!after.windows(4).any(|w| w == b"jane"), "buyer info is gone");
        assert!(find_purchase_sinf(&path).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_pinf_too() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-pinf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.m4a");
        std::fs::write(&path, file_with(b"mp4a", b"pinf")).unwrap();
        assert_eq!(find_purchase_sinf(&path).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leaves_protected_audio_alone() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-drm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.m4p");
        std::fs::write(&path, file_with_sinf(b"drms")).unwrap();
        assert!(find_purchase_sinf(&path).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
