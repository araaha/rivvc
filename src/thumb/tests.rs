use std::fs::{self, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use super::cache::RECORD;
use super::sched::Plan;
use super::*;

/// A fresh directory, removed again on drop.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rivvc-thumb-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn image(width: u32, height: u32, argb: u32) -> Image {
    Image {
        width,
        height,
        pixels: vec![argb; (width * height) as usize],
        opaque: argb >> 24 == 0xff,
    }
}

/// Hard to compress, for filling the cache.
fn noise(seed: u32) -> Image {
    let mut img = image(320, 320, 0xff00_0000);
    let mut x = seed | 1;
    for p in &mut img.pixels {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *p = 0xff00_0000 | x;
    }
    img
}

fn key(n: u64) -> Stamp {
    Stamp {
        dev: 1,
        ino: n,
        mtime_ns: 5,
        size: 10,
    }
}

fn near(a: u32, b: u32) -> bool {
    a.to_le_bytes()
        .iter()
        .zip(b.to_le_bytes())
        .all(|(&a, b)| a.abs_diff(b) <= 4)
}

fn files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with(prefix))
        .collect()
}

fn data_file(dir: &Path) -> PathBuf {
    let all = files(dir, "thumbs.");
    assert_eq!(all.len(), 1, "{all:?}");
    all[0].clone()
}

fn used(dir: &Path) -> u64 {
    fs::metadata(dir.join("index")).unwrap().len() + fs::metadata(data_file(dir)).unwrap().len()
}

#[test]
fn round_trip_reopen_and_keys() {
    let tmp = Temp::new();
    let dir = tmp.join("a/cache");
    let cache = DiskCache::open(&dir, 8).unwrap();
    assert!(cache.get(&key(1)).is_none());
    let opaque = image(320, 200, 0xff30_80d0);
    let alpha = image(100, 40, 0x8040_2010);
    cache.put(&key(1), &opaque).unwrap();
    cache.put(&key(2), &alpha).unwrap();
    for cache in [cache, DiskCache::open(&dir, 8).unwrap()] {
        for (k, want) in [(1, &opaque), (2, &alpha)] {
            let got = cache.get(&key(k)).unwrap();
            assert_eq!((got.width, got.height), (want.width, want.height));
            assert_eq!(got.opaque, want.opaque);
            for (&g, &w) in got.pixels.iter().zip(&want.pixels) {
                assert!(near(g, w), "{g:08x} {w:08x}");
                let [b, g, r, a] = g.to_le_bytes();
                assert!(b <= a && g <= a && r <= a);
            }
        }
        for changed in [
            Stamp {
                mtime_ns: 6,
                ..key(1)
            },
            Stamp { size: 11, ..key(1) },
            Stamp { dev: 2, ..key(1) },
        ] {
            assert!(cache.get(&changed).is_none());
        }
    }
    assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    for file in files(&dir, "") {
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
    }
}

#[test]
fn limit_zero_and_oversized() {
    let tmp = Temp::new();
    let off = DiskCache::open(&tmp.join("off"), 0).unwrap();
    off.put(&key(1), &noise(1)).unwrap();
    assert!(off.get(&key(1)).is_none());
    assert!(!tmp.join("off").exists());
    // 1 MB holds these, but nothing near its size: no compaction loop.
    let cache = DiskCache::open(&tmp.join("on"), 1).unwrap();
    let mut big = noise(3);
    (big.width, big.height) = (2000, 2000);
    big.pixels = noise(3).pixels.repeat(40)[..4_000_000].to_vec();
    cache.put(&key(1), &big).unwrap();
    assert!(cache.get(&key(1)).is_none());
}

