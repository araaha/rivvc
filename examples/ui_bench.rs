//! Times configuration loading, text renderer creation and status bar drawing.
//!
//! `cargo run --release --example ui_bench`
//!
//! Renderers are created in fresh processes, so that fontconfig is not already
//! loaded. All caches are in temporary directories.

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{env, fs, process};

use rivvc::bar::{self, BarData};
use rivvc::config::Config;
use rivvc::text::TextRenderer;

const RUNS: usize = 21;
const WIDTH: u32 = 2880;
const HEIGHT: u32 = 1800;
const SCALE: f64 = 2.0;

/// The TOML block in the documentation of the config module.
fn example_config() -> String {
    include_str!("../src/config.rs")
        .lines()
        .skip_while(|l| *l != "//! ```toml")
        .skip(1)
        .take_while(|l| *l != "//! ```")
        .map(|l| l.strip_prefix("//! ").unwrap_or("").to_owned() + "\n")
        .collect()
}

fn time<T>(f: impl FnOnce() -> T) -> (Duration, T) {
    let start = Instant::now();
    let value = black_box(f());
    (start.elapsed(), value)
}

fn report(name: &str, mut times: Vec<Duration>) {
    times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!(
        "{name:<28} median {:9.4} ms  (min {:.4}, max {:.4}, n={})",
        ms(times[times.len() / 2]),
        ms(times[0]),
        ms(times[times.len() - 1]),
        times.len()
    );
}

fn renderer(family: &str, size: f32, cache: &Path) -> TextRenderer {
    TextRenderer::with_cache_dir(family, size, Some(cache)).expect("a font")
}

/// Creates one renderer and prints the nanoseconds it took.
fn child(cache: &Path) {
    let font = Config::default().font;
    let (elapsed, _text) = time(|| renderer(&font.family, font.size, cache));
    println!("{}", elapsed.as_nanos());
}

fn spawn(cache: &Path) -> Duration {
    let out = Command::new(env::current_exe().expect("own path"))
        .arg("child")
        .arg(cache)
        .output()
        .expect("child process");
    assert!(out.status.success(), "child failed");
    let text = String::from_utf8_lossy(&out.stdout);
    Duration::from_nanos(text.trim().parse().expect("a time"))
}

fn main() {
    let args: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    if let [mode, cache] = &args[..]
        && mode.as_os_str() == "child"
    {
        return child(cache);
    }

    let temp = env::temp_dir().join(format!("rivvc-ui-bench-{}", process::id()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp).expect("temp dir");

    let text = example_config();
    let file = temp.join("config.toml");
    fs::write(&file, &text).expect("config file");
    let (config, warnings) = Config::load_from(&file);
    assert!(warnings.is_empty(), "{warnings:?}");

    let runs = |f: &dyn Fn()| (0..RUNS * 5).map(|_| time(f).0).collect();
    report(
        "config load_from",
        runs(&|| drop(black_box(Config::load_from(&file)))),
    );
    report(
        "config parse",
        runs(&|| drop(black_box(Config::parse(black_box(&text))))),
    );

    let cold = (0..RUNS)
        .map(|i| spawn(&temp.join(format!("cold-{i}"))))
        .collect();
    report("renderer cold (fontconfig)", cold);
    let warm_dir = temp.join("warm");
    spawn(&warm_dir);
    report(
        "renderer warm (cached path)",
        (0..RUNS).map(|_| spawn(&warm_dir)).collect(),
    );

    let data = BarData {
        mode: "viewer",
        name: "holiday-photograph-0042.jpeg",
        path: "/pictures/holiday/holiday-photograph-0042.jpeg",
        index: 41,
        count: 1234,
        dimensions: Some((6000, 4000)),
        scale: Some(0.45),
        marks: 3,
        keys: "12g",
        ..BarData::default()
    };
    // Filled, so that the first draw does not pay for page faults.
    let mut buf = vec![0xff00_0000u32; (WIDTH * HEIGHT) as usize];
    let mut draw = |text: &mut TextRenderer| {
        time(|| {
            bar::draw(
                text,
                &mut buf,
                WIDTH,
                HEIGHT,
                WIDTH,
                SCALE,
                &config.bar,
                &data,
            )
        })
        .0
    };
    let (mut first, mut warm) = (Vec::new(), Vec::new());
    for _ in 0..RUNS {
        let mut text = renderer(&config.font.family, config.font.size, &warm_dir);
        first.push(draw(&mut text));
        warm.extend((0..50).map(|_| draw(&mut text)));
    }
    report("bar first draw", first);
    report("bar warm draw", warm);

    let _ = fs::remove_dir_all(&temp);
}
