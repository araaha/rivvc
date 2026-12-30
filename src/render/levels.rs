//! Halved copies of large images, so that showing them small does not have to
//! read every pixel.

use crate::decode::Image;

/// Images with at most this many pixels are cheap enough to scale directly.
const THRESHOLD: usize = 12_500_000;
/// No level is halved again once it is this small.
const SMALL: usize = 3_000_000;

/// Successive 2x box-filtered copies of `img`, largest first. Empty for images
/// that do not need them, and cut short if memory runs out. Runs on the calling
/// thread only.
pub fn shrink_levels(img: &Image) -> Vec<Image> {
    let mut levels: Vec<Image> = Vec::new();
    let Some(mut len) = (img.width as usize).checked_mul(img.height as usize) else {
        return levels;
    };
    if len <= THRESHOLD || img.pixels.len() < len {
        return levels;
    }
    while len > SMALL {
        let from = levels.last().unwrap_or(img);
        if from.width < 2 || from.height < 2 {
            break;
        }
        let Some(level) = halve(from) else { break };
        len = level.pixels.len();
        if levels.try_reserve(1).is_err() {
            break;
        }
        levels.push(level);
    }
    levels
}

/// An odd last column or row is dropped. `None` if out of memory.
fn halve(img: &Image) -> Option<Image> {
    let (sw, w, h) = (img.width as usize, img.width / 2, img.height / 2);
    let len = (w as usize).checked_mul(h as usize)?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(len).ok()?;
    #[cfg(target_arch = "x86_64")]
    let wide = std::arch::is_x86_feature_detected!("avx2");
    for two in img.pixels.chunks_exact(sw * 2).take(h as usize) {
        let (a, b) = two.split_at(sw);
        #[cfg(target_arch = "x86_64")]
        if wide {
            // SAFETY: the feature was just detected.
            unsafe { halve_row_avx2(a, b, w as usize, &mut pixels) };
            continue;
        }
        halve_row(a, b, w as usize, &mut pixels);
    }
    Some(Image {
        width: w,
        height: h,
        pixels,
        opaque: img.opaque,
    })
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn halve_row_avx2(a: &[u32], b: &[u32], w: usize, out: &mut Vec<u32>) {
    halve_row(a, b, w, out);
}

/// Appends `w` rounded averages of 2x2 pixels, two channels at a time.
#[inline(always)]
pub(super) fn halve_row(a: &[u32], b: &[u32], w: usize, out: &mut Vec<u32>) {
    const LOW: u32 = 0x00ff_00ff;
    let pairs = a[..w * 2].as_chunks::<2>().0.iter();
    out.extend(
        pairs
            .zip(b[..w * 2].as_chunks::<2>().0)
            .map(|(&[a, b], &[c, d])| {
                let sum = |shift: u32| {
                    let channels = |p: u32| (p >> shift) & LOW;
                    channels(a) + channels(b) + channels(c) + channels(d) + 0x0002_0002
                };
                ((sum(0) >> 2) & LOW) | (((sum(8) >> 2) & LOW) << 8)
            }),
    );
}