#[test]
fn compaction_keeps_recent_and_is_seen_by_others() {
    let tmp = Temp::new();
    let dir = tmp.0.as_path();
    let writer = DiskCache::open(dir, 1).unwrap();
    let reader = DiskCache::open(dir, 1).unwrap();
    writer.put(&key(0), &noise(1)).unwrap();
    assert!(reader.contains(&key(0)));
    let first = data_file(dir);
    // An orphan and a stale temporary file.
    fs::write(dir.join("thumbs.0.data"), "x").unwrap();
    fs::write(dir.join("index.tmp"), "x").unwrap();
    for n in 1..40 {
        writer.put(&key(n), &noise(n as u32 * 7)).unwrap();
    }
    assert!(data_file(dir) != first);
    assert!(files(dir, "index.tmp").is_empty());
    assert!(used(dir) <= 1 << 20);
    assert!(writer.get(&key(0)).is_none());
    // The reader notices the replacement on a miss.
    assert!(reader.get(&key(39)).is_some());
    assert!(reader.get(&key(0)).is_none());
    reader.put(&key(100), &noise(5)).unwrap();
    assert!(writer.get(&key(100)).is_some());
}

#[test]
fn superseded_keys_are_dropped() {
    let tmp = Temp::new();
    let cache = DiskCache::open(&tmp.0, 1).unwrap();
    for mtime_ns in 0..60 {
        let stamp = Stamp { mtime_ns, ..key(1) };
        cache.put(&stamp, &noise(mtime_ns as u32)).unwrap();
        assert!(cache.get(&stamp).is_some());
    }
    assert!(used(&tmp.0) <= 1 << 20);
}

fn filled(dir: &Path) -> DiskCache {
    let cache = DiskCache::open(dir, 8).unwrap();
    for n in 0..4 {
        cache.put(&key(n), &noise(n as u32)).unwrap();
    }
    cache
}

/// After damage nothing panics, hits are right, and writing works again.
fn check_damaged(dir: &Path, what: &str) {
    let cache = DiskCache::open(dir, 8).unwrap();
    for n in 0..4 {
        if let Some(img) = cache.get(&key(n)) {
            assert_eq!((img.width, img.height), (320, 320), "{what}");
        }
    }
    for n in [0, 9] {
        cache.put(&key(n), &noise(n as u32)).unwrap();
        assert!(cache.get(&key(n)).is_some(), "{what}");
        let other = DiskCache::open(dir, 8).unwrap();
        assert!(other.get(&key(n)).is_some(), "{what}");
    }
}

