//! Thumbnails: disk cache, memory cache and scheduler.

mod cache;
mod jpeg;
mod sched;

use std::ffi::OsString;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::decode::Image;
use crate::render;

pub use cache::DiskCache;
pub use sched::{Background, Batch, Config, Direction, Item, Scheduler, View};

/// The longer side of a thumbnail.
pub const THUMB_SIZE: u32 = 320;
pub const DEFAULT_CACHE_LIMIT_MB: u64 = 512;
pub const DEFAULT_MEMORY_LIMIT_MB: u64 = 256;

/// Identifies the contents of a file: the cache key. Renaming a file or moving
/// it within its filesystem keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub dev: u64,
    pub ino: u64,
    pub mtime_ns: i64,
    pub size: u64,
}

impl Stamp {
    /// Follows symlinks.
    pub fn of(path: &Path) -> io::Result<Self> {
        Ok(Self::from_metadata(&std::fs::metadata(path)?))
    }

    pub fn from_metadata(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime_ns: meta
                .mtime()
                .wrapping_mul(1_000_000_000)
                .wrapping_add(meta.mtime_nsec()),
            size: meta.len(),
        }
    }
}

/// `$XDG_CACHE_HOME/rivvc`, else `~/.cache/rivvc`.
pub fn default_dir() -> Option<PathBuf> {
    cache_dir(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
}

fn cache_dir(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    // The specification says to ignore relative paths.
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute(xdg).or_else(|| Some(absolute(home)?.join(".cache")))?;
    Some(base.join("rivvc"))
}

/// Shrinks `img` to fit [`THUMB_SIZE`]; smaller images are copied as they are.
pub fn thumbnail(img: &Image) -> Image {
    if img.width.max(img.height) <= THUMB_SIZE {
        return img.clone();
    }
    let fit = render::fit_rect(img.width, img.height, THUMB_SIZE, THUMB_SIZE);
    render::downscale(img, fit.width, fit.height)
}

#[cfg(test)]
mod tests;
