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

/// A top-level box: where it is, how long, and its type.
#[derive(Debug, Clone, Copy)]
struct TopBox {
    offset: u64,
    size: u64,
    typ: [u8; 4],
}

fn top_boxes(file: &mut std::fs::File, len: u64) -> std::io::Result<Vec<TopBox>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut boxes = Vec::new();
    let mut off = 0u64;
    while off + 8 <= len {
        let mut hdr = [0u8; 16];
        file.seek(SeekFrom::Start(off))?;
        let n = file.read(&mut hdr)?;
        if n < 8 {
            break;
        }
        let (size, _) = box_size(&hdr[..n], len - off);
        if size < 8 || off + size > len {
            break;
        }
        boxes.push(TopBox { offset: off, size, typ: hdr[4..8].try_into().unwrap() });
        off += size;
    }
    Ok(boxes)
}

/// Whether the file's `moov` comes after audio data (`mdat`), so players
/// must read to the end of the file before they can start.
pub fn moov_after_mdat(path: &Path) -> Result<bool, String> {
    let err = |e: &dyn std::fmt::Display| format!("cannot read {}: {e}", path.display());
    let mut file = std::fs::File::open(path).map_err(|e| err(&e))?;
    let len = file.metadata().map_err(|e| err(&e))?.len();
    let boxes = top_boxes(&mut file, len).map_err(|e| err(&e))?;
    let moov = boxes.iter().position(|b| &b.typ == b"moov");
    let mdat = boxes.iter().position(|b| &b.typ == b"mdat");
    Ok(matches!((moov, mdat), (Some(m), Some(d)) if m > d))
}

/// What `rewrite_moov` changed.
#[derive(Debug, Default, PartialEq)]
pub struct Rewritten {
    /// `moov` was after the audio and is now in front of it.
    pub moved: bool,
    /// Purchase-info boxes removed.
    pub removed: usize,
}

/// Move `moov` to the front of the file, after `ftyp`, as ffmpeg's
/// `-movflags +faststart` does, and with `strip_purchase`, remove the
/// purchase-info boxes `find_purchase_sinf` finds. Everything else keeps its
/// order, and the chunk offsets in `moov` (`stco`, `co64`) are fixed for
/// where the audio ends up. The file is rewritten next to itself and renamed
/// into place, and only when there's something to change.
pub fn rewrite_moov(path: &Path, strip_purchase: bool) -> Result<Rewritten, String> {
    rewrite_moov_within(path, strip_purchase, u32::MAX as u64)
}

/// `rewrite_moov` without removing anything. Returns whether moov moved.
pub fn move_moov_first(path: &Path) -> Result<bool, String> {
    rewrite_moov(path, false).map(|r| r.moved)
}