type Damage = (&'static str, fn(&Path));

#[test]
fn damage_is_never_fatal() {
    let damage: &[Damage] = &[
        ("empty index", |d| fs::write(d.join("index"), "").unwrap()),
        ("short header", |d| truncate(&d.join("index"), 17)),
        ("bad header", |d| scribble(&d.join("index"), 0, 8)),
        ("bad version", |d| scribble(&d.join("index"), 8, 4)),
        ("bad generation", |d| scribble(&d.join("index"), 16, 8)),
        ("first record", |d| scribble(&d.join("index"), RECORD, 40)),
        ("lengths", |d| scribble(&d.join("index"), RECORD + 4, 8)),
        ("last record", |d| {
            scribble(&d.join("index"), 4 * RECORD, 70)
        }),
        ("torn tail", |d| truncate(&d.join("index"), 4 * RECORD + 33)),
        ("garbage index", |d| {
            fs::write(
                d.join("index"),
                noise(1).pixels[..999]
                    .iter()
                    .map(|&p| p as u8)
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        }),
        ("data bytes", |d| scribble(&data_file(d), 100, 200)),
        ("short data", |d| truncate(&data_file(d), 50)),
        ("no data", |d| fs::remove_file(data_file(d)).unwrap()),
        ("index is a directory", |d| {
            fs::remove_file(d.join("index")).unwrap();
            fs::create_dir(d.join("index")).unwrap();
        }),
        ("index is a symlink", |d| {
            fs::remove_file(d.join("index")).unwrap();
            std::os::unix::fs::symlink("/dev/zero", d.join("index")).unwrap();
        }),
        ("lock is a directory", |d| {
            fs::remove_file(d.join("lock")).unwrap();
            fs::create_dir(d.join("lock")).unwrap();
        }),
        ("index.tmp is a directory", |d| {
            fs::write(d.join("index"), "junk").unwrap();
            fs::create_dir(d.join("index.tmp")).unwrap();
        }),
    ];
    for (what, f) in damage {
        let tmp = Temp::new();
        drop(filled(&tmp.0));
        f(&tmp.0);
        check_damaged(&tmp.0, what);
    }
}

fn truncate(path: &Path, len: u64) {
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(len)
        .unwrap();
}

fn scribble(path: &Path, at: u64, len: usize) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.write_all_at(&vec![0xff; len], at).unwrap();
}

#[test]
fn torn_record_is_padded_over() {
    let tmp = Temp::new();
    drop(filled(&tmp.0));
    truncate(&tmp.join("index"), 4 * RECORD + 33);
    let cache = DiskCache::open(&tmp.0, 8).unwrap();
    cache.put(&key(7), &noise(7)).unwrap();
    assert_eq!(fs::metadata(tmp.join("index")).unwrap().len(), 6 * RECORD);
    let other = DiskCache::open(&tmp.0, 8).unwrap();
    assert!([0, 1, 2, 7].iter().all(|&n| other.get(&key(n)).is_some()));
    assert!(other.get(&key(3)).is_none());
}

/// Run by `concurrent_processes` in child processes only.
#[test]
fn child_writer() {
    let Some(dir) = std::env::var_os("RIVVC_TEST_CHILD_DIR") else {
        return;
    };
    let base: u64 = std::env::var("RIVVC_TEST_CHILD_BASE")
        .unwrap()
        .parse()
        .unwrap();
    let limit = std::env::var("RIVVC_TEST_CHILD_LIMIT")
        .unwrap()
        .parse()
        .unwrap();
    let cache = DiskCache::open(Path::new(&dir), limit).unwrap();
    for n in base..base + 30 {
        cache.put(&key(n), &noise(n as u32)).unwrap();
    }
}

#[test]
fn concurrent_processes() {
    // Without and with compaction racing.
    for limit in [64, 1] {
        let tmp = Temp::new();
        let children: Vec<_> = (0..4)
            .map(|i| {
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "thumb::tests::child_writer"])
                    .env("RIVVC_TEST_CHILD_DIR", &tmp.0)
                    .env("RIVVC_TEST_CHILD_BASE", (i * 100).to_string())
                    .env("RIVVC_TEST_CHILD_LIMIT", limit.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for mut child in children {
            assert!(child.wait().unwrap().success());
        }
        let cache = DiskCache::open(&tmp.0, limit).unwrap();
        let hits = (0..4)
            .flat_map(|i| i * 100..i * 100 + 30)
            .filter(|&n| cache.get(&key(n)).is_some())
            .count();
        if limit == 64 {
            assert_eq!(hits, 120);
        } else {
            assert!(hits > 0 && used(&tmp.0) <= 1 << 20, "{hits}");
        }
        assert_eq!(files(&tmp.0, "thumbs.").len(), 1);
    }
}

#[test]
fn default_directory() {
    let dir = |x: Option<&str>, h: Option<&str>| cache_dir(x.map(Into::into), h.map(Into::into));
    assert_eq!(dir(Some("/x"), Some("/h")), Some("/x/rivvc".into()));
    assert_eq!(dir(Some("x"), Some("/h")), Some("/h/.cache/rivvc".into()));
    assert_eq!(dir(None, None), None);
}

#[test]
fn never_enlarged() {
    let small = image(10, 7, 0x8040_2010);
    assert_eq!(thumbnail(&small), small);
    let wide = thumbnail(&image(1000, 500, 0x8040_2010));
    assert_eq!((wide.width, wide.height, wide.opaque), (320, 160, false));
    assert!(wide.pixels.iter().all(|&p| p == 0x8040_2010));
}

#[test]
fn scaled_jpeg() {
    let (color, _) = super::jpeg::encode(&image(320, 200, 0xff30_80d0)).unwrap();
    for (min, size) in [
        (1, (40, 25)),
        (100, (120, 75)),
        (320, (320, 200)),
        (999, (320, 200)),
    ] {
        let img = crate::decode::decode_bytes_thumb(&color, min).unwrap();
        assert_eq!((img.width, img.height), size, "{min}");
        assert!(img.pixels.iter().all(|&p| near(p, 0xff30_80d0)));
    }
}

fn order(plan: &Plan) -> Vec<usize> {
    (0..).map_while(|k| plan.at(k)).collect()
}

fn view(visible: std::ops::Range<usize>, cursor: usize, direction: Direction) -> View {
    View {
        visible,
        cursor,
        direction,
    }
}

#[test]
fn priority_order() {
    let v = view(6..9, 6, Direction::Forward);
    let plan = |b| order(&Plan::new(16, &v, b));
    assert_eq!(plan(Background::Off), [6, 7, 8]);
    assert_eq!(plan(Background::Nearby), [6, 7, 8, 9, 10, 11, 5, 4, 3]);
    assert_eq!(
        plan(Background::Folder),
        [6, 7, 8, 9, 10, 11, 5, 4, 3, 12, 2, 13, 1, 14, 0, 15]
    );
    let back = view(6..9, 7, Direction::Backward);
    assert_eq!(
        order(&Plan::new(13, &back, Background::Folder)),
        [7, 8, 6, 5, 4, 3, 9, 10, 11, 2, 12, 1, 0]
    );
    // Every index exactly once, whatever the view.
    for len in 0..12 {
        for start in 0..13 {
            for end in start..14 {
                for direction in [Direction::Forward, Direction::Backward] {
                    let v = view(start..end, start + 1, direction);
                    let mut all = order(&Plan::new(len, &v, Background::Folder));
                    all.sort_unstable();
                    // An empty view has no pages, but the rest is still done.
                    assert_eq!(all, (0..len).collect::<Vec<_>>(), "{len} {v:?}");
                }
            }
        }
    }
}

/// Numbered image files; JPEG content, which the sniffer goes by.
fn folder(tmp: &Temp, n: usize) -> Vec<Item> {
    (0..n)
        .map(|i| {
            let path = tmp.join(&format!("{i}.jpg"));
            let (color, _) = super::jpeg::encode(&image(400, 400, 0xff30_80d0)).unwrap();
            fs::write(&path, color).unwrap();
            Item { id: i as u64, path }
        })
        .collect()
}

fn scheduler(cache: Option<PathBuf>, memory_mb: u64, background: Background) -> Scheduler {
    Scheduler::new(Config {
        cache_dir: cache,
        cache_limit_mb: 64,
        memory_limit_mb: memory_mb,
        background,
    })
    .unwrap()
}

/// Waits on the eventfd until the scheduler is idle and returns everything.
fn drain(s: &Scheduler) -> Batch {
    let mut all = Batch::default();
    let start = Instant::now();
    loop {
        let idle = s.is_idle();
        let batch = s.take();
        all.ready.extend(batch.ready);
        all.failed.extend(batch.failed);
        all.on_demand.extend(batch.on_demand);
        if idle {
            return all;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "stuck");
        let mut poll = libc::pollfd {
            fd: s.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut poll, 1, 100) };
    }
}

fn ids(batch: &Batch) -> Vec<u64> {
    let mut ids: Vec<u64> = batch.ready.iter().map(|r| r.0).collect();
    ids.sort_unstable();
    ids
}

fn readable(s: &Scheduler) -> bool {
    let mut poll = libc::pollfd {
        fd: s.fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut poll, 1, 0) == 1 }
}

