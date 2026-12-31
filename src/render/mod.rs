//! Draws a view of an image into a buffer. `Renderer` is the seam for a GPU
//! path.

mod levels;
mod scale;
mod source;

use std::ops::Range;

pub use levels::shrink_levels;
use scale::{Scaler, Simd};
use source::Source;

use crate::decode::Image;
use crate::par;
use crate::view::{Orientation, Placement};

/// Below this many pixels of work, waking threads is not worth it.
const PARALLEL_PIXELS: usize = 1 << 16;
/// Rows gathered at once from a rotated or mirrored source.
const GATHER_ROWS: usize = 16;
/// Larger sources are not drawn; far above what the decoder accepts.
const MAX_SIDE: u32 = 1 << 28;

/// Where the image goes inside the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The largest centred rectangle of the source's aspect ratio. All sizes must
/// be non-zero.
pub fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Rect {
    let (sw, sh) = (u64::from(src_w), u64::from(src_h));
    let (dw, dh) = (u64::from(dst_w), u64::from(dst_h));
    // Rounded division, never collapsing to nothing.
    let div = |a: u64, b: u64, max: u64| ((a + b / 2) / b).clamp(1, max) as u32;
    let (width, height) = if sw * dh >= sh * dw {
        (dst_w, div(sh * dw, sw, dh))
    } else {
        (div(sw * dh, sh, dw), dst_h)
    };
    Rect {
        x: (dst_w - width) / 2,
        y: (dst_h - height) / 2,
        width,
        height,
    }
}

/// Spawns the render threads ahead of the first frame. Optional: rendering
/// does it on demand.
pub fn warm_up() {
    par::warm_up();
}

/// What is behind an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backdrop {
    /// Around it, and what its transparent parts show.
    pub color: u32,
    /// They show squares of this many pixels instead.
    pub checker: Option<u32>,
}

/// The two greys of the squares.
const CHECKER: [u32; 2] = [0xff66_6666, 0xff99_9999];

impl From<u32> for Backdrop {
    fn from(color: u32) -> Self {
        Self {
            color,
            checker: None,
        }
    }
}

impl Backdrop {
    /// Puts premultiplied pixels, which start at (`x`, `y`) of the output,
    /// over it.
    fn behind(self, row: &mut [u32], x: usize, y: usize) {
        let Some(side) = self.checker.map(|s| s.max(1) as usize) else {
            return scale::composite(row, self.color);
        };
        let mut rest = row;
        let mut x = x;
        while !rest.is_empty() {
            let run = (side - x % side).min(rest.len());
            let (cell, after) = rest.split_at_mut(run);
            scale::composite(cell, CHECKER[(x / side + y / side) % 2]);
            rest = after;
            x += run;
        }
    }
}

pub trait Renderer {
    /// Draws `img` as `place` says into `dst` (`dst_w` * `dst_h` pixels,
    /// stride `dst_w`), composited over `bg`. The output is opaque. `levels`
    /// is empty or what [`shrink_levels`] returned for `img`.
    ///
    /// Panics if `dst` or `img.pixels` is shorter than its dimensions say.
    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        img: &Image,
        levels: &[Image],
        place: &Placement,
        dst: &mut [u32],
        dst_w: u32,
        dst_h: u32,
        bg: Backdrop,
    );

    /// [`Renderer::render`] with the image scaled to fit and centred.
    fn render_fit(&mut self, img: &Image, dst: &mut [u32], dst_w: u32, dst_h: u32, bg: u32) {
        self.render(
            img,
            &[],
            &fitted(img, dst_w, dst_h),
            dst,
            dst_w,
            dst_h,
            bg.into(),
        );
    }
}

#[derive(Default)]
pub struct CpuRenderer;

impl Renderer for CpuRenderer {
    fn render(
        &mut self,
        img: &Image,
        levels: &[Image],
        place: &Placement,
        dst: &mut [u32],
        dst_w: u32,
        dst_h: u32,
        bg: Backdrop,
    ) {
        render(img, levels, place, dst, (dst_w, dst_h), bg, Simd::detect());
    }
}

/// [`Renderer::render_fit`] on the CPU.
pub fn render_fit(img: &Image, dst: &mut [u32], dst_w: u32, dst_h: u32, bg: u32) {
    CpuRenderer.render_fit(img, dst, dst_w, dst_h, bg);
}

