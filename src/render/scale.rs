//! Separable resampling in fixed point: area averaging when shrinking, bilinear
//! when enlarging. Each output row is first blended from source rows into a
//! temporary row (8.6 fixed point), which is then resampled horizontally.
//!
//! The AVX2 kernels produce exactly the same bytes as the scalar ones.

/// Weights are 2.14 fixed point and sum to `ONE`.
const ONE: i32 = 1 << 14;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Simd {
    Scalar,
    /// Only constructed after detecting the feature.
    #[cfg(target_arch = "x86_64")]
    Avx2,
}

impl Simd {
    pub(super) fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            return Self::Avx2;
        }
        Self::Scalar
    }
}

/// For every output position, `taps` consecutive source positions and weights.
struct Axis {
    taps: usize,
    start: Vec<u32>,
    weights: Vec<i16>,
}

impl Axis {
    /// `taps` is even, and `start + taps` exceeds `src` by at most one (with a
    /// zero weight there).
    fn new(src: usize, dst: usize) -> Self {
        let (s, d) = (src as u64, dst as u64);
        let taps = if dst < src { src.div_ceil(dst) + 1 } else { 2 };
        let taps = taps.min(src).next_multiple_of(2);
        let mut start = vec![0u32; dst];
        let mut weights = vec![0i16; dst * taps];
        for (i, (first, w)) in start
            .iter_mut()
            .zip(weights.chunks_exact_mut(taps))
            .enumerate()
        {
            let i = i as u64;
            // The unshifted first source position and how many follow.
            let (from, count) = if dst < src {
                // In units of 1/dst, output i covers [i*s, (i+1)*s) and source
                // pixel j covers [j*d, (j+1)*d).
                let (lo, hi) = (i * s, (i + 1) * s);
                let from = lo / d;
                (from, (hi.div_ceil(d) - from) as usize)
            } else {
                let pos = ((2 * i + 1) * s).saturating_sub(d);
                let from = (pos / (2 * d)).min(s - 1);
                (from, if from + 1 < s { 2 } else { 1 })
            };
            // Shift windows that would run off the end.
            let begin = from.min(s.saturating_sub(taps as u64));
            *first = begin as u32;
            let w = &mut w[(from - begin) as usize..][..count];
            if dst < src {
                let (lo, hi) = (i * s, (i + 1) * s);
                let mut done = 0;
                for (k, w) in w.iter_mut().enumerate() {
                    let covered = ((from + k as u64 + 1) * d).min(hi) - lo;
                    // Cumulative rounding keeps the sum exact.
                    let total = (covered * ONE as u64 + s / 2) / s;
                    *w = (total - done) as i16;
                    done = total;
                }
            } else if count == 2 {
                let pos = ((2 * i + 1) * s).saturating_sub(d);
                let frac = ((pos - from * 2 * d) * ONE as u64 + d) / (2 * d);
                w[0] = (ONE as u64 - frac) as i16;
                w[1] = frac as i16;
            } else {
                w[0] = ONE as i16;
            }
        }
        Self {
            taps,
            start,
            weights,
        }
    }
}

pub(super) struct Scaler {
    src_w: usize,
    src_h: usize,
    x: Axis,
    y: Axis,
    simd: Simd,
}

impl Scaler {
    pub(super) fn new(src_w: usize, src_h: usize, dst_w: usize, dst_h: usize, simd: Simd) -> Self {
        Self {
            src_w,
            src_h,
            x: Axis::new(src_w, dst_w),
            y: Axis::new(src_h, dst_h),
            simd,
        }
    }

    /// The temporary row, with one zero pixel of padding.
    pub(super) fn scratch(&self) -> Vec<i16> {
        vec![0; (self.src_w + 1) * 4]
    }