#[test]
fn delivers_through_eventfd_and_fills_the_cache() {
    let tmp = Temp::new();
    let items = folder(&tmp, 40);
    let cache = tmp.join("cache");
    for _ in 0..2 {
        let s = scheduler(Some(cache.clone()), 64, Background::Folder);
        assert!(!readable(&s));
        s.set_items(items.clone());
        s.set_view(view(0..10, 0, Direction::Forward));
        let batch = drain(&s);
        assert_eq!(ids(&batch), (0..40).collect::<Vec<_>>());
        assert!(batch.failed.is_empty());
        assert!(!readable(&s));
        assert_eq!(batch.ready[0].1.width, 320);
        assert!(s.get(39).is_some());
        drop(s);
        let disk = DiskCache::open(&cache, 64).unwrap();
        for item in &items {
            assert!(disk.contains(&Stamp::of(&item.path).unwrap()));
        }
    }
    // Reordering keeps what there is; nothing is delivered again.
    let s = scheduler(None, 64, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..10, 0, Direction::Forward));
    drain(&s);
    s.set_items(items.iter().rev().take(20).cloned().collect());
    assert!(drain(&s).ready.is_empty());
    assert!(s.get(39).is_some() && s.get(0).is_none());
}

#[test]
fn memory_budget_pins_the_visible() {
    let tmp = Temp::new();
    let items = folder(&tmp, 30);
    // 1 MB holds two thumbnails of 400 KB.
    for background in [Background::Folder, Background::Nearby] {
        let cache = tmp.join(&format!("cache-{background:?}"));
        let s = scheduler(Some(cache.clone()), 1, background);
        s.set_items(items.clone());
        s.set_view(view(10..16, 10, Direction::Forward));
        drain(&s);
        assert!((10..16).all(|i| s.get(i).is_some()));
        assert_eq!(s.memory_used() / 400_000, 6);
        // Scrolling lets go of the old ones.
        s.set_view(view(20..21, 20, Direction::Forward));
        drain(&s);
        assert!(s.get(20).is_some() && s.get(21).is_some());
        assert!(s.memory_used() <= 1 << 20);
        // Settled: looking again brings nothing new.
        s.set_view(view(20..21, 20, Direction::Backward));
        drain(&s);
        s.set_view(view(20..21, 20, Direction::Forward));
        drain(&s);
        s.set_view(view(20..21, 20, Direction::Forward));
        assert!(drain(&s).ready.is_empty());
        drop(s);
        let disk = DiskCache::open(&cache, 64).unwrap();
        let stored = items
            .iter()
            .filter(|i| disk.contains(&Stamp::of(&i.path).unwrap()))
            .count();
        if background == Background::Folder {
            assert_eq!(stored, 30, "the rest only fills the disk cache");
        }
    }
    let s = scheduler(None, 0, Background::Off);
    s.set_items(items);
    s.set_view(view(0..3, 0, Direction::Forward));
    assert_eq!(ids(&drain(&s)), [0, 1, 2]);
}

