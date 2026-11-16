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
}