    /// Computes output row `y`. `src` has `src_w * src_h` pixels, `out` the
    /// output width, and `tmp` comes from `scratch`.
    pub(super) fn row(&self, src: &[u32], y: usize, tmp: &mut [i16], out: &mut [u32]) {
        assert!(src.len() >= self.src_w * self.src_h);
        assert!(tmp.len() >= (self.src_w + 1) * 4);
        assert_eq!(out.len(), self.x.start.len());
        let taps = self.y.taps;
        let weights = &self.y.weights[y * taps..][..taps];
        let first = self.y.start[y] as usize;
        // Only a padding tap, with weight zero, can point past the last row.
        let row = |k: usize| &src[(first + k).min(self.src_h - 1) * self.src_w..][..self.src_w];
        match self.simd {
            Simd::Scalar => {
                vertical(&row, weights, 0, self.src_w, tmp);
                horizontal(&self.x, tmp, 0, out);
            }
            // SAFETY: the variant implies the CPU feature, and the lengths
            // were checked above.
            #[cfg(target_arch = "x86_64")]
            Simd::Avx2 => unsafe {
                avx2::vertical(&row, weights, self.src_w, tmp);
                avx2::horizontal(&self.x, tmp, out);
            },
        }
    }
}

/// Blends columns `from..to` of the source rows into `tmp`.
fn vertical<'a>(
    row: &impl Fn(usize) -> &'a [u32],
    weights: &[i16],
    from: usize,
    to: usize,
    tmp: &mut [i16],
) {
    for (x, t) in (from..to).zip(tmp.as_chunks_mut::<4>().0.iter_mut().skip(from)) {
        let mut acc = [1i32 << 7; 4];
        for (k, &w) in weights.iter().enumerate() {
            for (a, b) in acc.iter_mut().zip(row(k)[x].to_le_bytes()) {
                *a += i32::from(b) * i32::from(w);
            }
        }
        *t = acc.map(|a| (a >> 8) as i16);
    }
}