#[test]
fn failures_are_remembered_until_the_file_changes() {
    let tmp = Temp::new();
    let mut items = folder(&tmp, 3);
    fs::write(&items[1].path, "not an image").unwrap();
    items.push(Item {
        id: 9,
        path: tmp.join("missing"),
    });
    let s = scheduler(Some(tmp.join("cache")), 64, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..4, 0, Direction::Forward));
    let batch = drain(&s);
    assert_eq!(ids(&batch), [0, 2]);
    let mut failed: Vec<u64> = batch.failed.iter().map(|f| f.0).collect();
    failed.sort_unstable();
    assert_eq!(failed, [1, 9]);
    assert!(s.is_failed(1) && !s.is_failed(0));
    for start in [1, 0] {
        s.set_view(view(start..4, start, Direction::Forward));
        assert!(drain(&s).failed.is_empty());
    }
    // The same contents under a new id fail at once, without a second decode.
    fs::copy(&items[0].path, &items[1].path).unwrap();
    let file = OpenOptions::new().write(true).open(&items[1].path).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(5))
        .unwrap();
    s.invalidate(1);
    assert_eq!(ids(&drain(&s)), [1]);
    assert!(!s.is_failed(1));
}

#[test]
fn invalidate_delivers_the_new_contents() {
    let tmp = Temp::new();
    let items = folder(&tmp, 1);
    let s = scheduler(Some(tmp.join("cache")), 64, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..1, 0, Direction::Forward));
    drain(&s);
    let (color, _) = super::jpeg::encode(&image(200, 100, 0xff00_0000)).unwrap();
    fs::write(&items[0].path, color).unwrap();
    s.invalidate(0);
    let batch = drain(&s);
    assert_eq!(batch.ready.len(), 1);
    assert_eq!(
        (batch.ready[0].1.width, batch.ready[0].1.height),
        (200, 100)
    );
}

