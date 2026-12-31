//! Single-line text on premultiplied 0xAARRGGBB buffers, with FreeType.
//!
//! Characters the chosen font lacks are looked for in other installed fonts on
//! a thread of their own, and are boxes until then. Poll
//! [`TextRenderer::fd`] and call [`TextRenderer::process`] to redraw as they
//! arrive. There is no shaping or right-to-left layout, and colour and bitmap
//! fonts are not used as fallbacks.

mod fallback;
mod fontconfig;
mod freetype;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use fallback::Fallbacks;
use freetype::{Api, Face, Glyph};

pub const DEFAULT_FAMILY: &str = "MesloLGS NF";
/// In logical pixels.
pub const DEFAULT_SIZE: f32 = 14.0;

const MAX_PX: u32 = 512;
/// The glyph cache is emptied when it grows past this.
const MAX_GLYPHS: usize = 4096;
const ELLIPSIS: char = '…';
const CACHE_MAGIC: &[u8] = b"rivvc-font-1\0";
/// How long a cached fallback or generic family is trusted, so that installing
/// a font or changing the system's preferences takes effect.
const FALLBACK_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Larger than any cache file that is written.
const MAX_CACHE_SIZE: u64 = 8 * 1024;
/// FreeType's `FT_Err_Cannot_Open_Resource`.
const CANNOT_OPEN: i32 = 1;

#[derive(Debug)]
pub enum Error {
    /// Fontconfig could not name a font.
    Lookup(&'static str),
    /// FreeType could not open the file; the number is its error code.
    Font(PathBuf, i32),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lookup(why) => f.write_str(why),
            Self::Font(path, code) => write!(
                f,
                "cannot load font {}: FreeType error {code}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for Error {}

/// Line metrics in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metrics {
    /// From the top of the line to the baseline.
    pub ascent: u32,
    pub descent: u32,
    pub height: u32,
}

/// Which part of a string survives truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    Start,
    End,
}

/// A clipped view of a premultiplied 0xAARRGGBB buffer. Colours given to it
/// have straight alpha.
pub struct Canvas<'a> {
    buf: &'a mut [u32],
    width: usize,
    height: usize,
    stride: usize,
}

impl<'a> Canvas<'a> {
    /// `stride` is in pixels. Dimensions that the buffer cannot hold are cut
    /// down to what it can.
    pub fn new(buf: &'a mut [u32], width: u32, height: u32, stride: u32) -> Self {
        let stride = stride as usize;
        let width = (width as usize).min(stride).min(buf.len());
        let rows = if width == 0 {
            0
        } else {
            (buf.len() - width) / stride + 1
        };
        Self {
            width,
            height: (height as usize).min(rows),
            stride,
            buf,
        }
    }

    pub fn width(&self) -> u32 {
        self.width as u32
    }

    pub fn height(&self) -> u32 {
        self.height as u32
    }

    /// The `count` rows from `first` as a canvas of their own.
    pub fn rows(&mut self, first: i64, count: i64) -> Canvas<'_> {
        let first = first.clamp(0, self.height as i64) as usize;
        let count = count.clamp(0, (self.height - first) as i64) as usize;
        let start = (first * self.stride).min(self.buf.len());
        Canvas {
            buf: &mut self.buf[start..],
            width: self.width,
            height: count,
            stride: self.stride,
        }
    }

    /// Composites `color` over the rectangle.
    pub fn fill(&mut self, x: i64, y: i64, w: i64, h: i64, color: u32) {
        let clip = |v: i64, max: usize| v.clamp(0, max as i64) as usize;
        let (x0, x1) = (clip(x, self.width), clip(x.saturating_add(w), self.width));
        let (y0, y1) = (clip(y, self.height), clip(y.saturating_add(h), self.height));
        let alpha = color >> 24;
        if x0 >= x1 || alpha == 0 {
            return;
        }
        let src = premultiply(color, 255);
        for row in y0..y1 {
            let out = &mut self.buf[row * self.stride..][x0..x1];
            if alpha == 255 {
                out.fill(src);
            } else {
                out.iter_mut().for_each(|p| *p = over(src, *p));
            }
        }
    }

    /// Composites a glyph, keeping to columns `left..right`.
    fn glyph(&mut self, glyph: &Glyph, x: i64, y: i64, color: u32, clip: (i64, i64)) {
        let left = clip.0.max(0).max(x);
        let right = clip.1.min(self.width as i64).min(x + glyph.width as i64);
        let top = y.max(0);
        let bottom = (y + glyph.height as i64).min(self.height as i64);
        if left >= right || top >= bottom {
            return;
        }
        let solid = premultiply(color, 255);
        let n = (right - left) as usize;
        for row in top..bottom {
            let from = (row - y) as usize * glyph.width + (left - x) as usize;
            let out = &mut self.buf[row as usize * self.stride + left as usize..][..n];
            for (p, &cov) in out.iter_mut().zip(&glyph.coverage[from..][..n]) {
                match cov {
                    0 => {}
                    255 if color >> 24 == 255 => *p = solid,
                    _ => *p = over(premultiply(color, cov.into()), *p),
                }
            }
        }
    }
}