/// Resamples `tmp` into output pixels `from..`.
fn horizontal(axis: &Axis, tmp: &[i16], from: usize, out: &mut [u32]) {
    let taps = axis.taps;
    for (x, p) in out.iter_mut().enumerate().skip(from) {
        let mut acc = [1i32 << 19; 4];
        let src = &tmp[axis.start[x] as usize * 4..][..taps * 4];
        for (px, &w) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(&axis.weights[x * taps..][..taps])
        {
            for (a, &v) in acc.iter_mut().zip(px) {
                *a = a.wrapping_add(i32::from(v) * i32::from(w));
            }
        }
        *p = u32::from_le_bytes(acc.map(|a| (a >> 20).clamp(0, 255) as u8));
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    use super::Axis;

    /// # Safety
    /// Needs AVX2; every `row(k)` has `width` pixels and `tmp` at least
    /// `width * 4` values.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn vertical<'a>(
        row: &impl Fn(usize) -> &'a [u32],
        weights: &[i16],
        width: usize,
        tmp: &mut [i16],
    ) {
        let whole = width & !7;
        // `taps` is even, so the rows can be taken in pairs.
        let (pairs, _) = weights.as_chunks::<2>();
        for x in (0..whole).step_by(8) {
            // Columns 0-7 and 8-15 of the 32 channel values, split again by
            // the in-lane unpacking; `packs` below restores the order.
            let mut acc = [_mm256_set1_epi32(1 << 7); 4];
            for (k, &[wa, wb]) in pairs.iter().enumerate() {
                let w = _mm256_set1_epi32(i32::from(wa as u16) | i32::from(wb) << 16);
                let (ra, rb) = (row(2 * k), row(2 * k + 1));
                for (half, acc) in acc.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    // SAFETY: x + 8 <= width = row length.
                    let (a, b) = unsafe {
                        (
                            _mm_loadu_si128(ra.as_ptr().add(x + half * 4).cast()),
                            _mm_loadu_si128(rb.as_ptr().add(x + half * 4).cast()),
                        )
                    };
                    let a = _mm256_cvtepu8_epi16(a);
                    let b = _mm256_cvtepu8_epi16(b);
                    let lo = _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), w);
                    let hi = _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), w);
                    acc[0] = _mm256_add_epi32(acc[0], lo);
                    acc[1] = _mm256_add_epi32(acc[1], hi);
                }
            }
            let [a, b, c, d] = acc.map(|v| _mm256_srai_epi32(v, 8));
            // SAFETY: (x + 8) * 4 <= width * 4 <= tmp.len().
            unsafe {
                let p = tmp.as_mut_ptr().add(x * 4).cast::<__m256i>();
                _mm256_storeu_si256(p, _mm256_packs_epi32(a, b));
                _mm256_storeu_si256(p.add(1), _mm256_packs_epi32(c, d));
            }
        }
        super::vertical(row, weights, whole, width, tmp);
    }

    /// # Safety
    /// Needs AVX2; `out` is as long as `axis.start`, and `tmp` covers every
    /// `start + taps`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn horizontal(axis: &Axis, tmp: &[i16], out: &mut [u32]) {
        // [r0 g0 b0 a0 r1 g1 b1 a1] -> [r0 r1 g0 g1 b0 b1 a0 a1]
        let shuffle = _mm256_broadcastsi128_si256(_mm_setr_epi8(
            0, 1, 8, 9, 2, 3, 10, 11, 4, 5, 12, 13, 6, 7, 14, 15,
        ));
        let taps = axis.taps;
        let pairs = out.len() & !1;
        for x in (0..pairs).step_by(2) {
            let mut acc = _mm256_set1_epi32(1 << 19);
            let (s0, s1) = (axis.start[x] as usize, axis.start[x + 1] as usize);
            let w = &axis.weights[x * taps..][..2 * taps];
            assert!((s0.max(s1) + taps) * 4 <= tmp.len());
            for k in (0..taps).step_by(2) {
                // SAFETY: two pixels at start + k lie inside tmp (asserted),
                // and two weights fit in the unaligned i32 reads.
                let (v, w) = unsafe {
                    let a = _mm_loadu_si128(tmp.as_ptr().add((s0 + k) * 4).cast());
                    let b = _mm_loadu_si128(tmp.as_ptr().add((s1 + k) * 4).cast());
                    let wa = w.as_ptr().add(k).cast::<i32>().read_unaligned();
                    let wb = w.as_ptr().add(taps + k).cast::<i32>().read_unaligned();
                    (
                        _mm256_set_m128i(b, a),
                        _mm256_set_m128i(_mm_set1_epi32(wb), _mm_set1_epi32(wa)),
                    )
                };
                let v = _mm256_shuffle_epi8(v, shuffle);
                acc = _mm256_add_epi32(acc, _mm256_madd_epi16(v, w));
            }
            let v = _mm256_srai_epi32(acc, 20);
            let v = _mm256_packs_epi32(v, v);
            let v = _mm256_packus_epi16(v, v);
            out[x] = _mm_cvtsi128_si32(_mm256_castsi256_si128(v)) as u32;
            out[x + 1] = _mm_cvtsi128_si32(_mm256_extracti128_si256(v, 1)) as u32;
        }
        super::horizontal(axis, tmp, pairs, out);
    }
}

/// Puts premultiplied pixels over an opaque background.
pub(super) fn composite(row: &mut [u32], bg: u32) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        #[target_feature(enable = "avx2")]
        fn wide(row: &mut [u32], bg: u32) {
            composite_scalar(row, bg);
        }
        // SAFETY: the feature was just detected.
        return unsafe { wide(row, bg) };
    }
    composite_scalar(row, bg);
}

#[inline(always)]
fn composite_scalar(row: &mut [u32], bg: u32) {
    for p in row {
        let inv = 255 - (*p >> 24);
        let channel = |shift: u32| {
            let t = ((bg >> shift) & 0xff) * inv + 128;
            (((*p >> shift) & 0xff) + ((t + (t >> 8)) >> 8)).min(255) << shift
        };
        *p = 0xff00_0000 | channel(16) | channel(8) | channel(0);
    }
}