#[test]
fn offered_images_are_used_and_stored() {
    let tmp = Temp::new();
    // Not decodable, so only the offer can produce a thumbnail.
    let path = tmp.join("x");
    fs::write(&path, "opaque to us").unwrap();
    let cache = tmp.join("cache");
    let s = scheduler(Some(cache.clone()), 64, Background::Off);
    s.set_items(vec![Item {
        id: 3,
        path: path.clone(),
    }]);
    let stamp = Stamp::of(&path).unwrap();
    s.offer(3, Arc::new(image(640, 640, 0xff30_80d0)), stamp);
    let batch = drain(&s);
    assert_eq!(ids(&batch), [3]);
    assert_eq!(batch.ready[0].1.width, 320);
    // A stale stamp is ignored.
    s.invalidate(3);
    let old = Stamp {
        mtime_ns: 1,
        ..stamp
    };
    s.offer(3, Arc::new(image(9, 9, 0xff30_80d0)), old);
    assert!(drain(&s).ready.is_empty());
    drop(s);
    let disk = DiskCache::open(&cache, 64).unwrap();
    assert!(disk.contains(&stamp) && !disk.contains(&old));
}

#[test]
fn unusable_cache_dir_and_prompt_shutdown() {
    let tmp = Temp::new();
    let items = folder(&tmp, 50);
    fs::write(tmp.join("file"), "").unwrap();
    let s = scheduler(Some(tmp.join("file/cache")), 64, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..5, 0, Direction::Forward));
    assert_eq!(drain(&s).ready.len(), 50);
    let s = scheduler(None, 64, Background::Folder);
    s.set_items(items);
    s.set_view(view(0..5, 0, Direction::Forward));
    let t = Instant::now();
    drop(s);
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_locked_cache_holds_up_neither_thumbnails_nor_shutdown() {
    let tmp = Temp::new();
    let items = folder(&tmp, 20);
    let cache = tmp.join("cache");
    let s = scheduler(Some(cache.clone()), 64, Background::Folder);
    let lock = OpenOptions::new()
        .write(true)
        .open(cache.join("lock"))
        .unwrap();
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    s.set_items(items.clone());
    s.set_view(view(0..5, 0, Direction::Forward));
    let start = Instant::now();
    let mut ready = 0;
    while ready < 20 {
        ready += s.take().ready.len();
        assert!(start.elapsed() < Duration::from_secs(30), "stuck");
        std::thread::sleep(Duration::from_millis(1));
    }
    // The writes are still to be done.
    assert!(!s.is_idle());
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
    drain(&s);
    let disk = DiskCache::open(&cache, 64).unwrap();
    for item in &items {
        assert!(disk.contains(&Stamp::of(&item.path).unwrap()));
    }
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    s.set_items(folder(&tmp, 20));
    s.invalidate(0);
    std::thread::sleep(Duration::from_millis(100));
    let at = Instant::now();
    drop(s);
    assert!(at.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_failed_write_is_not_decoded_again() {
    let tmp = Temp::new();
    let items = folder(&tmp, 30);
    let cache = tmp.join("cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("lock"), "").unwrap();
    let mode = |m| fs::set_permissions(&cache, fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    let s = scheduler(Some(cache.clone()), 1, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..2, 0, Direction::Forward));
    assert!(drain(&s).failed.is_empty());
    // Loading any of these again would now fail.
    for item in &items[10..] {
        fs::write(&item.path, "junk").unwrap();
    }
    s.set_view(view(0..2, 0, Direction::Backward));
    let failed = drain(&s).failed;
    mode(0o700);
    assert!(failed.is_empty(), "{failed:?}");
    assert!(files(&cache, "index").is_empty());
}

#[test]
fn a_removed_cache_is_recreated() {
    let tmp = Temp::new();
    let dir = tmp.join("cache");
    let cache = DiskCache::open(&dir, 8).unwrap();
    cache.put(&key(1), &noise(1)).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    cache.put(&key(2), &noise(2)).unwrap();
    assert!(cache.get(&key(2)).is_some());
    // A replaced lock file is the one that gets locked.
    fs::remove_file(dir.join("lock")).unwrap();
    let lock = fs::File::create(dir.join("lock")).unwrap();
    // SAFETY: a valid descriptor.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    std::thread::scope(|scope| {
        let put = scope.spawn(|| cache.put(&key(3), &noise(3)).unwrap());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!put.is_finished());
        // SAFETY: a valid descriptor.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
    });
    assert!(cache.get(&key(3)).is_some());
}

