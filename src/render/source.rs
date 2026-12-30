//! The source image as seen through an orientation: gathering its rows and
//! sampling it at the nearest pixel.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::ops::Range;

use crate::view::Orientation;

/// Rows gathered at once when transposing, to keep reads and writes in cache.
const BLOCK: usize = 8;
/// Columns transposed for all rows before moving on; a multiple of `BLOCK`.
const TILE: usize = 128;
/// How far along its source row, in pixels, each transposed read prefetches:
/// the rows are too far apart for the hardware to see a pattern.
const AHEAD: isize = 16;

/// The pixel at oriented (x, y) is `pixels[base + x * step_x + y * step_y]`.
#[derive(Clone, Copy)]
pub(super) struct Source<'a> {
    pixels: &'a [u32],
    pub(super) width: usize,
    pub(super) height: usize,
    base: isize,
    step_x: isize,
    step_y: isize,
}

impl<'a> Source<'a> {
    /// `pixels` holds at least `width * height` pixels, both non-zero.
    pub(super) fn new(pixels: &'a [u32], width: usize, height: usize, o: Orientation) -> Self {
        let pixels = &pixels[..width * height];
        let (w, h, mut step_x, mut step_y) = if o.transpose {
            (height, width, width as isize, 1)
        } else {
            (width, height, 1, width as isize)
        };
        let mut base = 0;
        if o.flip_x {
            base += (w - 1) as isize * step_x;
            step_x = -step_x;
        }
        if o.flip_y {
            base += (h - 1) as isize * step_y;
            step_y = -step_y;
        }
        Self {
            pixels,
            width: w,
            height: h,
            base,
            step_x,
            step_y,
        }
    }

    fn index(&self, x: usize, y: usize) -> usize {
        (self.base + x as isize * self.step_x + y as isize * self.step_y) as usize
    }

    /// Whether rows are slices of the image, so that nothing needs gathering.
    pub(super) fn contiguous(&self) -> bool {
        self.step_x == 1
    }

    /// Columns `cols` of row `y`, if `contiguous`.
    pub(super) fn slice(&self, y: usize, cols: &Range<usize>) -> &'a [u32] {
        debug_assert!(self.contiguous());
        &self.pixels[self.index(cols.start, y)..][..cols.len()]
    }

    /// Copies the rectangle `cols` x `rows` into `out`, row by row.
    pub(super) fn gather(&self, cols: &Range<usize>, rows: Range<usize>, out: &mut [u32]) {
        let width = cols.len();
        if width == 0 {
            return;
        }
        let out = &mut out[..width * rows.len()];
        if self.step_x.unsigned_abs() == 1 {
            for (y, row) in rows.zip(out.chunks_exact_mut(width)) {
                if self.contiguous() {
                    row.copy_from_slice(self.slice(y, cols));
                } else {
                    let last = self.index(cols.end - 1, y);
                    let src = &self.pixels[last..][..width];
                    for (d, s) in row.iter_mut().zip(src.iter().rev()) {
                        *d = *s;
                    }
                }
            }
            return;
        }
        // Each output column is a run of one source row. All the rows are done
        // for a few columns at a time, so that the source rows being read stay
        // few enough for the caches and the TLB.
        #[cfg(target_arch = "x86_64")]
        let wide = std::arch::is_x86_feature_detected!("avx2");
        for left in (0..width).step_by(TILE) {
            let tile = left..(left + TILE).min(width);
            for (top, block) in rows
                .clone()
                .step_by(BLOCK)
                .zip(out.chunks_mut(width * BLOCK))
            {
                #[cfg(target_arch = "x86_64")]
                if wide && block.len() == width * BLOCK {
                    // SAFETY: the feature was just detected.
                    let done = unsafe { self.transpose_avx2(cols, top, block, tile.clone()) };
                    self.transpose(cols, top, block, done..tile.end);
                    continue;
                }
                self.transpose(cols, top, block, tile.clone());
            }
        }
    }

    /// Fills columns `part` of the gathered rows starting at row `top`; at most
    /// `BLOCK` rows, and the source rows are the columns here.
    fn transpose(&self, cols: &Range<usize>, top: usize, block: &mut [u32], part: Range<usize>) {
        let width = cols.len();
        let n = block.len() / width;
        // The lowest source column of this block of rows.
        let low = if self.step_y > 0 { top } else { top + n - 1 };
        for i in part {
            let run = &self.pixels[self.index(cols.start + i, low)..][..n];
            for (k, &p) in run.iter().enumerate() {
                let k = if self.step_y > 0 { k } else { n - 1 - k };
                block[k * width + i] = p;
            }
        }
    }

    /// `transpose` for `BLOCK` rows and columns at a time; returns the first
    /// column of `part` not filled.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn transpose_avx2(
        &self,
        cols: &Range<usize>,
        top: usize,
        block: &mut [u32],
        part: Range<usize>,
    ) -> usize {
        let width = cols.len();
        assert_eq!(block.len(), width * BLOCK);
        let low = if self.step_y > 0 {
            top
        } else {
            top + BLOCK - 1
        };
        let end = part.end - part.len() % BLOCK;
        for i in part.step_by(BLOCK).take_while(|&i| i < end) {
            let runs = std::array::from_fn(|j| {
                let run = &self.pixels[self.index(cols.start + i + j, low)..];
                let ahead = run.as_ptr().wrapping_offset(AHEAD * self.step_y.signum());
                _mm_prefetch::<_MM_HINT_T0>(ahead.cast());
                run.first_chunk::<BLOCK>().expect("a whole run")
            });
            for (k, v) in transpose8(runs).into_iter().enumerate() {
                let k = if self.step_y > 0 { k } else { BLOCK - 1 - k };
                let out = &mut block[k * width + i..][..BLOCK];
                // SAFETY: `out` is 8 pixels, the size of the register.
                unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), v) };
            }
        }
        end
    }

    /// Offsets of the columns `x`, for `nearest_row`.
    pub(super) fn nearest_cols(&self, x: impl Iterator<Item = usize>) -> Vec<isize> {
        x.map(|x| x as isize * self.step_x).collect()
    }

    pub(super) fn nearest_row(&self, y: usize, cols: &[isize], out: &mut [u32]) {
        let row = self.base + y as isize * self.step_y;
        for (d, &c) in out.iter_mut().zip(cols) {
            *d = self.pixels[(row + c) as usize];
        }
    }
}

/// Element `k` of result `j` is element `j` of `rows[k]`: a transpose.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn transpose8(rows: [&[u32; 8]; 8]) -> [__m256i; 8] {
    // SAFETY: each row is 32 bytes.
    let r = rows.map(|r| unsafe { _mm256_loadu_si256(r.as_ptr().cast()) });
    let t: [__m256i; 8] = std::array::from_fn(|i| {
        let (a, b) = (r[i & !1], r[i | 1]);
        if i % 2 == 0 {
            _mm256_unpacklo_epi32(a, b)
        } else {
            _mm256_unpackhi_epi32(a, b)
        }
    });
    let u: [__m256i; 8] = std::array::from_fn(|i| {
        let (a, b) = (t[(i & 4) + i % 4 / 2], t[(i & 4) + i % 4 / 2 + 2]);
        if i % 2 == 0 {
            _mm256_unpacklo_epi64(a, b)
        } else {
            _mm256_unpackhi_epi64(a, b)
        }
    });
    std::array::from_fn(|i| {
        if i < 4 {
            _mm256_permute2x128_si256::<0x20>(u[i], u[i + 4])
        } else {
            _mm256_permute2x128_si256::<0x31>(u[i - 4], u[i])
        }
    })
}
