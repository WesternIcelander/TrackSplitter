//! Scale artwork down to a maximum size before it's embedded.
//!
//! Scaled copies are kept in `<cache>/scaled/<checksum>-<max>.jpg`, so each
//! cover is scaled once, and the full-size original is never modified.

use crate::cache::{checksum, write_atomic};
use image::{codecs::jpeg::JpegEncoder, imageops::FilterType, ImageReader};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const JPEG_QUALITY: u8 = 90;

pub struct Scaler {
    dir: PathBuf,
    max: u32,
    done: HashMap<PathBuf, PathBuf>,
}

impl Scaler {
    /// `max` is the longest side in pixels; 0 disables scaling.
    pub fn new(cache_dir: &Path, max: u32) -> Self {
        Scaler { dir: cache_dir.join("scaled"), max, done: HashMap::new() }
    }

    /// Return artwork no larger than the limit: `src` itself when it already
    /// fits, otherwise a scaled copy. With `create` false (dry run), returns the
    /// path the copy would have without writing it.
    pub fn fit(&mut self, src: &Path, create: bool) -> Result<PathBuf, String> {
        if self.max == 0 {
            return Ok(src.to_path_buf());
        }
        if let Some(p) = self.done.get(src) {
            return Ok(p.clone());
        }
        let err = |e: &dyn std::fmt::Display| format!("cannot read {}: {e}", src.display());
        let (w, h) = ImageReader::open(src)
            .map_err(|e| err(&e))?
            .with_guessed_format()
            .map_err(|e| err(&e))?
            .into_dimensions()
            .map_err(|e| err(&e))?;
        if w.max(h) <= self.max {
            self.done.insert(src.to_path_buf(), src.to_path_buf());
            return Ok(src.to_path_buf());
        }

        let bytes = std::fs::read(src).map_err(|e| err(&e))?;
        let out = self.dir.join(format!("{}-{}.jpg", checksum(&bytes), self.max));
        if create && !out.is_file() {
            let img = image::load_from_memory(&bytes).map_err(|e| err(&e))?;
            let rgb = img.resize(self.max, self.max, FilterType::Lanczos3).to_rgb8();
            let mut jpeg = Vec::new();
            JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
                .encode_image(&rgb)
                .map_err(|e| format!("cannot encode scaled artwork: {e}"))?;
            write_atomic(&out, &jpeg)?;
        }
        self.done.insert(src.to_path_buf(), out.clone());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, RgbImage};

    #[test]
    fn scales_only_large_images() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-scale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.png");
        let small = dir.join("small.png");
        RgbImage::new(400, 200).save(&big).unwrap();
        RgbImage::new(100, 100).save(&small).unwrap();

        let mut s = Scaler::new(&dir, 150);
        assert_eq!(s.fit(&small, true).unwrap(), small);
        let out = s.fit(&big, true).unwrap();
        assert_ne!(out, big);
        assert_eq!(image::open(&out).unwrap().dimensions(), (150, 75));
        assert_eq!(image::open(&big).unwrap().dimensions(), (400, 200), "original untouched");

        let mut off = Scaler::new(&dir, 0);
        assert_eq!(off.fit(&big, true).unwrap(), big);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
