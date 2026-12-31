use super::levels::halve_row;
use super::*;
use crate::view::View;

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
    let (sw, sh) = (img.width as usize, img.height as usize);
    let s = Scaler::new((sw, sh), (w as u64, h as u64), (0, w), (0, h), simd);
    let mut tmp = s.scratch();
    let mut out = vec![0; w * h];
    for (y, row) in out.chunks_mut(w).enumerate() {
        s.row(|i| &img.pixels[i * sw..][s.cols()], y, &mut tmp, row);
    }
    out
}

const SIZES: [usize; 12] = [1, 2, 3, 5, 7, 8, 9, 16, 31, 64, 101, 257];

/// The vector kernels this machine can run.
fn vector_kernels() -> Vec<Simd> {
    match Simd::detect() {
        #[cfg(target_arch = "x86_64")]
        Simd::Avx512 => vec![Simd::Avx2, Simd::Avx512],
        simd => vec![simd],
    }
}

#[test]
fn simd_matches_scalar() {
    for &sw in &SIZES {
        for &sh in &[1, 7, 100] {
            let img = noise(sw as u32, sh as u32);
            for &dw in &SIZES {
                for &dh in &[1, 8, 211] {
                    let want = scaled(&img, dw, dh, Simd::Scalar);
                    for simd in vector_kernels() {
                        assert_eq!(
                            scaled(&img, dw, dh, simd),
                            want,
                            "{simd:?} {sw}x{sh} -> {dw}x{dh}"
                        );
                    }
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

fn image(width: u32, height: u32, pixels: Vec<u32>) -> Image {
    let opaque = pixels.iter().all(|&p| p >> 24 == 0xff);
    Image {
        width,
        height,
        pixels,
        opaque,
    }
}

/// Builds a `w` x `h` image whose pixel (x, y) is `at(x, y)`.
fn build(w: u32, h: u32, at: impl Fn(u32, u32) -> u32) -> Image {
    let pixels = (0..h).flat_map(|y| (0..w).map(move |x| (x, y)));
    image(w, h, pixels.map(|(x, y)| at(x, y)).collect())
}

fn turned_90(i: &Image) -> Image {
    build(i.height, i.width, |x, y| {
        i.pixels[((i.height - 1 - x) * i.width + y) as usize]
    })
}

fn mirrored(i: &Image) -> Image {
    build(i.width, i.height, |x, y| {
        i.pixels[(y * i.width + i.width - 1 - x) as usize]
    })
}

/// The eight EXIF orientations, as the decoder applies them.
fn exif(i: &Image, orientation: u8) -> Image {
    let r = |n| {
        (0..n).fold(build(i.width, i.height, |x, y| at(i, x, y)), |i, _| {
            turned_90(&i)
        })
    };
    match orientation {
        1 => r(0),
        2 => mirrored(&r(0)),
        3 => r(2),
        4 => mirrored(&r(2)),
        5 => mirrored(&r(1)),
        6 => r(1),
        7 => mirrored(&r(3)),
        _ => r(3),
    }
}

fn at(i: &Image, x: u32, y: u32) -> u32 {
    i.pixels[(y * i.width + x) as usize]
}

const BG: u32 = 0xff24_2424;

fn draw(img: &Image, levels: &[Image], p: &Placement, w: u32, h: u32, simd: Simd) -> Vec<u32> {
    let mut dst = vec![0; (w * h) as usize];
    render(img, levels, p, &mut dst, (w, h), BG.into(), simd);
    dst
}

/// Every orientation reachable with the view's operations, with the same
/// operations applied to a real image.
fn orientations(img: &Image, window: (u32, u32)) -> Vec<(View, Image)> {
    (0..8)
        .map(|n| {
            let mut view = View::new(img.width, img.height, window.0, window.1);
            let mut reference = exif(img, 1);
            for _ in 0..n % 4 {
                view.rotate_90();
                reference = turned_90(&reference);
            }
            if n >= 4 {
                view.flip_horizontal();
                reference = mirrored(&reference);
            }
            (view, reference)
        })
        .collect()
}

#[test]
fn oriented_rendering_matches_a_transformed_image() {
    let mut small = noise(37, 23);
    // Some translucent pixels, premultiplied.
    for p in small.pixels.iter_mut().step_by(7) {
        *p = 0x8040_2010;
    }
    small.opaque = false;
    let large = noise(523, 311);
    for (source, window) in [(&small, (64, 48)), (&large, (301, 203))] {
        for exif_orientation in 1..=8 {
            let img = exif(source, exif_orientation);
            for (mut view, reference) in orientations(&img, window) {
                let upright = View::new(reference.width, reference.height, window.0, window.1);
                for zooms in [0, 1, 2, 12, 40] {
                    for antialias in [true, false] {
                        let mut a = view.clone();
                        let mut b = upright.clone();
                        for v in [&mut a, &mut b] {
                            v.set_antialias(antialias);
                            for _ in 0..zooms {
                                v.zoom_in();
                            }
                            v.centre();
                            v.pan(1, -2);
                        }
                        let (pa, pb) = (a.placement(), b.placement());
                        assert_eq!(
                            (pa.x, pa.y, pa.width, pa.height),
                            (pb.x, pb.y, pb.width, pb.height)
                        );
                        let got = draw(&img, &[], &pa, window.0, window.1, Simd::detect());
                        let want = draw(&reference, &[], &pb, window.0, window.1, Simd::Scalar);
                        assert!(
                            got == want,
                            "exif {exif_orientation} {:?} zooms {zooms} aa {antialias}",
                            pa.orientation
                        );
                    }
                }
                view.set_mode(crate::view::Mode::Actual);
                let p = view.placement();
                let got = draw(&img, &[], &p, window.0, window.1, Simd::detect());
                for (i, &pixel) in got.iter().enumerate() {
                    let x = (i as u32 % window.0) as i64 - p.x;
                    let y = (i as u32 / window.0) as i64 - p.y;
                    let mut want = [BG];
                    if (0..reference.width.into()).contains(&x)
                        && (0..reference.height.into()).contains(&y)
                    {
                        want = [at(&reference, x as u32, y as u32)];
                        scale::composite(&mut want, BG);
                    }
                    assert_eq!(pixel, want[0], "1:1 {:?} at {i}", p.orientation);
                }
            }
        }
    }
}

#[test]
fn a_panned_view_is_a_crop_of_the_whole_picture() {
    let img = noise(97, 61);
    for o in orientations(&img, (1, 1))
        .iter()
        .map(|(v, _)| v.orientation())
    {
        for (width, height) in [(40, 31), (97, 97), (333, 250), (2000, 1301)] {
            for antialias in [true, false] {
                let whole = Placement {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    orientation: o,
                    antialias,
                };
                let (w, h) = (width as u32, height as u32);
                let all = draw(&img, &[], &whole, w, h, Simd::detect());
                for (x, y) in [(0, 0), (1, 2), (13, 7), (w as i64 - 9, h as i64 - 5)] {
                    let p = Placement {
                        x: -x,
                        y: -y,
                        ..whole
                    };
                    let part = draw(&img, &[], &p, 30, 20, Simd::detect());
                    for (i, &pixel) in part.iter().enumerate() {
                        let (px, py) = (i as i64 % 30 + x, i as i64 / 30 + y);
                        let want = if px < w.into() && py < h.into() {
                            all[(py * i64::from(w) + px) as usize]
                        } else {
                            BG
                        };
                        assert_eq!(pixel, want, "{o:?} {width}x{height} at {x},{y} {i}");
                    }
                }
            }
        }
    }
}

#[test]
fn levels_are_box_halvings() {
    assert!(shrink_levels(&noise(4000, 3000)).is_empty());
    let mut img = noise(5001, 2601);
    img.pixels[0] = 0;
    img.opaque = false;
    let levels = shrink_levels(&img);
    let sizes: Vec<_> = levels.iter().map(|l| (l.width, l.height)).collect();
    assert_eq!(sizes, [(2500, 1300), (1250, 650)]);
    assert!(!levels[0].opaque);
    for (x, y) in [(0, 0), (1, 0), (2499, 1299), (77, 901)] {
        let four =
            [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| at(&img, 2 * x + dx, 2 * y + dy));
        let want = std::array::from_fn(|c| {
            let sum: u32 = four.iter().map(|p| u32::from(p.to_le_bytes()[c])).sum();
            ((sum + 2) / 4) as u8
        });
        assert_eq!(at(&levels[0], x, y).to_le_bytes(), want);
    }
    // The dispatched kernel matches the scalar one.
    let mut scalar = Vec::new();
    let row = img.width as usize;
    for two in img.pixels.chunks_exact(row * 2) {
        halve_row(&two[..row], &two[row..], 2500, &mut scalar);
    }
    assert!(scalar == levels[0].pixels);
}

#[test]
fn the_smallest_sufficient_level_is_drawn() {
    let grey = |w, h, v: u32| build(w, h, |_, _| 0xff00_0000 | v);
    let img = grey(400, 200, 1);
    let levels = [grey(200, 100, 2), grey(100, 50, 3)];
    let mut view = View::new(400, 200, 1, 1);
    for (window, want) in [(50, 3), (100, 3), (101, 2), (200, 2), (201, 1)] {
        view.set_window(window, window);
        for turn in 0..2 {
            let p = view.placement();
            let out = draw(&img, &levels, &p, window, window, Simd::detect());
            let centre = out[(window / 2 * window + window / 2) as usize];
            assert_eq!(centre, 0xff00_0000 | want, "{window} {turn}");
            view.rotate_90();
        }
        view.reset();
    }
}

#[test]
fn extreme_placements() {
    let img = noise(3, 2);
    for (x, width) in [
        (i64::MIN, 1),
        (i64::MAX, u64::MAX),
        (-(1 << 33), 1 << 34),
        (0, 0),
    ] {
        let p = Placement {
            x,
            y: x,
            width,
            height: width,
            orientation: Orientation::default(),
            antialias: true,
        };
        draw(&img, &[], &p, 7, 5, Simd::detect());
    }
}

#[test]
fn squares_show_through_transparent_parts_only() {
    let clear = Image {
        width: 6,
        height: 4,
        pixels: vec![0; 24],
        opaque: false,
    };
    let place = Placement {
        x: 1,
        ..fitted(&clear, 6, 4)
    };
    let backdrop = Backdrop {
        color: BG,
        checker: Some(2),
    };
    let mut dst = vec![0; 8 * 4];
    render(
        &clear,
        &[],
        &place,
        &mut dst,
        (8, 4),
        backdrop,
        Simd::detect(),
    );
    let [a, b] = CHECKER;
    assert_eq!(dst[..8], [BG, a, b, b, a, a, b, BG]);
    assert_eq!(dst[16..24], [BG, b, a, a, b, b, a, BG]);

    let solid = Image {
        pixels: vec![0xff11_2233; 24],
        opaque: true,
        ..clear
    };
    render(
        &solid,
        &[],
        &place,
        &mut dst,
        (8, 4),
        backdrop,
        Simd::detect(),
    );
    assert_eq!(dst[..2], [BG, 0xff11_2233]);
}
