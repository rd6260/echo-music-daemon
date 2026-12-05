//! Cover art cache. Each distinct image is stored once (keyed by a hash of its bytes)
//! alongside downscaled JPEG copies, so clients never have to pull multi-megabyte
//! embedded artwork just to draw a list.

use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use image::ImageReader;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverSize {
    /// 256px, for lists and grids.
    Small,
    /// 640px, for the now-playing screen.
    Medium,
    /// The image as embedded in the file.
    Original,
}

impl CoverSize {
    pub fn parse(s: Option<&str>) -> Self {
        match s.map(str::to_ascii_lowercase).as_deref() {
            Some("small" | "thumb" | "s") => Self::Small,
            Some("original" | "full" | "orig" | "o") => Self::Original,
            _ => Self::Medium,
        }
    }

    fn max_px(self) -> Option<u32> {
        match self {
            Self::Small => Some(256),
            Self::Medium => Some(640),
            Self::Original => None,
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Self::Small => "small.jpg",
            Self::Medium => "medium.jpg",
            Self::Original => "original",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoverInfo {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub mime: String,
}

pub struct CoverStore {
    root: PathBuf,
    /// Covers known to be on disk (shared by the scanner's worker threads).
    known: Mutex<HashSet<String>>,
}

impl CoverStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root, known: Mutex::new(HashSet::new()) }
    }

    pub fn mark_known(&self, ids: impl IntoIterator<Item = String>) {
        self.known.lock().unwrap().extend(ids);
    }

    pub fn forget(&self, id: &str) {
        self.known.lock().unwrap().remove(id);
    }

    pub fn id_for(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex()[..24].to_string()
    }

    fn dir(&self, id: &str) -> PathBuf {
        self.root.join(&id[..2]).join(id)
    }

    pub fn path(&self, id: &str, size: CoverSize) -> Option<PathBuf> {
        if id.len() < 3 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        Some(self.dir(id).join(size.file_name()))
    }

    /// Stores an image. Returns `Ok(None)` when the image was already stored
    /// (the caller already has its database row) and the info when it is new.
    pub fn store(&self, bytes: &[u8]) -> Result<(String, Option<CoverInfo>)> {
        let id = Self::id_for(bytes);
        if self.known.lock().unwrap().contains(&id) {
            return Ok((id, None));
        }
        let info = self.write(&id, bytes)?;
        self.known.lock().unwrap().insert(id.clone());
        Ok((id, Some(info)))
    }

    fn write(&self, id: &str, bytes: &[u8]) -> Result<CoverInfo> {
        let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
        let mime = reader
            .format()
            .map(|f| f.to_mime_type().to_string())
            .unwrap_or_else(|| "application/octet-stream".into());
        let img = reader.decode().context("decoding cover")?;
        let (width, height) = (img.width(), img.height());

        let dir = self.dir(id);
        std::fs::create_dir_all(&dir)?;
        atomic_write(&dir.join(CoverSize::Original.file_name()), bytes)?;

        let rgb = img.to_rgb8();
        for size in [CoverSize::Medium, CoverSize::Small] {
            let max = size.max_px().unwrap();
            let resized = if width > max || height > max {
                image::DynamicImage::ImageRgb8(rgb.clone()).resize(max, max, FilterType::Lanczos3).to_rgb8()
            } else {
                rgb.clone()
            };
            let mut out = Vec::new();
            JpegEncoder::new_with_quality(&mut out, 85).encode_image(&resized)?;
            atomic_write(&dir.join(size.file_name()), &out)?;
        }
        Ok(CoverInfo { id: id.to_string(), width, height, mime })
    }

    pub fn exists(&self, id: &str) -> bool {
        self.path(id, CoverSize::Small).map(|p| p.exists()).unwrap_or(false)
    }

    pub fn remove(&self, id: &str) {
        if self.path(id, CoverSize::Small).is_some() {
            let _ = std::fs::remove_dir_all(self.dir(id));
            self.forget(id);
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// A cover image sitting next to the audio files (`cover.jpg`, `folder.png`, ...).
pub fn find_folder_cover(dir: &Path) -> Option<PathBuf> {
    const NAMES: &[&str] = &["cover", "folder", "front", "album", "albumart"];
    const EXTS: &[&str] = &["jpg", "jpeg", "png", "webp"];
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(usize, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let (Some(stem), Some(ext)) = (
            path.file_stem().and_then(|s| s.to_str()).map(str::to_ascii_lowercase),
            path.extension().and_then(|s| s.to_str()).map(str::to_ascii_lowercase),
        ) else {
            continue;
        };
        if !EXTS.contains(&ext.as_str()) {
            continue;
        }
        if let Some(rank) = NAMES.iter().position(|n| *n == stem)
            && best.as_ref().map(|(r, _)| rank < *r).unwrap_or(true) {
                best = Some((rank, path));
            }
    }
    best.map(|(_, p)| p)
}