/// `a * b / 255`, rounded.
fn mul(a: u32, b: u32) -> u32 {
    let t = a * b + 128;
    (t + (t >> 8)) >> 8
}

/// The straight-alpha `color` at `coverage` of 255, premultiplied.
fn premultiply(color: u32, coverage: u32) -> u32 {
    let a = mul(color >> 24, coverage);
    let channel = |shift: u32| mul((color >> shift) & 0xff, a) << shift;
    a << 24 | channel(16) | channel(8) | channel(0)
}

/// Porter-Duff "over" of premultiplied pixels.
fn over(src: u32, dst: u32) -> u32 {
    let keep = 255 - (src >> 24);
    let channel =
        |shift: u32| (((src >> shift) & 0xff) + mul((dst >> shift) & 0xff, keep)).min(255) << shift;
    channel(24) | channel(16) | channel(8) | channel(0)
}

/// What is drawn for a character: nothing that controls layout gets through.
fn visible(c: char) -> char {
    match c {
        c if c.is_control() => '?',
        // Line separators and bidirectional controls.
        '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '?',
        c => c,
    }
}

/// One font at one logical size, and its rendered glyphs.
pub struct TextRenderer {
    face: Face,
    size: f32,
    /// The size the face is set to, or zero.
    current: u32,
    glyphs: HashMap<(char, u32), Glyph>,
    metrics: HashMap<u32, Metrics>,
    /// The requested family was not found.
    fallback: bool,
    /// Fonts for the characters this one lacks.
    others: Fallbacks,
}

impl TextRenderer {
    /// `family` is a family name or the path of a font file, absolute or
    /// starting with `~/`; `size` is in logical pixels.
    pub fn new(family: &str, size: f32) -> Result<Self, Error> {
        Self::with_cache_dir(family, size, default_cache_dir().as_deref())
    }

    /// [`TextRenderer::new`] remembering looked-up fonts in `cache_dir`.
    pub fn with_cache_dir(
        family: &str,
        size: f32,
        cache_dir: Option<&Path>,
    ) -> Result<Self, Error> {
        if let Some(path) = font_path(family, std::env::var_os("HOME"))? {
            return Self::from_file(&path, 0, size);
        }
        let cache = cache_dir.map(|dir| (dir, cache_file(dir, family)));
        if let Some((_, file)) = &cache
            && let Some((path, index, fallback)) = read_cache(file, family)
            && let Ok(mut renderer) = Self::from_file(&path, index, size)
        {
            renderer.fallback = fallback;
            return Ok(renderer);
        }
        let found = fontconfig::find(family).map_err(Error::Lookup)?;
        let mut renderer = Self::from_file(&found.path, found.index, size)?;
        renderer.fallback = found.fallback;
        if let Some((dir, file)) = &cache {
            // The cache only saves time, so failing to write it is no error.
            let _ = write_cache(dir, file, family, &found);
        }
        Ok(renderer)
    }

