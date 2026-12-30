use super::scale::{Scaler, Simd};
use super::*;

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn geometry() {
    assert_eq!(fit_rect(100, 100, 300, 200), rect(50, 0, 200, 200));
    assert_eq!(fit_rect(200, 100, 100, 100), rect(0, 25, 100, 50));
    assert_eq!(fit_rect(64, 48, 64, 48), rect(0, 0, 64, 48));
    assert_eq!(fit_rect(10_000, 1, 100, 100), rect(0, 49, 100, 1));
    assert_eq!(fit_rect(1, 10_000, 100, 100), rect(49, 0, 1, 100));
    assert_eq!(
        fit_rect(u32::MAX, u32::MAX, u32::MAX, u32::MAX),
        rect(0, 0, u32::MAX, u32::MAX)
    );
}

fn noise(w: u32, h: u32) -> Image {
    let mut state = 0x2545_f491u32;
    let pixels = (0..w * h)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state | 0xff00_0000
        })
        .collect();
    Image {
        width: w,
        height: h,
        pixels,
        opaque: true,
    }
}

fn scaled(img: &Image, w: usize, h: usize, simd: Simd) -> Vec<u32> {
    let s = Scaler::new(img.width as usize, img.height as usize, w, h, simd);
    let mut tmp = s.scratch();
    let mut out = vec![0; w * h];
    for (y, row) in out.chunks_mut(w).enumerate() {
        s.row(&img.pixels, y, &mut tmp, row);
    }
    out
}

const SIZES: [usize; 12] = [1, 2, 3, 5, 7, 8, 9, 16, 31, 64, 101, 257];

#[test]
fn simd_matches_scalar() {
    let simd = Simd::detect();
    for &sw in &SIZES {
        for &sh in &[1, 7, 100] {
            let img = noise(sw as u32, sh as u32);
            for &dw in &SIZES {
                for &dh in &[1, 8, 211] {
                    assert_eq!(
                        scaled(&img, dw, dh, simd),
                        scaled(&img, dw, dh, Simd::Scalar),
                        "{sw}x{sh} -> {dw}x{dh}"
                    );
                }
            }
        }
    }
}

#[test]
fn flat_colour_stays_flat() {
    for &s in &SIZES {
        for &d in &SIZES {
            let mut img = noise(s as u32, s as u32);
            img.pixels.fill(0xff12_80ff);
            let out = scaled(&img, d, d, Simd::detect());
            assert!(out.iter().all(|&p| p == 0xff12_80ff), "{s} -> {d}");
        }
    }
}

#[test]
fn downscaling_averages_and_upscaling_interpolates() {
    let grey = |v: u32| 0xff00_0000 | (v * 0x01_01_01);
    let mut img = noise(4, 1);
    img.pixels = vec![grey(0), grey(200), grey(100), grey(60)];
    assert_eq!(
        scaled(&img, 2, 1, Simd::detect()),
        [grey(100), grey(80)],
        "2x2 average"
    );
    // A one-pixel checkerboard must turn grey, not alias.
    let mut img = noise(64, 64);
    for (i, p) in img.pixels.iter_mut().enumerate() {
        *p = grey(((i % 64 + i / 64) % 2 * 200) as u32);
    }
    let out = scaled(&img, 8, 8, Simd::detect());
    assert!(out.iter().all(|&p| p == grey(100)));
    img.width = 2;
    img.height = 1;
    img.pixels = vec![grey(0), grey(100)];
    assert_eq!(
        scaled(&img, 4, 1, Simd::detect()),
        [grey(0), grey(25), grey(75), grey(100)]
    );
}

#[test]
fn render_centres_copies_and_composites() {
    let bg = 0xff24_2424;
    let img = Image {
        width: 2,
        height: 1,
        pixels: vec![0x8080_0000, 0],
        opaque: false,
    };
    let mut dst = vec![0; 2 * 3];
    CpuRenderer.render_fit(&img, &mut dst, 2, 3, bg);
    assert_eq!(dst, [bg, bg, 0xff92_1212, bg, bg, bg]);

    // Larger than the parallel threshold, 1:1 width with side margins.
    let img = noise(300, 300);
    let mut dst = vec![0; 310 * 300];
    render_fit(&img, &mut dst, 310, 300, bg);
    for (out, src) in dst.chunks(310).zip(img.pixels.chunks(300)) {
        assert_eq!(&out[5..305], src);
        assert!(out[..5].iter().chain(&out[305..]).all(|&p| p == bg));
    }
}

#[test]
fn parallel_render_matches_serial() {
    let img = noise(701, 503);
    let mut dst = vec![0; 640 * 480];
    render_fit(&img, &mut dst, 640, 480, 0);
    let r = fit_rect(701, 503, 640, 480);
    let want = scaled(&img, r.width as usize, r.height as usize, Simd::Scalar);
    for (y, row) in want.chunks(r.width as usize).enumerate() {
        let start = (r.y as usize + y) * 640 + r.x as usize;
        assert_eq!(&dst[start..start + row.len()], row);
    }
}