fn fitted(img: &Image, dst_w: u32, dst_h: u32) -> Placement {
    let rect = if img.width == 0 || img.height == 0 || dst_w == 0 || dst_h == 0 {
        Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    } else {
        fit_rect(img.width, img.height, dst_w, dst_h)
    };
    Placement {
        x: rect.x.into(),
        y: rect.y.into(),
        width: rect.width.into(),
        height: rect.height.into(),
        orientation: Orientation::default(),
        antialias: true,
    }
}

/// The smallest of the image and its levels that is still at least as large as
/// what is drawn. Nearest neighbour sampling takes the image itself.
fn pick<'a>(img: &'a Image, levels: &'a [Image], place: &Placement) -> &'a Image {
    if !place.antialias {
        return img;
    }
    let (w, h) = if place.orientation.transpose {
        (place.height, place.width)
    } else {
        (place.width, place.height)
    };
    levels
        .iter()
        .rfind(|l| {
            u64::from(l.width) >= w
                && u64::from(l.height) >= h
                && l.pixels.len() as u64 >= u64::from(l.width) * u64::from(l.height)
        })
        .unwrap_or(img)
}

/// The part of `0..dst` covered by `size` pixels placed at `at`.
fn visible(at: i64, size: u64, dst: u32) -> Range<usize> {
    let end = at.saturating_add_unsigned(size);
    let dst = i64::from(dst);
    at.clamp(0, dst) as usize..end.clamp(0, dst) as usize
}

enum Sampling {
    /// One source pixel per output pixel, from this corner of the source.
    Copy {
        x: usize,
        y: usize,
    },
    /// Source column offsets; the source rows are computed per output row.
    Nearest(Vec<isize>),
    Filter(Scaler),
}

/// The source pixel under the centre of output pixel `i` of `dst`.
fn nearest(i: u64, src: usize, dst: u64) -> usize {
    (((2 * i + 1) * src as u64) / (2 * dst)) as usize
}

fn render(
    img: &Image,
    levels: &[Image],
    place: &Placement,
    dst: &mut [u32],
    (dst_w, dst_h): (u32, u32),
    backdrop: Backdrop,
    simd: Simd,
) {
    let bg = backdrop.color | 0xff00_0000;
    let backdrop = Backdrop {
        color: bg,
        ..backdrop
    };
    let len = dst_w as usize * dst_h as usize;
    let dst = &mut dst[..len];
    if len == 0 {
        return;
    }
    assert!(img.pixels.len() as u64 >= u64::from(img.width) * u64::from(img.height));
    let columns = visible(place.x, place.width, dst_w);
    let lines = visible(place.y, place.height, dst_h);
    let drawn = |side: u32| (1..=MAX_SIDE).contains(&side);
    if columns.is_empty() || lines.is_empty() || !drawn(img.width) || !drawn(img.height) {
        dst.fill(bg);
        return;
    }
    let img = pick(img, levels, place);
    let source = Source::new(
        &img.pixels,
        img.width as usize,
        img.height as usize,
        place.orientation,
    );
    let size = (place.width, place.height);
    // The first visible column and row of the scaled image.
    let from_x = (columns.start as i64 - place.x) as u64;
    let from_y = (lines.start as i64 - place.y) as u64;
    let sampling = if size == (source.width as u64, source.height as u64) {
        Sampling::Copy {
            x: from_x as usize,
            y: from_y as usize,
        }
    } else if !place.antialias {
        let x = (from_x..from_x + columns.len() as u64).map(|i| nearest(i, source.width, size.0));
        Sampling::Nearest(source.nearest_cols(x))
    } else {
        Sampling::Filter(Scaler::new(
            (source.width, source.height),
            size,
            (from_x, columns.len()),
            (from_y, lines.len()),
            simd,
        ))
    };
    // Downscaling costs as much as what it reads.
    let work = len.max(source.width * source.height);

    par::for_rows(
        dst,
        dst_w as usize,
        work >= PARALLEL_PIXELS,
        |rows, band| {
            let first = rows.start.max(lines.start);
            let last = rows.end.min(lines.end);
            let mut window = (first < last).then(|| {
                // Numbered within the visible lines.
                Window::new(
                    &source,
                    &sampling,
                    columns.len(),
                    first - lines.start..last - lines.start,
                )
            });
            for (y, row) in rows.zip(band.chunks_exact_mut(dst_w as usize)) {
                let Some(window) = window.as_mut().filter(|_| lines.contains(&y)) else {
                    row.fill(bg);
                    continue;
                };
                let (left, rest) = row.split_at_mut(columns.start);
                let (out, right) = rest.split_at_mut(columns.len());
                left.fill(bg);
                right.fill(bg);
                let line = y;
                let y = y - lines.start;
                match &sampling {
                    Sampling::Copy { y: top, .. } => {
                        let y = top + y;
                        out.copy_from_slice(window.rows.get(y..y + 1).row(y));
                    }
                    Sampling::Nearest(cols) => {
                        let y = nearest(from_y + y as u64, source.height, size.1);
                        source.nearest_row(y, cols, out);
                    }
                    Sampling::Filter(s) => {
                        let loaded = window.rows.get(s.rows(y));
                        s.row(|i| loaded.row(i), y, &mut window.tmp, out);
                    }
                }
                if !img.opaque {
                    backdrop.behind(out, columns.start, line);
                }
            }
        },
    );
}