/// `rewrite_moov`, with `limit` as the largest offset a 32-bit table (`stco`)
/// may hold, so tests can reach it without a 4 GB file.
fn rewrite_moov_within(path: &Path, strip_purchase: bool, limit: u64) -> Result<Rewritten, String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let err = |e: &dyn std::fmt::Display| format!("cannot rewrite {}: {e}", path.display());
    let mut file = std::fs::File::open(path).map_err(|e| err(&e))?;
    let meta = file.metadata().map_err(|e| err(&e))?;
    let len = meta.len();
    let boxes = top_boxes(&mut file, len).map_err(|e| err(&e))?;
    let Some(m) = boxes.iter().position(|b| &b.typ == b"moov") else {
        return Ok(Rewritten::default());
    };
    let moved = boxes[..m].iter().any(|b| &b.typ == b"mdat");
    if !moved && !strip_purchase {
        return Ok(Rewritten::default());
    }

    let mut moov = vec![0u8; boxes[m].size as usize];
    file.seek(SeekFrom::Start(boxes[m].offset)).map_err(|e| err(&e))?;
    file.read_exact(&mut moov).map_err(|e| err(&e))?;
    let same = |x| Some(x);
    let edit = |relocate, widen| Rebuild { relocate, widen, limit, strip_purchase };
    let mut removed = 0;
    let stripped = rebuild(&moov, &edit(&same, false), Level::Other, &mut removed).map_err(|e| err(&e))?;
    if !moved && removed == 0 {
        return Ok(Rewritten::default());
    }
    if boxes.iter().any(|b| &b.typ == b"moof") {
        return Err(err(&"fragmented files aren't supported"));
    }
    let covered: u64 = boxes.iter().map(|b| b.size).sum();
    if covered != len {
        return Err(err(&"the file has trailing data that isn't a box"));
    }

    // The new order: ftyp (if first), moov, then the rest as they were.
    let mut order: Vec<usize> = Vec::new();
    if &boxes[0].typ == b"ftyp" {
        order.push(0);
    }
    order.push(m);
    let first = order.clone();
    order.extend((0..boxes.len()).filter(|i| !first.contains(i)));
    // Where each box starts in the new file, given moov's new size.
    let layout = |moov_size: usize| {
        let mut new_offset = vec![0u64; boxes.len()];
        let mut at = 0u64;
        for &i in &order {
            new_offset[i] = at;
            at += if i == m { moov_size as u64 } else { boxes[i].size };
        }
        new_offset
    };

    let mut n = 0;
    let placed = relocator(&boxes, layout(stripped.len()));
    let moov = match rebuild(&moov, &edit(&placed, false), Level::Other, &mut n) {
        // Past what stco can hold: make every table co64. That makes moov
        // bigger, which moves the audio further back, so place it again.
        Err(FixErr::Overflow) => {
            let grown = rebuild(&moov, &edit(&same, true), Level::Other, &mut n).map_err(|e| err(&e))?.len();
            rebuild(&moov, &edit(&relocator(&boxes, layout(grown)), true), Level::Other, &mut n)
        }
        other => other,
    }
    .map_err(|e| err(&e))?;

    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tracksplitter-tmp"));
    let result = (|| -> std::io::Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        for &i in &order {
            if i == m {
                out.write_all(&moov)?;
            } else {
                file.seek(SeekFrom::Start(boxes[i].offset))?;
                let copied = std::io::copy(&mut (&mut file).take(boxes[i].size), &mut out)?;
                if copied != boxes[i].size {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "file changed while copying"));
                }
            }
        }
        let out = out.into_inner().map_err(|e| e.into_error())?;
        out.set_permissions(meta.permissions())?;
        out.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err(&e));
    }
    Ok(Rewritten { moved, removed })
}

/// A file offset's new place: the same distance into the same top-level box.
fn relocator(boxes: &[TopBox], new_offset: Vec<u64>) -> impl Fn(u64) -> Option<u64> + '_ {
    move |x| {
        let i = boxes.iter().position(|b| x >= b.offset && x < b.offset + b.size)?;
        Some(x - boxes[i].offset + new_offset[i])
    }
}

#[derive(Debug, PartialEq)]
enum FixErr {
    /// An offset is past what a 32-bit table can hold.
    Overflow,
    Damaged(&'static str),
}

impl std::fmt::Display for FixErr {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            FixErr::Overflow => f.write_str("the file is too large for its chunk offsets"),
            FixErr::Damaged(why) => f.write_str(why),
        }
    }
}

/// How to rebuild `moov`.
struct Rebuild<'a> {
    /// Each chunk offset's new value.
    relocate: &'a dyn Fn(u64) -> Option<u64>,
    /// Make `stco` tables `co64`.
    widen: bool,
    /// The largest offset `stco` can hold.
    limit: u64,
    /// Remove purchase-info boxes from unprotected audio sample entries.
    strip_purchase: bool,
}

/// Where in `moov` a list of boxes is.
#[derive(Clone, Copy, PartialEq)]
enum Level {
    Other,
    /// The entries of `stsd`.
    SampleEntries,
    /// Inside an unprotected audio sample entry (`mp4a`).
    AudioEntry,
}

