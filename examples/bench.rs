//! cargo run --release --example bench -- LIST...
//! Each LIST is a file of image paths, one per line. Images are only read.
//! `-- redraws` runs only the pan and zoom cases.

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use rivvc::decode::{Format, Image, decode_opened_bytes, decode_opened_file, sniff};
use rivvc::render::{CpuRenderer, Renderer, render_fit, shrink_levels, warm_up};
use rivvc::view::View;

const DST: (u32, u32) = (2880, 1800);
/// Decodes this many paths, spread over each list.
const SAMPLE: usize = 100;

fn report(name: &str, mut ms: Vec<f64>) {
    if ms.is_empty() {
        return;
    }
    ms.sort_by(f64::total_cmp);
    println!(
        "{name:<34} n={:<4} median {:7.2} ms   p95 {:7.2} ms",
        ms.len(),
        ms[ms.len() / 2],
        ms[ms.len() * 95 / 100]
    );
}

fn time<T>(f: impl FnOnce() -> T) -> f64 {
    let t = Instant::now();
    black_box(f());
    t.elapsed().as_secs_f64() * 1e3
}

fn render(name: &str, width: u32, height: u32, opaque: bool) {
    let pixel = if opaque { 0xff40_80c0 } else { 0x8020_4060 };
    let img = Image {
        width,
        height,
        pixels: (0..width * height).map(|i| pixel ^ (i & 0x1f)).collect(),
        opaque,
    };
    let mut dst = vec![0u32; (DST.0 * DST.1) as usize];
    let mut times = Vec::new();
    let begin = Instant::now();
    while times.len() < 200 && begin.elapsed() < Duration::from_secs(2) {
        times.push(time(|| {
            render_fit(&img, black_box(&mut dst), DST.0, DST.1, 0xff24_2424)
        }));
        // Idle as between frames, so that the workers go back to sleep.
        std::thread::sleep(Duration::from_millis(2));
    }
    report(name, times);
}

/// Redraws while zoomed and panned in every orientation, with and without
/// antialiasing.
fn views(width: u32, height: u32) {
    let img = Image {
        width,
        height,
        pixels: (0..width * height)
            .map(|i| 0xff40_80c0 ^ (i & 0x1f))
            .collect(),
        opaque: true,
    };
    let mut levels = Vec::new();
    let shrink = time(|| levels = shrink_levels(&img));
    let bytes: usize = levels.iter().map(|l| l.pixels.len() * 4).sum();
    println!(
        "-- {width}x{height}: shrink_levels {shrink:.1} ms, {} levels, {:.1} MB",
        levels.len(),
        bytes as f64 / 1e6
    );
    let mut dst = vec![0u32; (DST.0 * DST.1) as usize];
    for antialias in [true, false] {
        for zoom in [None, Some(0.3), Some(0.5), Some(1.0), Some(3.0), Some(45.0)] {
            // Upright and turned, each with and without mirroring.
            let mut times: [Vec<f64>; 2] = Default::default();
            let (mut worst, mut worst_at) = (0.0, 0);
            for orientation in 0..8 {
                let mut view = View::new(width, height, DST.0, DST.1);
                view.set_antialias(antialias);
                for _ in 0..orientation % 4 {
                    view.rotate_90();
                }
                if orientation >= 4 {
                    view.flip_horizontal();
                }
                if let Some(zoom) = zoom {
                    // Walk the steps from the fitted size.
                    for _ in 0..40 {
                        if view.zoom() < zoom - 1e-6 {
                            view.zoom_in();
                        } else if view.zoom() > zoom + 1e-6 {
                            view.zoom_out();
                        }
                    }
                }
                let mut these = Vec::new();
                for frame in 0..12 {
                    let direction = if frame < 6 { 1 } else { -1 };
                    view.pan(direction, direction);
                    let place = view.placement();
                    these.push(time(|| {
                        CpuRenderer.render(
                            &img,
                            &levels,
                            &place,
                            black_box(&mut dst),
                            DST.0,
                            DST.1,
                            0xff24_2424.into(),
                        )
                    }));
                    std::thread::sleep(Duration::from_millis(1));
                }
                these.sort_by(f64::total_cmp);
                if these[6] > worst {
                    (worst, worst_at) = (these[6], orientation);
                }
                times[orientation % 2].extend(these);
            }
            let zoom = zoom.map_or("fit".to_string(), |z| z.to_string());
            let aa = if antialias { "aa" } else { "nearest" };
            for (turned, t) in ["upright", "turned"].into_iter().zip(times) {
                report(&format!("{aa} zoom {zoom} {turned}"), t);
            }
            if worst > 8.0 {
                println!("   worst orientation {worst_at}: median {worst:.2} ms");
            }
        }
    }
}

