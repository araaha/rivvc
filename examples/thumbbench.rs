//! cargo run --release --example thumbbench -- LIST CACHE_DIR [COUNT]
//! LIST is a file of image paths, one per line. Images are only read. Thumbnails
//! COUNT of them (default all) with a fresh scheduler; run it twice on an empty
//! CACHE_DIR for cold and cached timings.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rivvc::thumb::{Background, Config, Direction, Item, Scheduler, View};

/// Cells on the first screen.
const PAGE: usize = 70;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [list, cache, rest @ ..] = &args[..] else {
        eprintln!("usage: thumbbench LIST CACHE_DIR [COUNT]");
        std::process::exit(2);
    };
    let count = rest
        .first()
        .map(|n| n.to_str().and_then(|n| n.parse().ok()).expect("bad count"));
    let text = std::fs::read_to_string(Path::new(list)).expect("cannot read list");
    let items: Vec<Item> = text
        .lines()
        .take(count.unwrap_or(usize::MAX))
        .enumerate()
        .map(|(i, line)| Item {
            id: i as u64,
            path: PathBuf::from(line),
        })
        .collect();
    let total = items.len();
    let cached = Path::new(cache).join("index").exists();

    let start = Instant::now();
    let scheduler = Scheduler::new(Config {
        cache_dir: Some(PathBuf::from(cache)),
        background: Background::Folder,
        ..Config::default()
    })
    .expect("cannot start the scheduler");
    let view = |from: usize| View {
        visible: from..(from + PAGE).min(total),
        cursor: from,
        direction: Direction::Forward,
    };
    scheduler.set_items(items);
    scheduler.set_view(view(0));

    let page = PAGE.min(total);
    let mut visible = HashSet::new();
    let mut first_page = None;
    let (mut delivered, mut failed, mut on_demand) = (0, 0, 0);
    loop {
        let idle = scheduler.is_idle();
        let batch = scheduler.take();
        delivered += batch.ready.len();
        failed += batch.failed.len();
        on_demand += batch.on_demand.len();
        let ids = batch.ready.iter().map(|r| r.0);
        visible.extend(
            ids.chain(batch.failed.iter().map(|f| f.0))
                .chain(batch.on_demand.iter().copied())
                .filter(|&id| id < page as u64),
        );
        if first_page.is_none() && visible.len() == page {
            first_page = Some(start.elapsed());
        }
        if idle {
            break;
        }
        let mut poll = libc::pollfd {
            fd: scheduler.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut poll, 1, 100) };
    }
    let all = start.elapsed();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!(
        "{}: first {page} in {:.1} ms, all {total} in {:.1} ms; {delivered} delivered, {failed} failed, {on_demand} not rendered, {} MB in memory",
        if cached { "cached" } else { "cold" },
        ms(first_page.unwrap_or(all)),
        ms(all),
        scheduler.memory_used() >> 20,
    );

    // What a scroll step costs the caller, with workers rescanning meanwhile.
    let mut steps: Vec<f64> = (1..200)
        .map(|i| {
            let t = Instant::now();
            scheduler.set_view(view(i * 7 % total.saturating_sub(PAGE).max(1)));
            ms(t.elapsed())
        })
        .collect();
    steps.sort_by(f64::total_cmp);
    println!(
        "set_view: median {:.3} ms, max {:.3} ms",
        steps[steps.len() / 2],
        steps[steps.len() - 1]
    );
}