    pub fn from_file(path: &Path, index: i32, size: f32) -> Result<Self, Error> {
        let fail = |code| Error::Font(path.to_owned(), code);
        // FreeType would wait forever for the other end of a FIFO.
        if !path.is_file() {
            return Err(fail(CANNOT_OPEN));
        }
        let api = Api::get().map_err(Error::Lookup)?;
        let face = Face::open(api, path, index).map_err(fail)?;
        let size = if size.is_finite() && size > 0.0 {
            size
        } else {
            DEFAULT_SIZE
        };
        let mut renderer = Self {
            face,
            size,
            current: 0,
            glyphs: HashMap::new(),
            metrics: HashMap::new(),
            fallback: false,
            others: Fallbacks::default(),
        };
        // Reports a face without usable sizes now rather than drawing nothing.
        let px = renderer.px(1.0);
        renderer.face.set_size(px).map_err(fail)?;
        renderer.current = px;
        Ok(renderer)
    }

    /// Whether the requested family was not found and another font is used.
    pub fn is_fallback(&self) -> bool {
        self.fallback
    }

    /// Readable when a lookup of missing characters has finished, after which
    /// [`TextRenderer::process`] should be called. `None` until a character is
    /// first missing, so ask again each time the poll set is built.
    pub fn fd(&self) -> Option<RawFd> {
        self.others.fd()
    }

    /// Takes in finished lookups without blocking. True if text looks different
    /// than at the previous call, and should be redrawn.
    pub fn process(&mut self) -> bool {
        self.others.acknowledge();
        self.take_in();
        self.others.take_changed()
    }

    /// Only between strings, so that what was measured is what gets drawn.
    fn take_in(&mut self) {
        if self.others.receive() {
            let others = &self.others;
            // Forget the boxes of characters that now have a font.
            self.glyphs
                .retain(|&(c, _), g| g.face != 0 || others.slot(c).is_none());
        }
    }

    /// The pixel size on a display of this scale.
    pub fn px(&self, scale: f64) -> u32 {
        device_px(self.size, scale)
    }

    /// Renders ASCII at the common scales ahead of time. A face's first glyph
    /// is by far the slowest, whatever its size.
    pub fn prewarm(&mut self) {
        for scale in [1.0, 2.0] {
            let px = self.px(scale);
            self.metrics(px);
            for c in (' '..='~').chain([ELLIPSIS]) {
                self.load(c, px);
            }
        }
    }

    fn set_px(&mut self, px: u32) -> bool {
        if self.current != px {
            self.current = if self.face.set_size(px).is_ok() {
                px
            } else {
                0
            };
        }
        self.current == px
    }

    /// The chosen font's line metrics, which fallback glyphs share. Also takes
    /// in finished lookups, as every redraw starts here.
    pub fn metrics(&mut self, px: u32) -> Metrics {
        self.take_in();
        let px = px.clamp(1, MAX_PX);
        if let Some(&m) = self.metrics.get(&px) {
            return m;
        }
        let info = self.set_px(px).then(|| self.face.size_info()).flatten();
        let ceil = |v: i64| (v.clamp(0, 1 << 20) as u32).div_ceil(64);
        let m = match info {
            Some(i) if i.ascender > 0 => {
                let (ascent, descent) = (ceil(i.ascender), ceil(-i.descender));
                Metrics {
                    ascent,
                    descent,
                    height: ceil(i.height).max(ascent + descent),
                }
            }
            _ => Metrics {
                ascent: px,
                descent: px.div_ceil(4),
                height: px + px.div_ceil(4),
            },
        };
        self.metrics.insert(px, m);
        m
    }