/// An opaque picture and its levels.
fn large(width: u32, height: u32) -> (Image, Vec<Image>) {
    let img = Image {
        width,
        height,
        pixels: (0..width * height)
            .map(|i| 0xff40_80c0 ^ (i & 0x1f))
            .collect(),
        opaque: true,
    };
    let levels = shrink_levels(&img);
    (img, levels)
}

/// Frames at display rate, so that the workers and cores idle in between.
fn frames(
    name: &str,
    (img, levels): &(Image, Vec<Image>),
    mut view: View,
    mut step: impl FnMut(&mut View, usize),
) {
    let mut dst = vec![0u32; (DST.0 * DST.1) as usize];
    let mut times = Vec::new();
    for frame in 0..120 {
        step(&mut view, frame);
        let place = view.placement();
        times.push(time(|| {
            CpuRenderer.render(
                img,
                levels,
                &place,
                black_box(&mut dst),
                DST.0,
                DST.1,
                0xff24_2424.into(),
            )
        }));
        std::thread::sleep(Duration::from_millis(8));
    }
    report(name, times);
}

/// Pans over varying offsets and zooms around the fitted size, upright and
/// rotated: the redraws that have to stay within a 120 Hz frame.
fn redraws() {
    for (width, height) in [(12000, 8000), (4000, 3000)] {
        let source = large(width, height);
        for turned in [false, true] {
            let start = || {
                let mut view = View::new(width, height, DST.0, DST.1);
                if turned {
                    view.rotate_90();
                }
                view
            };
            let way = if turned { "rot90" } else { "upright" };
            for zoom in [0.3, 0.4, 0.5, 0.6, 0.7, 0.8] {
                let mut view = start();
                for _ in 0..40 {
                    if view.zoom() < zoom - 1e-6 {
                        view.zoom_in();
                    } else if view.zoom() > zoom + 1e-6 {
                        view.zoom_out();
                    }
                }
                let name = format!("{width} pan {zoom} {way}");
                frames(&name, &source, view, |view, frame| {
                    let turn = |n: usize| {
                        if (frame / n).is_multiple_of(2) {
                            1.0
                        } else {
                            -1.0
                        }
                    };
                    view.drag(37.0 * turn(30), 23.0 * turn(20));
                });
            }
            let name = format!("{width} zoom around fit {way}");
            frames(&name, &source, start(), |view, frame| {
                // Two steps each way from where it started.
                if matches!(frame % 8, 0 | 1 | 6 | 7) {
                    view.zoom_in();
                } else {
                    view.zoom_out();
                }
            });
        }
    }
}

fn main() {
    warm_up();
    if std::env::args_os().nth(1).is_some_and(|a| a == "redraws") {
        return redraws();
    }
    redraws();
    render("render 1:1 2880x1800", 2880, 1800, true);
    render("render 1:1 with alpha", 2880, 1800, false);
    render("render up 1440x900", 1440, 900, true);
    render("render down 4000x3000", 4000, 3000, true);
    render("render down 4000x3000 with alpha", 4000, 3000, false);
    render("render down 12000x8000", 12000, 8000, true);
    views(1200, 900);
    views(4000, 3000);
    views(12000, 8000);

    for list in std::env::args_os().skip(1) {
        let list = Path::new(&list);
        let text = std::fs::read_to_string(list).expect("cannot read list");
        let lines: Vec<&str> = text.lines().collect();
        let mut times: [Vec<f64>; 7] = Default::default();
        let mut failed = 0;
        for path in lines.iter().step_by((lines.len() / SAMPLE).max(1)) {
            let path = Path::new(path);
            // The first decode warms the page cache; time the second.
            if let Err(e) = decode_opened_file(path) {
                eprintln!("{}: {e}", path.display());
                failed += 1;
                continue;
            }
            let data = std::fs::read(path).expect("cannot read image");
            let format = sniff(&data).expect("decoded before");
            times[format as usize].push(time(|| decode_opened_bytes(&data)));
        }
        println!("-- decode, {} ({failed} failed)", list.display());
        for (format, t) in [
            Format::Png,
            Format::Jpeg,
            Format::Gif,
            Format::Webp,
            Format::Svg,
            Format::Avif,
            Format::Jxl,
        ]
        .into_iter()
        .zip(times)
        {
            report(&format!("decode {format}"), t);
        }
    }
}
