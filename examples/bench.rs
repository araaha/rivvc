//! cargo run --release --example bench -- LIST...
//! Each LIST is a file of image paths, one per line. Images are only read.

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use rivvc::decode::{Format, Image, decode_bytes, decode_file, sniff};
use rivvc::render::render_fit;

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

fn main() {
    render("render 1:1 2880x1800", 2880, 1800, true);
    render("render 1:1 with alpha", 2880, 1800, false);
    render("render up 1440x900", 1440, 900, true);
    render("render down 4000x3000", 4000, 3000, true);
    render("render down 4000x3000 with alpha", 4000, 3000, false);
    render("render down 12000x8000", 12000, 8000, true);

    for list in std::env::args_os().skip(1) {
        let list = Path::new(&list);
        let text = std::fs::read_to_string(list).expect("cannot read list");
        let lines: Vec<&str> = text.lines().collect();
        let mut times: [Vec<f64>; 7] = Default::default();
        let mut failed = 0;
        for path in lines.iter().step_by((lines.len() / SAMPLE).max(1)) {
            let path = Path::new(path);
            // The first decode warms the page cache; time the second.
            if let Err(e) = decode_file(path) {
                eprintln!("{}: {e}", path.display());
                failed += 1;
                continue;
            }
            let data = std::fs::read(path).expect("cannot read image");
            let format = sniff(&data).expect("decoded before");
            times[format as usize].push(time(|| decode_bytes(&data)));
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
