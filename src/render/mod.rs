//! Scales an image to fit a buffer. `Renderer` is the seam for a GPU path.

mod scale;

use crate::decode::Image;
use crate::par;

/// Below this many pixels of work, waking threads is not worth it.
const PARALLEL_PIXELS: usize = 1 << 16;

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

pub trait Renderer {
    /// Draws `img` scaled to fit and centred in `dst` (`dst_w` * `dst_h`
    /// pixels, stride `dst_w`), composited over `bg`. The output is opaque.
    ///
    /// Panics if `dst` or `img.pixels` is shorter than its dimensions say.
    fn render_fit(&mut self, img: &Image, dst: &mut [u32], dst_w: u32, dst_h: u32, bg: u32);
}

#[derive(Default)]
pub struct CpuRenderer;

impl Renderer for CpuRenderer {
    fn render_fit(&mut self, img: &Image, dst: &mut [u32], dst_w: u32, dst_h: u32, bg: u32) {
        render_fit(img, dst, dst_w, dst_h, bg);
    }
}

/// [`Renderer::render_fit`] on the CPU.
pub fn render_fit(img: &Image, dst: &mut [u32], dst_w: u32, dst_h: u32, bg: u32) {
    let bg = bg | 0xff00_0000;
    let len = dst_w as usize * dst_h as usize;
    let dst = &mut dst[..len];
    if len == 0 {
        return;
    }
    let (sw, sh) = (img.width as usize, img.height as usize);
    if sw == 0 || sh == 0 {
        dst.fill(bg);
        return;
    }
    let src = &img.pixels[..sw * sh];
    let rect = fit_rect(img.width, img.height, dst_w, dst_h);
    let (rx, ry) = (rect.x as usize, rect.y as usize);
    let (rw, rh) = (rect.width as usize, rect.height as usize);
    let scaler =
        (rw != sw || rh != sh).then(|| scale::Scaler::new(sw, sh, rw, rh, scale::Simd::detect()));
    // Downscaling costs as much as the source is big.
    let work = if scaler.is_some() {
        len.max(src.len())
    } else {
        len
    };

    par::for_rows(
        dst,
        dst_w as usize,
        work >= PARALLEL_PIXELS,
        |rows, band| {
            let mut scratch = scaler.as_ref().map(|s| s.scratch());
            for (y, row) in rows.zip(band.chunks_exact_mut(dst_w as usize)) {
                if y < ry || y >= ry + rh {
                    row.fill(bg);
                    continue;
                }
                let (left, rest) = row.split_at_mut(rx);
                let (out, right) = rest.split_at_mut(rw);
                left.fill(bg);
                right.fill(bg);
                match (&scaler, &mut scratch) {
                    (Some(s), Some(tmp)) => s.row(src, y - ry, tmp, out),
                    _ => out.copy_from_slice(&src[(y - ry) * sw..][..sw]),
                }
                if !img.opaque {
                    scale::composite(out, bg);
                }
            }
        },
    );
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
    let scaler = scale::Scaler::new(sw, sh, w, h, scale::Simd::detect());
    let mut tmp = scaler.scratch();
    let mut pixels = vec![0; w * h];
    for (y, row) in pixels.chunks_exact_mut(w).enumerate() {
        scaler.row(src, y, &mut tmp, row);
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