    /// Makes sure the glyph is cached.
    fn load(&mut self, c: char, px: u32) {
        if self.glyphs.contains_key(&(c, px)) {
            return;
        }
        let mut glyph = None;
        if let Some(slot) = self.others.slot(c) {
            glyph = self.others.render(slot, c, px);
            if glyph.is_none() {
                self.others.give_up(c);
            }
        }
        // The chosen font's, which is a box if it lacks the character.
        let glyph = glyph.or_else(|| self.set_px(px).then(|| self.face.render(c)).flatten());
        if self.glyphs.len() >= MAX_GLYPHS {
            self.glyphs.clear();
        }
        let glyph = glyph.unwrap_or(Glyph {
            face: 0,
            index: 0,
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            advance: 0,
            coverage: Vec::new(),
        });
        self.glyphs.insert((c, px), glyph);
    }

    /// The kerning and the advance of `c` after the glyph `prev`, in 1/64
    /// pixel, and the glyph's face and index.
    fn step(&mut self, prev: Option<(u8, u32)>, c: char, px: u32) -> (i64, i64, (u8, u32)) {
        self.load(c, px);
        // Missing from the chosen font, unless already known to be elsewhere.
        if self
            .glyphs
            .get(&(c, px))
            .is_some_and(|g| g.face == 0 && g.index == 0)
            && self.others.want(c)
        {
            self.glyphs.remove(&(c, px));
            self.load(c, px);
        }
        let (face, index, advance) = self
            .glyphs
            .get(&(c, px))
            .map_or((0, 0, 0), |g| (g.face, g.index, g.advance));
        let kern = match prev {
            Some((other, prev)) if other == face => match face {
                0 if self.set_px(px) => self.face.kerning(prev, index),
                0 => 0,
                slot => self.others.kerning(slot, prev, index, px),
            },
            _ => 0,
        };
        (kern.into(), advance.into(), (face, index))
    }

    /// The width of `text` in pixels.
    pub fn measure(&mut self, text: &str, px: u32) -> u32 {
        let px = px.clamp(1, MAX_PX);
        let (mut pen, mut prev) = (0i64, None);
        for c in text.chars() {
            let (kern, advance, glyph) = self.step(prev, visible(c), px);
            pen += kern + advance;
            prev = Some(glyph);
        }
        self.others.send();
        pixels(pen)
    }