#[test]
fn svg_gets_a_placeholder_and_is_neither_rendered_nor_stored() {
    let tmp = Temp::new();
    let mut items = folder(&tmp, 1);
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'/>";
    let path = tmp.join("a.svg");
    fs::write(&path, svg).unwrap();
    items.push(Item { id: 1, path });
    let cache = tmp.join("cache");
    let s = scheduler(Some(cache.clone()), 64, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..2, 0, Direction::Forward));
    let batch = drain(&s);
    assert_eq!(ids(&batch), [0]);
    assert_eq!(batch.on_demand, [1]);
    assert!(batch.failed.is_empty());
    assert!(s.is_on_demand(1) && !s.is_failed(1) && !s.is_on_demand(0));
    assert!(s.get(1).is_none());
    // Not tried again, and still known after reordering and renaming.
    let renamed = tmp.join("b.svg");
    fs::rename(&items[1].path, &renamed).unwrap();
    items[1].path = renamed;
    items.reverse();
    s.set_items(items.clone());
    assert!(s.is_on_demand(1));
    s.set_view(view(0..2, 1, Direction::Backward));
    assert!(drain(&s).on_demand.is_empty());
    // Opened and handed in by the viewer, it gets a thumbnail.
    let stamp = Stamp::of(&items[0].path).unwrap();
    let other = scheduler(None, 64, Background::Folder);
    other.set_items(items.clone());
    other.set_view(view(0..2, 0, Direction::Forward));
    drain(&other);
    other.offer(1, Arc::new(image(8, 8, 0xff30_80d0)), stamp);
    assert_eq!(ids(&drain(&other)), [1]);
    assert!(!other.is_on_demand(1));
    drop(s);
    let disk = DiskCache::open(&cache, 64).unwrap();
    assert!(!disk.contains(&stamp));
    drop(disk);
    // Changed into something else, it is loaded.
    let s = scheduler(None, 64, Background::Folder);
    s.set_items(items.clone());
    s.set_view(view(0..2, 0, Direction::Forward));
    drain(&s);
    fs::copy(&items[1].path, &items[0].path).unwrap();
    s.invalidate(1);
    assert!(!s.is_on_demand(1));
    assert_eq!(ids(&drain(&s)), [1]);
}

#[allow(dead_code, clippy::duplicate_mod)]
#[path = "../decode/tests/system_fixtures.rs"]
mod fixtures;