/// A copy of the boxes in `d`, changed as `how` says. Boxes that hold a
/// changed box get their sizes fixed; a 64-bit size stays 64-bit. Counts
/// the purchase-info boxes removed in `removed`.
fn rebuild(d: &[u8], how: &Rebuild, level: Level, removed: &mut usize) -> Result<Vec<u8>, FixErr> {
    let mut out = Vec::with_capacity(d.len());
    let mut off = 0;
    while off + 8 <= d.len() {
        let (size, hdr) = box_size(&d[off..d.len().min(off + 16)], (d.len() - off) as u64);
        let (size, hdr) = (size as usize, hdr as usize);
        if size < hdr || off + size > d.len() {
            return Err(FixErr::Damaged("damaged moov"));
        }
        let mut typ: [u8; 4] = d[off + 4..off + 8].try_into().unwrap();
        let body = &d[off + hdr..off + size];
        let new_body = match &typ {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => Some(rebuild(body, how, Level::Other, removed)?),
            // Version, flags and entry count, then the sample entries.
            b"stsd" if body.len() >= 8 => {
                Some([&body[..8], &rebuild(&body[8..], how, Level::SampleEntries, removed)?].concat())
            }
            b"mp4a" if level == Level::SampleEntries && body.len() >= 10 => {
                // The entry's fields, whose length depends on the sound
                // description's version, then its boxes.
                let fields = match u16::from_be_bytes([body[8], body[9]]) {
                    0 => 28,
                    1 => 44,
                    2 => 64,
                    _ => usize::MAX,
                };
                (fields <= body.len())
                    .then(|| Ok([&body[..fields], &rebuild(&body[fields..], how, Level::AudioEntry, removed)?].concat()))
                    .transpose()?
            }
            b"sinf" | b"pinf" if level == Level::AudioEntry && how.strip_purchase => {
                *removed += 1;
                off += size;
                continue;
            }
            b"stco" | b"co64" => Some(offset_table(&mut typ, body, how)?),
            _ => None,
        };
        let Some(new_body) = new_body else {
            out.extend_from_slice(&d[off..off + size]);
            off += size;
            continue;
        };
        if hdr == 16 {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&typ);
            out.extend_from_slice(&((new_body.len() + 16) as u64).to_be_bytes());
        } else {
            let size = u32::try_from(new_body.len() + 8).map_err(|_| FixErr::Damaged("moov is too large"))?;
            out.extend_from_slice(&size.to_be_bytes());
            out.extend_from_slice(&typ);
        }
        out.extend_from_slice(&new_body);
        off += size;
    }
    out.extend_from_slice(&d[off..]);
    Ok(out)
}

