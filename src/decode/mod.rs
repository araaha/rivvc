//! Decoding of untrusted image files into premultiplied ARGB.
//!
//! A crafted SVG can take any amount of time and memory to render (see
//! `svg.rs`), so only [`decode_opened_bytes`] and [`decode_opened_file`] render
//! one, for a file the user has asked to see. All else that decodes by itself,
//! ahead of time or for thumbnails, must use the other functions, which refuse.

pub mod anim;
mod avif;
mod dl;
mod exif;
mod gif;
mod gzip;
mod jpeg;
mod jxl;
mod png;
mod sniff;
mod svg;
mod threads;
mod webp;

use std::alloc::{Layout, alloc_zeroed};
use std::fmt;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub use sniff::{Format, sniff};
pub use svg::{SvgCanceller, SvgDocument};

/// Largest decoded image (800 MB of pixels).
pub const MAX_PIXELS: usize = 200_000_000;
/// Largest input file.
pub const MAX_FILE_SIZE: u64 = 512 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// Premultiplied 0xAARRGGBB, row by row; the stride is `width`.
    pub pixels: Vec<u32>,
    /// Every pixel has alpha 0xFF.
    pub opaque: bool,
}

#[derive(Debug)]
pub enum DecodeError {
    Io(io::Error),
    NotRegularFile,
    UnknownFormat,
    TooLarge,
    OutOfMemory,
    Corrupt(Format, String),
    Unsupported(Format, &'static str),
    /// The library for this format is missing or unusable.
    Unavailable(Format, String),
    /// Only rendered when the user opens the file; see the module documentation.
    OnDemand(Format),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot read file: {e}"),
            Self::NotRegularFile => f.write_str("not a regular file"),
            Self::UnknownFormat => f.write_str("unrecognised image format"),
            Self::TooLarge => f.write_str("image is too large"),
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::Corrupt(format, why) => write!(f, "invalid {format} image: {why}"),
            Self::Unsupported(format, what) => write!(f, "unsupported {format} image: {what}"),
            Self::Unavailable(format, why) => {
                write!(f, "{format} is not supported on this system: {why}")
            }
            Self::OnDemand(format) => write!(f, "{format} images are only rendered when opened"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<io::Error> for DecodeError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::OutOfMemory => Self::OutOfMemory,
            _ => Self::Io(e),
        }
    }
}

/// Whether the content is SVG or SVGZ, which [`decode_bytes`] refuses.
pub fn is_svg(data: &[u8]) -> bool {
    sniff(data) == Some(Format::Svg)
}

/// [`is_svg`] for a file, reading only as much of its start as it takes.
pub fn is_svg_file(path: &Path) -> Result<bool, DecodeError> {
    let (mut file, _) = open_file(path)?;
    let mut start = Vec::new();
    let scan = sniff::SVG_SCAN as u64;
    (&mut file).take(scan).read_to_end(&mut start)?;
    let svg = is_svg(&start);
    // A long gzip header can leave the document itself beyond the scan.
    if !svg && start.len() == sniff::SVG_SCAN && start.starts_with(b"\x1f\x8b") {
        file.take(MAX_FILE_SIZE).read_to_end(&mut start)?;
        return Ok(is_svg(&start));
    }
    Ok(svg)
}

/// The format of a file, by its content, reading little of it if possible.
pub fn format_of(path: &Path) -> Result<Option<Format>, DecodeError> {
    let (file, _) = open_file(path)?;
    let mut head = Vec::new();
    file.take(64).read_to_end(&mut head)?;
    match sniff(&head) {
        Some(format) if !head.starts_with(b"\x1f\x8b") => Ok(Some(format)),
        _ => Ok(is_svg_file(path)?.then_some(Format::Svg)),
    }
}

/// How much of a file `may_animate` wants to see.
pub const HEAD: usize = 256;

/// Whether it is worth opening a file as an animation, by its first [`HEAD`]
/// bytes.
pub fn may_animate(head: &[u8]) -> bool {
    match sniff(head) {
        Some(Format::Gif | Format::Jxl) => true,
        // A flag of the extended header.
        Some(Format::Webp) => {
            head.get(12..16) == Some(b"VP8X") && head.get(20).is_some_and(|f| f & 2 != 0)
        }
        Some(Format::Avif) => {
            let size = head
                .first_chunk()
                .map_or(0, |s| u32::from_be_bytes(*s) as usize);
            let brands = &head[8..size.clamp(8, head.len())];
            brands.chunks(4).any(|b| b == b"avis")
        }
        _ => false,
    }
}

/// Reads and decodes a file the user has asked to see, SVG included.
pub fn decode_opened_file(path: &Path) -> Result<Image, DecodeError> {
    decode_opened_bytes(&read_file(path)?)
}

/// [`decode_bytes`] for an image the user has asked to see: also renders SVG.
pub fn decode_opened_bytes(data: &[u8]) -> Result<Image, DecodeError> {
    if is_svg(data) {
        svg::decode(data)
    } else {
        decode_bytes(data)
    }
}

/// Reads and decodes a file. The format is detected from the content. SVG is
/// refused with [`DecodeError::OnDemand`].
pub fn decode_file(path: &Path) -> Result<Image, DecodeError> {
    decode_bytes(&read_file(path)?)
}

/// What the headers of a file say about decoding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    /// Roughly the most memory that decoding takes, the image included and the
    /// file not. For AVIF and JPEG XL it is mostly the library's own.
    pub peak_bytes: u64,
}