/// Many AVIF, JPEG XL and SVG files, some broken: the workers start no threads
/// of the libraries' own, the budget holds, SVG files get placeholders and are
/// not stored. Runs itself in a new process, to count only its own threads.
#[test]
fn many_modern_and_svg_files_stay_within_bounds() {
    const NAME: &str = "thumb::tests::many_modern_and_svg_files_stay_within_bounds";
    const CHILD: &str = "RIVVC_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--quiet", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let kinds: [(&str, &[u8]); 6] = [
        ("avif", fixtures::AVIF_QUAD),
        ("jxl", fixtures::JXL_QUAD),
        ("svg", fixtures::SVG_QUAD),
        ("avif", &fixtures::AVIF_QUAD[..60]),
        ("jxl", b"\xff\x0a garbage"),
        ("svgz", fixtures::SVGZ_QUAD),
    ];
    for data in [fixtures::AVIF_QUAD, fixtures::JXL_QUAD] {
        if matches!(
            crate::decode::decode_bytes(data),
            Err(crate::decode::DecodeError::Unavailable(..))
        ) {
            eprintln!("skipped: a decoder library is missing");
            return;
        }
    }
    let tmp = Temp::new();
    const COUNT: usize = 600;
    let items: Vec<Item> = (0..COUNT)
        .map(|i| {
            let (ext, data) = kinds[i % kinds.len()];
            let path = tmp.join(&format!("{i}.{ext}"));
            fs::write(&path, data).unwrap();
            Item { id: i as u64, path }
        })
        .collect();
    // Threads that are not exiting (PF_EXITING = 4).
    let threads = || {
        let tasks = fs::read_dir("/proc/self/task").unwrap();
        tasks
            .filter(|task| {
                let stat = task.as_ref().unwrap().path().join("stat");
                fs::read_to_string(stat).is_ok_and(|stat| {
                    let fields = stat.rsplit_once(')').unwrap().1;
                    let flags = fields.split_whitespace().nth(6).unwrap();
                    flags.parse::<u64>().unwrap() & 4 == 0
                })
            })
            .count()
    };
    let cache = tmp.join("cache");
    let s = scheduler(Some(cache.clone()), 1, Background::Folder);
    let started = threads();
    s.set_items(items.clone());
    let (mut ready, mut failed, mut on_demand) = (Vec::new(), Vec::new(), Vec::new());
    let mut most = 0;
    for page in 0..COUNT / 30 {
        let at = page * 30;
        s.set_view(view(at..at + 30, at, Direction::Forward));
        let start = Instant::now();
        loop {
            most = most.max(threads());
            let idle = s.is_idle();
            let batch = s.take();
            ready.extend(batch.ready.into_iter().map(|r| r.0));
            failed.extend(batch.failed.into_iter().map(|f| f.0));
            on_demand.extend(batch.on_demand);
            // 1 MB, which what is on screen may not be pushed out of.
            assert!(s.memory_used() <= 1 << 20, "{}", s.memory_used());
            if idle {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "stuck");
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    assert!(most <= started, "{most} threads, {started} at the start");
    for list in [&mut ready, &mut failed, &mut on_demand] {
        list.sort_unstable();
        list.dedup();
    }
    let of = |kinds: [usize; 2]| -> Vec<u64> {
        (0..COUNT as u64)
            .filter(|&i| kinds.contains(&(i as usize % 6)))
            .collect()
    };
    assert_eq!(ready, of([0, 1]));
    assert_eq!(failed, of([3, 4]));
    assert_eq!(on_demand, of([2, 5]));
    drop(s);
    let disk = DiskCache::open(&cache, 64).unwrap();
    for item in &items {
        let kind = item.id as usize % 6;
        let stored = disk.contains(&Stamp::of(&item.path).unwrap());
        assert_eq!(stored, kind < 2, "{}", item.path.display());
    }
}