/// A chunk offset table (`stco`, `co64`) with each offset relocated, widened
/// to `co64` (and `typ` changed) if `how` says.
fn offset_table(typ: &mut [u8; 4], body: &[u8], how: &Rebuild) -> Result<Vec<u8>, FixErr> {
    let damaged = FixErr::Damaged("damaged chunk offset table");
    let wide = typ == b"co64";
    let width = if wide { 8 } else { 4 };
    if body.len() < 8 {
        return Err(damaged);
    }
    let count = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
    let table_end = 8 + count * width;
    if table_end > body.len() {
        return Err(damaged);
    }
    let out_wide = wide || how.widen;
    let mut nb = body[..8].to_vec(); // version, flags, entry count
    for k in 0..count {
        let p = 8 + k * width;
        let old = if wide {
            u64::from_be_bytes(body[p..p + 8].try_into().unwrap())
        } else {
            u32::from_be_bytes(body[p..p + 4].try_into().unwrap()) as u64
        };
        let new = (how.relocate)(old).ok_or(FixErr::Damaged("a chunk offset points outside the file"))?;
        if out_wide {
            nb.extend_from_slice(&new.to_be_bytes());
        } else if new > how.limit {
            return Err(FixErr::Overflow);
        } else {
            nb.extend_from_slice(&(new as u32).to_be_bytes());
        }
    }
    nb.extend_from_slice(&body[table_end..]);
    if out_wide {
        *typ = *b"co64";
    }
    Ok(nb)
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
            err!("ffmpeg not available; skipping");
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
    fn removes_purchase_info_and_fixes_offsets() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-sinf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.m4a");
        // ftyp, then moov with an audio entry holding pinf and Apple's
        // padding, and a table of two chunks; then the audio.
        let pinf = bx(b"pinf", &[bx(b"frma", b"mp4a"), bx(b"schi", &bx(b"name", b"Jane Buyer jane@example.com"))].concat());
        let mut sound = vec![0u8; 28];
        sound[7] = 1;
        let mp4a = bx(b"mp4a", &[sound, bx(b"esds", &[0u8; 20]), pinf.clone(), bx(b"free", &[0u8; 16])].concat());
        let stsd = bx(b"stsd", &[vec![0, 0, 0, 0, 0, 0, 0, 1], mp4a].concat());
        let ftyp = bx(b"ftyp", b"M4A \0\0\0\0");
        let audio: Vec<u8> = (0..64u8).collect();
        let moov = |first: u32| {
            let mut stco = vec![0, 0, 0, 0, 0, 0, 0, 2];
            stco.extend(first.to_be_bytes());
            stco.extend((first + 32).to_be_bytes());
            let stbl = bx(b"stbl", &[stsd.clone(), bx(b"stco", &stco)].concat());
            bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"minf", &stbl))))
        };
        let first = (ftyp.len() + moov(0).len() + 8) as u32;
        let original = [ftyp.clone(), moov(first), bx(b"mdat", &audio)].concat();
        std::fs::write(&path, &original).unwrap();

        assert_eq!(rewrite_moov(&path, false).unwrap(), Rewritten::default());
        assert_eq!(std::fs::read(&path).unwrap(), original, "moov is first and nothing to remove");

        assert_eq!(rewrite_moov(&path, true).unwrap(), Rewritten { moved: false, removed: 1 });
        let after = std::fs::read(&path).unwrap();
        assert_eq!(after.len(), original.len() - pinf.len());
        assert_eq!(boxes_in(&path), ["ftyp", "moov", "mdat"]);
        assert!(!after.windows(4).any(|w| w == b"Jane" || w == b"pinf"), "buyer info is gone");
        assert!(after.windows(4).any(|w| w == b"free"), "Apple's padding is kept");
        assert!(find_purchase_sinf(&path).unwrap().is_empty());
        // The chunk offsets point at the same audio, now earlier in the file.
        let t = after.windows(4).position(|w| w == b"stco").unwrap() + 12;
        let at = |k: usize| u32::from_be_bytes(after[t + 4 * k..t + 4 * k + 4].try_into().unwrap()) as usize;
        assert_eq!(at(0), first as usize - pinf.len());
        assert_eq!((&after[at(0)..at(0) + 32], &after[at(1)..at(1) + 32]), (&audio[..32], &audio[32..]));

        assert_eq!(rewrite_moov(&path, true).unwrap(), Rewritten::default(), "nothing left to do");
        assert_eq!(std::fs::read(&path).unwrap(), after);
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
        let original = file_with_sinf(b"drms");
        std::fs::write(&path, &original).unwrap();
        assert!(find_purchase_sinf(&path).unwrap().is_empty());
        assert_eq!(rewrite_moov(&path, true).unwrap(), Rewritten::default());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn boxes_in(p: &Path) -> Vec<String> {
        let mut f = std::fs::File::open(p).unwrap();
        let len = f.metadata().unwrap().len();
        top_boxes(&mut f, len).unwrap().iter().map(|b| String::from_utf8_lossy(&b.typ).into_owned()).collect()
    }

    /// The decoded audio, the cover and the chapters, as ffmpeg sees them.
    fn content(p: &Path) -> Vec<String> {
        let run = |args: &[&str]| {
            let o = Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(p).args(args).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        vec![
            run(&["-map", "0:a", "-f", "md5", "-"]),
            run(&["-map", "0:v", "-c", "copy", "-f", "md5", "-"]),
            run(&["-f", "ffmetadata", "-"]),
        ]
    }

    /// An ffmpeg-made file with moov after the audio, a cover and chapters;
    /// None without ffmpeg.
    fn moov_last_file(dir: &Path) -> Option<std::path::PathBuf> {
        std::fs::create_dir_all(dir).unwrap();
        let cover = dir.join("cover.png");
        image::RgbImage::from_fn(300, 300, |x, y| image::Rgb([x as u8, y as u8, 90])).save(&cover).unwrap();
        let chapters = dir.join("chapters.txt");
        std::fs::write(
            &chapters,
            ";FFMETADATA1\ntitle=Song\nartist=Band\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=One\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=4000\ntitle=Two\n",
        )
        .unwrap();
        let path = dir.join("t.m4a");
        let made = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=4", "-i"])
            .arg(&cover)
            .arg("-i")
            .arg(&chapters)
            .args(["-map", "0:a", "-map", "1:v", "-map_metadata", "2", "-map_chapters", "2"])
            .args(["-c:a", "aac", "-c:v", "copy", "-disposition:v", "attached_pic"])
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            eprintln!("ffmpeg not available; skipping");
            return None;
        }
        assert!(moov_after_mdat(&path).unwrap(), "{:?}", boxes_in(&path));
        Some(path)
    }

    /// moov's chunk offset tables: each one's type and offsets.
    fn offset_tables(p: &Path) -> Vec<(String, Vec<u64>)> {
        fn walk(d: &[u8], found: &mut Vec<(String, Vec<u64>)>) {
            let mut off = 0;
            while off + 8 <= d.len() {
                let (size, hdr) = box_size(&d[off..d.len().min(off + 16)], (d.len() - off) as u64);
                let (size, hdr) = (size as usize, hdr as usize);
                let body = &d[off + hdr..off + size];
                match &d[off + 4..off + 8] {
                    b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => walk(body, found),
                    t @ (b"stco" | b"co64") => {
                        let width = if t == b"co64" { 8 } else { 4 };
                        let count = u32::from_be_bytes(body[4..8].try_into().unwrap()) as usize;
                        let offsets = (0..count)
                            .map(|k| body[8 + k * width..8 + (k + 1) * width].iter().fold(0u64, |a, b| (a << 8) | *b as u64))
                            .collect();
                        found.push((String::from_utf8_lossy(t).into_owned(), offsets));
                    }
                    _ => {}
                }
                off += size;
            }
        }
        let mut f = std::fs::File::open(p).unwrap();
        let len = f.metadata().unwrap().len();
        let moov = top_boxes(&mut f, len).unwrap().into_iter().find(|b| &b.typ == b"moov").unwrap();
        let d = std::fs::read(p).unwrap();
        let mut found = Vec::new();
        walk(&d[moov.offset as usize..(moov.offset + moov.size) as usize], &mut found);
        found
    }

    /// Needs ffmpeg on the PATH; skipped otherwise.
    #[test]
    fn moves_moov_to_the_front() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-moov-{}", std::process::id()));
        let Some(path) = moov_last_file(&dir) else { return };
        let before = content(&path);
        let size = std::fs::metadata(&path).unwrap().len();
        let tables = offset_tables(&path);

        assert!(move_moov_first(&path).unwrap());
        let order = boxes_in(&path);
        assert_eq!(&order[..2], ["ftyp", "moov"], "{order:?}");
        assert!(!moov_after_mdat(&path).unwrap());
        assert_eq!(content(&path), before, "audio, cover and chapters are unchanged");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        let types = |t: &[(String, Vec<u64>)]| t.iter().map(|(t, o)| (t.clone(), o.len())).collect::<Vec<_>>();
        assert_eq!(types(&offset_tables(&path)), types(&tables), "the tables keep their width");
        assert!(before[2].contains("title=Two") && before[2].contains("artist=Band"), "{}", before[2]);

        assert!(!move_moov_first(&path).unwrap(), "already first");
        assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains("tmp")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Needs ffmpeg on the PATH; skipped otherwise.
    #[test]
    fn widens_chunk_offsets_that_no_longer_fit() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-co64-{}", std::process::id()));
        let Some(path) = moov_last_file(&dir) else { return };
        let before = content(&path);
        let size = std::fs::metadata(&path).unwrap().len();
        let tables = offset_tables(&path);
        assert!(tables.len() >= 2 && tables.iter().all(|(t, _)| t == "stco"), "{tables:?}");

        // Where the chunks land after an ordinary move, from a copy.
        let copy = dir.join("copy.m4a");
        std::fs::copy(&path, &copy).unwrap();
        move_moov_first(&copy).unwrap();
        let moved: Vec<u64> = offset_tables(&copy).into_iter().flat_map(|(_, o)| o).collect();
        // As though 32 bits ended at the first chunk: it would still fit, the
        // rest wouldn't, and every table is widened.
        let limit = *moved.iter().min().unwrap();
        assert!(moved.iter().any(|&o| o > limit));
        assert!(rewrite_moov_within(&path, false, limit).unwrap().moved);
        assert_eq!(&boxes_in(&path)[..2], ["ftyp", "moov"]);
        let entries: u64 = tables.iter().map(|(_, o)| o.len() as u64).sum();
        // Every chunk moves 4 bytes further per entry, as moov grew by that.
        let widened: Vec<_> = offset_tables(&copy)
            .into_iter()
            .map(|(_, o)| ("co64".to_string(), o.iter().map(|x| x + 4 * entries).collect::<Vec<_>>()))
            .collect();
        assert_eq!(offset_tables(&path), widened);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size + 4 * entries);
        assert_eq!(content(&path), before, "audio, cover and chapters are unchanged");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fix_offsets(d: &[u8], relocate: &dyn Fn(u64) -> Option<u64>, widen: bool, limit: u64) -> Result<Vec<u8>, FixErr> {
        rebuild(d, &Rebuild { relocate, widen, limit, strip_purchase: false }, Level::Other, &mut 0)
    }

    #[test]
    fn moves_32_and_64_bit_chunk_offsets() {
        fn boxed(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
            b.extend_from_slice(typ);
            b.extend_from_slice(body);
            b
        }
        fn boxed64(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut b = 1u32.to_be_bytes().to_vec();
            b.extend_from_slice(typ);
            b.extend_from_slice(&((body.len() + 16) as u64).to_be_bytes());
            b.extend_from_slice(body);
            b
        }
        let num = |d: &[u8], at: usize, w: usize| d[at..at + w].iter().fold(0u64, |a, b| (a << 8) | *b as u64);
        let mut stco = vec![0, 0, 0, 0, 0, 0, 0, 2];
        stco.extend([100u32, 200].iter().flat_map(|n| n.to_be_bytes()));
        let mut co64 = vec![0, 0, 0, 0, 0, 0, 0, 1];
        co64.extend(300u64.to_be_bytes());
        let stbl = [boxed(b"stco", &stco), boxed(b"co64", &co64)].concat();
        // mdia has a 64-bit size, which it keeps.
        let moov = boxed(b"moov", &boxed(b"trak", &boxed64(b"mdia", &boxed(b"minf", &boxed(b"stbl", &stbl)))));
        let limit = u32::MAX as u64;

        let out = fix_offsets(&moov, &|x| Some(x + 1000), false, limit).unwrap();
        assert_eq!(out.len(), moov.len());
        // moov, trak headers, mdia's 16-byte one, minf, stbl, then stco's
        // header and fields.
        let stco_entries = 8 * 2 + 16 + 8 * 2 + 8 + 8;
        assert_eq!((num(&out, stco_entries, 4), num(&out, stco_entries + 4, 4)), (1100, 1200));
        // After stco's two entries, co64's header and fields.
        let co64_entries = stco_entries + 2 * 4 + 8 + 8;
        assert_eq!(num(&out, co64_entries, 8), 1300);

        let past = |x| Some(x + limit);
        assert_eq!(fix_offsets(&moov, &past, false, limit), Err(FixErr::Overflow));
        assert_eq!(fix_offsets(&moov, &|_| None, false, limit), Err(FixErr::Damaged("a chunk offset points outside the file")));

        // Widened: stco becomes co64, two entries 4 bytes longer, and each box
        // around it grows by 8.
        let out = fix_offsets(&moov, &past, true, limit).unwrap();
        assert_eq!(out.len(), moov.len() + 8);
        let sizes = [(0, 4), (8, 4), (16 + 8, 8), (32, 4), (40, 4)];
        let before: Vec<u64> = sizes.iter().map(|&(at, w)| num(&moov, at, w)).collect();
        let after: Vec<u64> = sizes.iter().map(|&(at, w)| num(&out, at, w)).collect();
        assert_eq!(after, before.iter().map(|s| s + 8).collect::<Vec<_>>());
        assert_eq!(&out[16 + 4..16 + 8], b"mdia");
        assert_eq!(num(&out, 16, 4), 1, "mdia keeps its 64-bit size");
        let stco_at = stco_entries - 16;
        assert_eq!(&out[stco_at + 4..stco_at + 8], b"co64");
        assert_eq!(num(&out, stco_at, 4), 8 + 8 + 2 * 8);
        assert_eq!((num(&out, stco_entries, 8), num(&out, stco_entries + 8, 8)), (100 + limit, 200 + limit));
        let co64_entries = stco_entries + 2 * 8 + 8 + 8;
        assert_eq!(num(&out, co64_entries, 8), 300 + limit);
        assert_eq!(out.len(), co64_entries + 8);
    }
}