/// Reads the headers alone: no pixels are decoded or allocated. Width and
/// height are as stored, so EXIF orientation, or the rotation and cropping of
/// AVIF, may change them; those of JPEG XL are upright already. `None` if
/// decoding would fail for want of a usable size, and for SVG.
pub fn probe(data: &[u8]) -> Option<Probe> {
    let format = sniff(data)?;
    let rgba = |size: Result<(u32, u32), DecodeError>| size.map(|(w, h)| (w, h, 4));
    let (width, height, per_pixel) = match format {
        Format::Png => rgba(png::dimensions(data)),
        Format::Jpeg => rgba(jpeg::dimensions(data)),
        Format::Gif => rgba(gif::dimensions(data)),
        Format::Webp => rgba(webp::dimensions(data)),
        Format::Avif => avif::probe(data),
        Format::Jxl => jxl::probe(data),
        Format::Svg => return None,
    }
    .ok()?;
    let pixels = pixel_count(format, width, height).ok()?;
    Some(Probe {
        width,
        height,
        peak_bytes: (pixels as u64).saturating_mul(per_pixel),
    })
}

/// The size from [`probe`].
pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    probe(data).map(|p| (p.width, p.height))
}

/// Decodes an image held in memory. AVIF and JPEG XL use threads: all cores
/// for one image, and a part of them each when several are decoded at once. SVG
/// is refused with [`DecodeError::OnDemand`].
pub fn decode_bytes(data: &[u8]) -> Result<Image, DecodeError> {
    decode_with(data, true)
}

fn decode_with(data: &[u8], parallel: bool) -> Result<Image, DecodeError> {
    match sniff(data).ok_or(DecodeError::UnknownFormat)? {
        Format::Png => png::decode(data),
        Format::Jpeg => jpeg::decode(data, None),
        Format::Gif => gif::decode(data),
        Format::Webp => webp::decode(data),
        Format::Svg => Err(DecodeError::OnDemand(Format::Svg)),
        Format::Avif => avif::decode(data, parallel),
        Format::Jxl => jxl::decode(data, parallel),
    }
}

/// [`decode_bytes`] for thumbnails: a JPEG is decoded at the smallest scale
/// whose longer side is still at least `min_long_side`, and no threads are
/// started, as many of these run at once.
pub fn decode_bytes_thumb(data: &[u8], min_long_side: u32) -> Result<Image, DecodeError> {
    match sniff(data) {
        Some(Format::Jpeg) => jpeg::decode(data, Some(min_long_side)),
        _ => decode_with(data, false),
    }
}

/// Opens a regular file.
fn open_file(path: &Path) -> Result<(File, Metadata), DecodeError> {
    // O_NONBLOCK keeps open() from waiting for the other end of a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(DecodeError::NotRegularFile);
    }
    Ok((file, meta))
}

pub fn read_file(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let (file, meta) = open_file(path)?;
    if meta.len() > MAX_FILE_SIZE {
        return Err(DecodeError::TooLarge);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(meta.len() as usize + 1)
        .map_err(|_| DecodeError::OutOfMemory)?;
    // The file may grow while we read it.
    file.take(MAX_FILE_SIZE + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_FILE_SIZE {
        return Err(DecodeError::TooLarge);
    }
    Ok(data)
}

/// Validates dimensions and returns the pixel count.
fn pixel_count(format: Format, width: u32, height: u32) -> Result<usize, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::Corrupt(format, "zero size".into()));
    }
    (width as usize)
        .checked_mul(height as usize)
        .filter(|&n| n <= MAX_PIXELS)
        .ok_or(DecodeError::TooLarge)
}

/// A fallible `vec![0; len]`; large blocks come back as untouched zero pages.
fn zeroed(len: usize) -> Result<Vec<u32>, DecodeError> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let layout = Layout::array::<u32>(len).map_err(|_| DecodeError::TooLarge)?;
    // SAFETY: the layout has a non-zero size.
    let ptr = unsafe { alloc_zeroed(layout) }.cast::<u32>();
    if ptr.is_null() {
        return Err(DecodeError::OutOfMemory);
    }
    // SAFETY: allocated by the global allocator with the layout of [u32; len],
    // and all-zero bytes are valid u32 values.
    Ok(unsafe { Vec::from_raw_parts(ptr, len, len) })
}

/// Premultiplies straight-alpha pixels in place; returns whether all are opaque.
fn premultiply(pixels: &mut [u32]) -> bool {
    let mut all = 0xff;
    for p in pixels {
        let a = *p >> 24;
        all &= a;
        if a != 0xff {
            let mul = |shift: u32| {
                let t = ((*p >> shift) & 0xff) * a + 128;
                ((t + (t >> 8)) >> 8) << shift
            };
            *p = a << 24 | mul(16) | mul(8) | mul(0);
        }
    }
    all == 0xff
}

/// Limits the colour channels of pixels that a file claims to be premultiplied
/// to their alpha, which the renderer relies on.
fn clamp_to_alpha(pixels: &mut [u32]) {
    for p in pixels {
        let a = *p >> 24;
        if a != 0xff {
            let min = |shift: u32| ((*p >> shift) & 0xff).min(a) << shift;
            *p = a << 24 | min(16) | min(8) | min(0);
        }
    }
}

fn is_opaque(pixels: &[u32]) -> bool {
    pixels.iter().fold(u32::MAX, |a, &p| a & p) >> 24 == 0xff
}

#[cfg(test)]
mod system_tests;
#[cfg(test)]
mod tests;