/// What one band of output rows needs.
struct Window<'a> {
    rows: Rows<'a>,
    tmp: Vec<i16>,
}

impl<'a> Window<'a> {
    fn new(source: &Source<'a>, sampling: &Sampling, width: usize, lines: Range<usize>) -> Self {
        let (cols, end, span, tmp) = match sampling {
            Sampling::Copy { x, y } => (*x..x + width, y + lines.end, 1, Vec::new()),
            Sampling::Nearest(_) => (0..0, 0, 0, Vec::new()),
            Sampling::Filter(s) => {
                let span = s.rows(lines.start).len();
                (s.cols(), s.rows(lines.end - 1).end, span, s.scratch())
            }
        };
        Self {
            rows: Rows {
                source: *source,
                cols,
                end,
                capacity: span.max(GATHER_ROWS),
                buffer: Vec::new(),
                held: 0..0,
            },
            tmp,
        }
    }
}

/// Columns `cols` of the oriented source rows. Rows that are not contiguous in
/// memory are gathered into a buffer, several at a time; requests must not go
/// backwards.
struct Rows<'a> {
    source: Source<'a>,
    cols: Range<usize>,
    /// No row from here on will be asked for.
    end: usize,
    capacity: usize,
    buffer: Vec<u32>,
    held: Range<usize>,
}

impl Rows<'_> {
    fn get(&mut self, wanted: Range<usize>) -> &Self {
        if !self.source.contiguous() && wanted.end > self.held.end {
            let capacity = self.capacity.max(wanted.len());
            let end = (wanted.start + capacity).min(self.end.max(wanted.end));
            self.held = wanted.start..end;
            let len = self.cols.len() * self.held.len();
            if self.buffer.len() < len {
                self.buffer.resize(len, 0);
            }
            self.source
                .gather(&self.cols, self.held.clone(), &mut self.buffer);
        }
        self
    }

    fn row(&self, y: usize) -> &[u32] {
        if self.source.contiguous() {
            self.source.slice(y, &self.cols)
        } else {
            &self.buffer[(y - self.held.start) * self.cols.len()..][..self.cols.len()]
        }
    }
}

/// `img` resampled to exactly `width` x `height`. The alpha stays
/// premultiplied: nothing is composited. Runs on the calling thread.
///
/// All sizes must be non-zero, and `img.pixels` as long as they say.
pub fn downscale(img: &Image, width: u32, height: u32) -> Image {
    let (sw, sh) = (img.width as usize, img.height as usize);
    let (w, h) = (width as usize, height as usize);
    assert!(sw > 0 && sh > 0 && w > 0 && h > 0);
    let src = &img.pixels[..sw * sh];
    let size = (width.into(), height.into());
    let scaler = Scaler::new((sw, sh), size, (0, w), (0, h), Simd::detect());
    let cols = scaler.cols();
    let mut tmp = scaler.scratch();
    let mut pixels = vec![0; w * h];
    for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
        scaler.row(|i| &src[i * sw..][cols.clone()], y, &mut tmp, row);
    }
    Image {
        width,
        height,
        pixels,
        opaque: img.opaque,
    }
}

#[cfg(test)]
mod tests;