    /// `text` cut down with an ellipsis to at most `max` pixels, keeping its
    /// start or its end. Empty if not even the ellipsis fits.
    pub fn truncate(&mut self, text: &str, px: u32, max: u32, keep: Keep) -> String {
        let px = px.clamp(1, MAX_PX);
        if self.measure(text, px) <= max {
            return text.to_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        // Binary search for how many characters fit next to the ellipsis.
        let (mut low, mut high) = (0, chars.len());
        let mut candidate = String::new();
        let build = |out: &mut String, chars: &[char], n: usize| {
            out.clear();
            match keep {
                Keep::Start => {
                    out.extend(&chars[..n]);
                    out.push(ELLIPSIS);
                }
                Keep::End => {
                    out.push(ELLIPSIS);
                    out.extend(&chars[chars.len() - n..]);
                }
            }
        };
        while low < high {
            let mid = (low + high).div_ceil(2);
            build(&mut candidate, &chars, mid);
            if self.measure(&candidate, px) <= max {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        build(&mut candidate, &chars, low);
        if self.measure(&candidate, px) > max {
            candidate.clear();
        }
        candidate
    }

    /// Draws `text` with its pen starting at `x` on `baseline`, touching only
    /// columns in `clip` (left, right).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        canvas: &mut Canvas<'_>,
        x: i64,
        baseline: i64,
        text: &str,
        px: u32,
        color: u32,
        clip: (i64, i64),
    ) {
        let px = px.clamp(1, MAX_PX);
        let (mut pen, mut prev) = (0i64, None);
        for c in text.chars() {
            let c = visible(c);
            // Glyphs may reach a little left of the pen.
            if x.saturating_add(pen >> 6) >= clip.1.min(canvas.width as i64) + i64::from(px) {
                break;
            }
            let (kern, advance, glyph) = self.step(prev, c, px);
            pen += kern;
            if let Some(g) = self.glyphs.get(&(c, px)) {
                let gx = x.saturating_add((pen + 32) >> 6) + i64::from(g.left);
                canvas.glyph(g, gx, baseline - i64::from(g.top), color, clip);
            }
            pen += advance;
            prev = Some(glyph);
        }
        self.others.send();
    }
}

/// The pixel size of a logical `size` on a display of this scale.
pub(crate) fn device_px(size: f32, scale: f64) -> u32 {
    let px = (f64::from(size) * scale).round();
    // A NaN scale ends up as 1 too.
    (px as u32).clamp(1, MAX_PX)
}

/// Rounds a pen position in 1/64 pixel up to whole pixels.
fn pixels(pen: i64) -> u32 {
    u32::try_from((pen.max(0) + 63) >> 6).unwrap_or(u32::MAX)
}

/// The file that `family` names, or `None` if it is a family name.
fn font_path(family: &str, home: Option<OsString>) -> Result<Option<PathBuf>, Error> {
    if let Some(rest) = family.strip_prefix("~/") {
        let home = home
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or(Error::Lookup("cannot expand ~ in the font path: no HOME"))?;
        // Not `join`, which an extra slash would turn into replacing `home`.
        return Ok(Some(home.join(rest.trim_start_matches('/'))));
    }
    if Path::new(family).is_absolute() {
        Ok(Some(family.into()))
    } else if family.contains('/') {
        Err(Error::Lookup(
            "a font path must be absolute or start with ~/",
        ))
    } else {
        Ok(None)
    }
}

fn default_cache_dir() -> Option<PathBuf> {
    // The XDG specification says to ignore relative paths.
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
        .map(|dir| dir.join("rivvc"))
}

fn cache_file(dir: &Path, family: &str) -> PathBuf {
    // FNV-1a. The file holds the family too, so a collision only misses.
    let hash = family.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    dir.join(format!("font-{hash:016x}"))
}

/// The font path, face index and fallback flag recorded for `family`, if still
/// usable.
///
/// The format is the magic, a fallback byte, the index, the family's length
/// and bytes, then the path's length and bytes; numbers are little-endian u32.
fn read_cache(file: &Path, family: &str) -> Option<(PathBuf, i32, bool)> {
    // O_NONBLOCK keeps open() from waiting for the other end of a FIFO.
    let handle = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(file)
        .ok()?;
    let info = handle.metadata().ok()?;
    if !info.is_file() {
        return None;
    }
    let mut data = Vec::new();
    handle.take(MAX_CACHE_SIZE).read_to_end(&mut data).ok()?;
    let rest = data.strip_prefix(CACHE_MAGIC)?;
    let (&fallback, rest) = rest.split_first()?;
    let (index, rest) = rest.split_first_chunk::<4>()?;
    let (len, rest) = rest.split_first_chunk::<4>()?;
    let (name, rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    let (len, path) = rest.split_first_chunk::<4>()?;
    if name != family.as_bytes() || path.len() != u32::from_le_bytes(*len) as usize {
        return None;
    }
    if fallback != 0 || fontconfig::is_generic(family) {
        let written = info.modified().ok()?;
        let age = SystemTime::now().duration_since(written).ok()?;
        if age > FALLBACK_TTL {
            return None;
        }
    }
    let path = PathBuf::from(OsStr::from_bytes(path));
    (path.is_absolute() && path.is_file()).then_some((
        path,
        i32::from_le_bytes(*index),
        fallback != 0,
    ))
}

fn write_cache(
    dir: &Path,
    file: &Path,
    family: &str,
    found: &fontconfig::Match,
) -> std::io::Result<()> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let path = found.path.as_os_str().as_bytes();
    let mut data = CACHE_MAGIC.to_vec();
    data.push(found.fallback.into());
    data.extend(found.index.to_le_bytes());
    data.extend((family.len() as u32).to_le_bytes());
    data.extend(family.as_bytes());
    data.extend((path.len() as u32).to_le_bytes());
    data.extend(path);
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(
        ".font-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&temp)
        .and_then(|mut f| f.write_all(&data))
        .and_then(|()| fs::rename(&temp, file));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
pub(crate) mod tests;
