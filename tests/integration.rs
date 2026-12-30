//! Order, saved order, renaming and thumbnails used together.

mod common;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use rivvc::decode::Image;
use rivvc::files::natural_cmp;
use rivvc::order::model::Model;
use rivvc::order::{rename, saved};
use rivvc::thumb::{Background, Config, DiskCache, Scheduler, Stamp, thumbnail};

// ---- order, save, rename ----

fn entry(meta: &fs::Metadata, name: OsString) -> saved::Entry {
    saved::Entry {
        ino: meta.ino(),
        size: meta.len(),
        mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
        name,
    }
}

/// The image files of a folder in natural order, as the viewer would list them.
fn listing(folder: &Path) -> Vec<saved::Entry> {
    let mut all: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| !e.file_name().to_str().unwrap().starts_with('.'))
        .map(|e| entry(&e.metadata().unwrap(), e.file_name()))
        .collect();
    all.sort_by(|a, b| natural_cmp(a.name.as_encoded_bytes(), b.name.as_encoded_bytes()));
    all
}

/// A new session: recover, list, load.
fn session(state: &Path, folder: &Path) -> Model {
    rename::recover(folder).unwrap();
    let files = listing(folder);
    let order = saved::load(state, folder, &files).unwrap_or_else(|| (0..files.len()).collect());
    Model::new(order.iter().map(|&i| files[i].name.clone()))
}

fn save(state: &Path, folder: &Path, m: &Model) {
    let files: HashMap<_, _> = listing(folder)
        .into_iter()
        .map(|e| (e.name.clone(), e))
        .collect();
    let order: Vec<_> = m
        .full_order()
        .iter()
        .map(|&id| {
            let name = m.name(id).unwrap().to_os_string();
            files[&name].clone()
        })
        .collect();
    saved::save(state, folder, &order).unwrap();
}

fn names_of(m: &Model, ids: &[u64]) -> Vec<OsString> {
    ids.iter()
        .map(|&i| m.name(i).unwrap().to_os_string())
        .collect()
}

/// What each file holds, in the model's order.
fn contents(folder: &Path, m: &Model) -> Vec<String> {
    names_of(m, m.full_order())
        .iter()
        .map(|n| fs::read_to_string(folder.join(n)).unwrap())
        .collect()
}

fn rename_to_match(folder: &Path, m: &mut Model) -> Vec<(OsString, OsString)> {
    let done = rename::rename(folder, &names_of(m, m.full_order())).unwrap();
    done.into_iter().map(|r| (r.from, r.to)).collect()
}

/// A folder whose files hold their original names.
fn folder_of(t: &Temp, names: &[&str]) -> (std::path::PathBuf, std::path::PathBuf) {
    let folder = t.join("folder");
    fs::create_dir(&folder).unwrap();
    for n in names {
        fs::write(folder.join(n), n).unwrap();
    }
    (folder, t.join("state"))
}

const FIVE: [&str; 5] = ["001.jpg", "002.png", "003.jpg", "10.gif", "b.webp"];

fn state_files(state: &Path) -> usize {
    fs::read_dir(state).map_or(0, |d| d.count())
}

#[test]
fn reorder_save_reload_rename_reload() {
    let t = Temp::new();
    let (folder, state) = folder_of(&t, &FIVE);
    let mut m = session(&state, &folder);
    m.set_cursor(4);
    m.move_to_start();
    m.set_cursor(3);
    m.nudge_left(2);
    let want = contents(&folder, &m);
    save(&state, &folder, &m);
    let mut m = session(&state, &folder);
    assert_eq!(contents(&folder, &m), want);

    let ids = m.full_order().to_vec();
    let renames = rename_to_match(&folder, &mut m);
    m.apply_renames(&renames);
    assert_eq!(m.full_order(), ids);
    assert_eq!(contents(&folder, &m), want);
    assert!(m.is_natural());
    save(&state, &folder, &m);
    assert_eq!(state_files(&state), 0);
    assert_eq!(contents(&folder, &session(&state, &folder)), want);
}

#[test]
fn crash_between_rename_and_save() {
    let t = Temp::new();
    let (folder, state) = folder_of(&t, &FIVE);
    let mut m = session(&state, &folder);
    m.set_cursor(2);
    m.move_to_end();
    m.set_cursor(1);
    m.move_to_start();
    let want = contents(&folder, &m);
    save(&state, &folder, &m);
    rename_to_match(&folder, &mut m);
    // No apply_renames and no save: the saved order still has the old names,
    // some of which now belong to other files.
    let m = session(&state, &folder);
    assert_eq!(contents(&folder, &m), want);
    assert!(m.is_natural());
}

#[test]
fn external_changes_between_sessions() {
    let t = Temp::new();
    let (folder, state) = folder_of(&t, &FIVE);
    let mut m = session(&state, &folder);
    m.set_cursor(4);
    m.move_to_start(); // b 001 002 003 10
    save(&state, &folder, &m);
    fs::remove_file(folder.join("002.png")).unwrap();
    fs::rename(folder.join("b.webp"), folder.join("zz.webp")).unwrap();
    fs::write(folder.join("000.jpg"), "new").unwrap();
    // Replaced by a new file under the same name, as editors do.
    fs::write(folder.join(".tmp"), "edited").unwrap();
    fs::rename(folder.join(".tmp"), folder.join("003.jpg")).unwrap();
    let mut m = session(&state, &folder);
    assert_eq!(
        contents(&folder, &m),
        ["b.webp", "001.jpg", "edited", "10.gif", "new"]
    );
    let want = contents(&folder, &m);
    let renames = rename_to_match(&folder, &mut m);
    m.apply_renames(&renames);
    save(&state, &folder, &m);
    assert_eq!(contents(&folder, &session(&state, &folder)), want);
}

#[test]
fn cut_pending_across_save_and_rename_then_undo() {
    let t = Temp::new();
    let (folder, state) = folder_of(&t, &FIVE);
    let mut m = session(&state, &folder);
    m.set_cursor(4);
    m.move_to_start();
    m.set_cursor(2);
    m.cut();
    let cut = m.cut_ids().to_vec();
    assert_eq!(m.len(), 4);
    let want = contents(&folder, &m);
    assert_eq!(want.len(), 5);
    save(&state, &folder, &m);
    assert_eq!(contents(&folder, &session(&state, &folder)), want);

    let renames = rename_to_match(&folder, &mut m);
    m.apply_renames(&renames);
    assert_eq!(m.cut_ids(), cut);
    assert_eq!(m.len(), 4);
    assert_eq!(contents(&folder, &m), want);
    // Cancel, then undo the move: ids keep meaning the same files.
    m.undo();
    assert_eq!(m.len(), 5);
    assert_eq!(contents(&folder, &m), want);
    m.undo();
    assert_eq!(contents(&folder, &m), FIVE);
    assert!(!m.is_natural());
    save(&state, &folder, &m);
    assert_eq!(contents(&folder, &session(&state, &folder)), FIVE);
    let renames = rename_to_match(&folder, &mut m);
    m.apply_renames(&renames);
    assert_eq!(contents(&folder, &m), FIVE);
    save(&state, &folder, &m);
    assert_eq!(contents(&folder, &session(&state, &folder)), FIVE);
}

// ---- child processes ----

fn child(role: &str, dir: &Path, arg: u64) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["child_entry", "--exact", "--ignored", "--nocapture"])
        .env("RIVVC_IT_ROLE", role)
        .env("RIVVC_IT_DIR", dir)
        .env("RIVVC_IT_ARG", arg.to_string())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// Not a test: the body of the processes the tests below start.
#[test]
#[ignore = "helper process"]
fn child_entry() {
    let Ok(role) = std::env::var("RIVVC_IT_ROLE") else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os("RIVVC_IT_DIR").unwrap());
    let arg: u64 = std::env::var("RIVVC_IT_ARG").unwrap().parse().unwrap();
    match role.as_str() {
        "cache" => hammer(&dir, arg, 400),
        "cache-forever" => hammer(&dir, arg, u64::MAX),
        "rename" => {
            // In natural order, so reversing moves every file.
            let mut names: Vec<OsString> = listing(&dir).into_iter().map(|e| e.name).collect();
            names.reverse();
            rename::rename(&dir, &names).unwrap();
        }
        _ => panic!("unknown role"),
    }
}

#[test]
fn killed_rename_recovers_with_the_saved_order() {
    let t = Temp::new();
    let folder = t.join("folder");
    let state = t.join("state");
    fs::create_dir(&folder).unwrap();
    const N: usize = 1500;
    for i in 0..N {
        fs::write(folder.join(format!("{:04}.jpg", i + 1)), i.to_string()).unwrap();
    }
    let (mut rolled, mut completed) = (0, 0);
    for round in 0..40u64 {
        let mut m = session(&state, &folder);
        m.set_cursor((round as usize * 37) % N);
        m.move_to_start();
        let want = contents(&folder, &m);
        save(&state, &folder, &m);
        let mut c = child("rename", &folder, 0);
        std::thread::sleep(Duration::from_micros(1000 + round * 700));
        let _ = c.kill();
        c.wait().unwrap();
        match rename::recover(&folder).unwrap() {
            rename::Recovery::RolledBack(_) => rolled += 1,
            rename::Recovery::Stranded(files) => panic!("round {round}: {files:?} stranded"),
            rename::Recovery::Completed(..) => completed += 1,
            rename::Recovery::Clean => {}
            rename::Recovery::Missing(files) => panic!("round {round}: {files:?} not found"),
            rename::Recovery::Moved { moved, .. } => panic!("round {round}: {moved:?} moved"),
        }
        assert_eq!(listing(&folder).len(), N);
        let now = contents(&folder, &session(&state, &folder));
        // The saved order survives whether or not the child renamed. It was
        // the reverse listing that got renamed, so only the order is compared.
        assert_eq!(now, want, "round {round}");
    }
    println!("rolled back {rolled}, completed {completed}");
}

// ---- thumbnails and renaming ----

#[test]
fn thumbnails_survive_a_rename() {
    let t = Temp::new();
    let folder = t.join("folder");
    let cache = t.join("cache");
    fs::create_dir(&folder).unwrap();
    for k in 0..12 {
        write_png(&folder.join(format!("{}.png", k + 1)), 64, k);
    }
    let mut m = session(&t.join("state"), &folder);
    let items = |m: &Model| {
        m.full_order()
            .iter()
            .map(|&id| item(id, folder.join(m.name(id).unwrap())))
            .collect::<Vec<_>>()
    };
    let config = Config {
        cache_dir: Some(cache.clone()),
        ..Config::default()
    };
    let s = Scheduler::new(config).unwrap();
    s.set_items(items(&m));
    s.set_view(view(0, 12));
    settle(&s, |_| {});
    let before: Vec<Arc<Image>> = m.ids().iter().map(|&id| s.get(id).unwrap()).collect();
    let stamps: Vec<_> = m
        .ids()
        .iter()
        .map(|&id| Stamp::of(&folder.join(m.name(id).unwrap())).unwrap())
        .collect();

    m.set_cursor(11);
    m.move_to_start();
    let renames = rename_to_match(&folder, &mut m);
    assert!(!renames.is_empty());
    m.apply_renames(&renames);
    s.set_items(items(&m));
    let mut delivered = 0;
    settle(&s, |b| delivered += b.ready.len() + b.failed.len());
    assert_eq!(delivered, 0, "nothing is remade");
    let disk = DiskCache::open(&cache, 8).unwrap();
    for (id, (img, stamp)) in before.iter().zip(&stamps).enumerate() {
        let id = id as u64;
        assert!(Arc::ptr_eq(&s.get(id).unwrap(), img));
        let now = Stamp::of(&folder.join(m.name(id).unwrap())).unwrap();
        assert_eq!(now, *stamp);
        assert!(shows(&disk.get(&now).unwrap(), id));
    }
    // A new process sees only hits.
    drop(s);
    let index = fs::metadata(cache.join("index")).unwrap().len();
    let s = Scheduler::new(Config {
        cache_dir: Some(cache.clone()),
        ..Config::default()
    })
    .unwrap();
    s.set_items(items(&m));
    s.set_view(view(0, 12));
    settle(&s, |_| {});
    for &id in m.ids() {
        assert!(shows(&s.get(id).unwrap(), id), "id {id}");
    }
    assert_eq!(fs::metadata(cache.join("index")).unwrap().len(), index);
}

/// Between `rename::rename` and `set_items` the scheduler still has the old
/// paths, which may now name other files. What it loads then must not stay
/// with the wrong id.
#[test]
fn view_change_between_rename_and_set_items() {
    let t = Temp::new();
    let path = |n: u64| t.join(&format!("{n:03}.png"));
    const N: u64 = 20;
    for id in 0..N {
        write_png(&path(id + 1), 64, id);
    }
    let s = Scheduler::new(Config {
        background: Background::Off,
        ..Config::default()
    })
    .unwrap();
    let items: Vec<_> = (0..N).map(|id| item(id, path(id + 1))).collect();
    s.set_items(items);
    s.set_view(view(0, 5));
    settle(&s, |_| {});

    // Reverse the files; id keeps its file, now named N - id.
    let names: Vec<_> = (0..N)
        .rev()
        .map(|id| path(id + 1).file_name().unwrap().to_owned())
        .collect();
    rename::rename(&t.0, &names).unwrap();
    s.set_view(view(10, 15)); // the user scrolls
    settle(&s, |_| {});
    s.set_items((0..N).map(|id| item(id, path(N - id))).collect());
    settle(&s, |_| {});

    let wrong: Vec<u64> = (10..15)
        .filter(|&id| !shows(&s.get(id).unwrap(), id))
        .collect();
    assert!(wrong.is_empty(), "ids showing another file: {wrong:?}");
}

// ---- the disk cache shared by processes ----

const KEYS: u64 = 300;
const LIMIT_MB: u64 = 1;

/// The colour of `k` above noise, so that entries are large and compaction
/// frequent.
fn cache_image(k: u64) -> Image {
    let [r, g, b] = colour(k);
    let solid = u32::from_le_bytes([b, g, r, 0xff]);
    let mut x = k as u32 * 2 + 1;
    let mut pixels = vec![solid; 320 * 320];
    for p in &mut pixels[320 * 200..] {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *p = 0xff00_0000 | x;
    }
    Image {
        width: 320,
        height: 320,
        pixels,
        opaque: true,
    }
}

/// Pairs of keys share a file and differ in time, as after an edit.
fn stamp(k: u64) -> Stamp {
    Stamp {
        dev: 7,
        ino: k / 2,
        mtime_ns: k as i64 % 2,
        size: 100,
    }
}

fn check(cache: &DiskCache, k: u64) -> bool {
    cache.get(&stamp(k)).is_some_and(|img| {
        assert!(shows(&img, k), "wrong image for key {k}");
        true
    })
}

fn hammer(dir: &Path, seed: u64, rounds: u64) {
    let cache = DiskCache::open(dir, LIMIT_MB).unwrap();
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut hits = 0;
    for _ in 0..rounds {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let k = x % KEYS;
        // Mostly a small hot set, so that there are hits despite the limit.
        let k = if x & 0x100 == 0 { k % 16 } else { k };
        if check(&cache, k) {
            hits += 1;
        } else {
            cache.put(&stamp(k), &cache_image(k)).unwrap();
        }
    }
    assert!(hits > 0);
}

/// Bytes of the index and data files.
fn disk_used(dir: &Path) -> (u64, usize) {
    let mut total = 0;
    let mut data = 0;
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().into_string().unwrap();
        data += usize::from(name.ends_with(".data"));
        total += e.metadata().map_or(0, |m| m.len());
    }
    (total, data)
}

fn verify_cache(dir: &Path) {
    let cache = DiskCache::open(dir, LIMIT_MB).unwrap();
    for k in 0..KEYS {
        check(&cache, k);
    }
    for k in 0..40 {
        cache.put(&stamp(k), &cache_image(k)).unwrap();
        assert!(check(&cache, k), "key {k} not stored");
    }
    let (total, data) = disk_used(dir);
    assert!(total <= LIMIT_MB << 20, "{total} bytes");
    assert_eq!(data, 1);
}

#[test]
fn many_processes_share_a_small_cache() {
    let t = Temp::new();
    let dir = t.join("cache");
    let mut children: Vec<_> = (1..=6).map(|i| child("cache", &dir, i)).collect();
    let reader = DiskCache::open(&dir, LIMIT_MB).unwrap();
    let start = Instant::now();
    let (mut max, mut hits) = (0, 0);
    while children.iter_mut().any(|c| c.try_wait().unwrap().is_none()) {
        for k in 0..16 {
            hits += u64::from(check(&reader, k));
        }
        if dir.exists() {
            max = max.max(disk_used(&dir).0);
        }
        assert!(start.elapsed() < Duration::from_secs(120));
    }
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    println!("hits while others wrote: {hits}; largest size seen: {max}");
    // Two generations exist while compacting.
    assert!(max <= (LIMIT_MB << 20) * 2, "{max} bytes");
    verify_cache(&dir);
}

#[test]
fn killed_writers_leave_a_usable_cache() {
    let t = Temp::new();
    let dir = t.join("cache");
    for round in 0..40u64 {
        let mut a = child("cache-forever", &dir, round * 2 + 1);
        let mut b = child("cache-forever", &dir, round * 2 + 2);
        std::thread::sleep(Duration::from_millis(5 + round * 3 % 60));
        assert!(
            a.try_wait().unwrap().is_none(),
            "writer died: round {round}"
        );
        a.kill().unwrap();
        a.wait().unwrap();
        std::thread::sleep(Duration::from_millis(round % 7));
        assert!(
            b.try_wait().unwrap().is_none(),
            "writer died: round {round}"
        );
        b.kill().unwrap();
        b.wait().unwrap();
        if dir.exists() {
            let cache = DiskCache::open(&dir, LIMIT_MB).unwrap();
            for k in 0..KEYS {
                check(&cache, k);
            }
            // Size is only checked at the end: a killed writer's leftovers
            // stay until the next write.
        }
    }
    verify_cache(&dir);
}

/// A compaction that was killed leaves its data file, which must not stay on
/// top of the limit.
#[test]
fn leftover_of_a_killed_compaction_counts_against_the_limit() {
    let t = Temp::new();
    let dir: PathBuf = t.join("cache");
    let cache = DiskCache::open(&dir, 1).unwrap();
    let file = t.join("a.png");
    write_png(&file, 64, 1);
    let img = thumbnail(&rivvc::decode::decode_file(&file).unwrap());
    let stamp = |ino| Stamp {
        dev: 1,
        ino,
        mtime_ns: 1,
        size: 1,
    };
    cache.put(&stamp(1), &img).unwrap();
    // As left by a process killed before renaming the new index.
    File::create(dir.join("thumbs.9.data"))
        .unwrap()
        .set_len(3 << 20)
        .unwrap();
    for ino in 2..20 {
        cache.put(&stamp(ino), &img).unwrap();
    }
    let total: u64 = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();
    assert!(total <= 1 << 20, "{total} bytes with a limit of 1 MB");
}

// ---- scheduler stress ----

const FILES: u64 = 60;

fn version_key(id: u64, version: u64) -> u64 {
    id * 10 + version % 10
}

fn stress(memory_limit_mb: u64, disk: bool, rounds: u64) {
    let t = Temp::new();
    let path = |id: u64| t.join(&format!("{id}.png"));
    for id in 0..FILES {
        write_png(&path(id), 200, version_key(id, 0));
    }
    let mut version = [0u64; FILES as usize];
    let mut gone = [false; FILES as usize];
    let s = Scheduler::new(Config {
        cache_dir: disk.then(|| t.join("cache")),
        cache_limit_mb: 1,
        memory_limit_mb,
        background: Background::Folder,
    })
    .unwrap();
    let all = || (0..FILES).map(|id| item(id, path(id))).collect::<Vec<_>>();
    s.set_items(all());

    let mut x = 0x1234_5678_9abc_def1u64;
    let mut rand = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let verify = |ready: &[(u64, Arc<Image>)], version: &[u64], gone: &[bool]| {
        for (id, img) in ready {
            let i = *id as usize;
            assert!(!gone[i], "delivered deleted file {id}");
            assert!(
                shows(img, version_key(*id, version[i])),
                "old content of {id}, now version {}",
                version[i]
            );
        }
    };
    for round in 0..rounds {
        let id = rand(FILES);
        let i = id as usize;
        match rand(9) {
            0 => {
                let start = rand(FILES) as usize;
                s.set_view(view(start, start + 1 + rand(5) as usize));
            }
            1 => {
                // A shuffled subset.
                let mut items = all();
                for j in (1..items.len()).rev() {
                    items.swap(j, rand(j as u64 + 1) as usize);
                }
                items.truncate(30 + rand(31) as usize);
                s.set_items(items);
            }
            2 | 3 => {
                // Modified: replaced atomically, or rewritten in place.
                version[i] += 1;
                gone[i] = false;
                if rand(2) == 0 {
                    let tmp = t.join("tmp");
                    write_png(&tmp, 200, version_key(id, version[i]));
                    fs::rename(&tmp, path(id)).unwrap();
                } else {
                    write_png(&path(id), 200, version_key(id, version[i]));
                }
                s.invalidate(id);
            }
            4 => {
                let _ = fs::remove_file(path(id));
                gone[i] = true;
                s.invalidate(id);
            }
            5 | 6 => {
                if !gone[i] {
                    let stamp = Stamp::of(&path(id)).unwrap();
                    let [r, g, b] = colour(version_key(id, version[i]));
                    let image = Image {
                        width: 200,
                        height: 200,
                        pixels: vec![u32::from_le_bytes([b, g, r, 0xff]); 200 * 200],
                        opaque: true,
                    };
                    s.offer(id, Arc::new(image), stamp);
                }
            }
            7 => s.set_background(match rand(3) {
                0 => Background::Off,
                1 => Background::Nearby,
                _ => Background::Folder,
            }),
            _ => std::thread::sleep(Duration::from_micros(rand(2000))),
        }
        verify(&s.take().ready, &version, &gone);
        let probe = rand(FILES);
        if let Some(img) = s.get(probe) {
            verify(&[(probe, img)], &version, &gone);
        }
        if round % 100 == 99 {
            s.set_items(all());
            settle(&s, |b| verify(&b.ready, &version, &gone));
            let start = rand(FILES - 5) as usize;
            s.set_view(view(start, start + 5));
            settle(&s, |b| verify(&b.ready, &version, &gone));
            for id in 0..FILES {
                let i = id as usize;
                let visible = (start..start + 5).contains(&i);
                match s.get(id) {
                    Some(img) => verify(&[(id, img)], &version, &gone),
                    None => assert!(!visible || gone[i], "visible {id} missing"),
                }
                if visible {
                    assert_eq!(s.is_failed(id), gone[i], "failed flag of {id}");
                }
            }
            // Five visible thumbnails may exceed the budget.
            let most = (memory_limit_mb << 20).max(5 * 200 * 200 * 4 + 1000);
            assert!(s.memory_used() as u64 <= most, "{}", s.memory_used());
        }
    }
    s.set_items(all());
    s.set_view(view(0, 40));
    let start = Instant::now();
    drop(s);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(1), "drop took {took:?}");
}

#[test]
fn scheduler_under_churn_with_a_tiny_budget() {
    stress(1, true, 1500);
}

#[test]
fn scheduler_under_churn_without_memory_or_disk() {
    stress(0, false, 800);
}

// ---- timings ----

/// `cargo test --release --test integration timing -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn timing_10k() {
    const N: usize = 10_000;
    let t = Temp::new();
    let folder = t.join("folder");
    let state = t.join("state");
    fs::create_dir(&folder).unwrap();
    let small = png(16, [1, 2, 3]);
    for i in 0..N {
        fs::write(folder.join(format!("IMG_{i}.png")), &small).unwrap();
    }
    let ms = |from: Instant| from.elapsed().as_secs_f64() * 1e3;

    let mut m = session(&state, &folder);
    m.set_cursor(N - 1);
    m.move_to_start();
    let entries = listing(&folder);
    let order: Vec<_> = m
        .full_order()
        .iter()
        .map(|&id| {
            let name: &OsStr = m.name(id).unwrap();
            entries.iter().find(|e| e.name == name).unwrap().clone()
        })
        .collect();
    let at = Instant::now();
    saved::save(&state, &folder, &order).unwrap();
    println!("saved::save   {:8.2} ms", ms(at));
    let at = Instant::now();
    assert!(saved::load(&state, &folder, &entries).is_some());
    println!("saved::load   {:8.2} ms", ms(at));
    let names = names_of(&m, m.full_order());
    let at = Instant::now();
    rename::plan(&folder, &names).unwrap();
    println!("rename::plan  {:8.2} ms", ms(at));
    let at = Instant::now();
    let done = rename::rename(&folder, &names).unwrap();
    println!("rename::rename{:8.2} ms ({} files)", ms(at), done.len());
    let renames: Vec<_> = done.into_iter().map(|r| (r.from, r.to)).collect();
    let at = Instant::now();
    m.apply_renames(&renames);
    println!("apply_renames {:8.2} ms", ms(at));

    let s = Scheduler::new(Config {
        cache_dir: Some(t.join("cache")),
        ..Config::default()
    })
    .unwrap();
    let items: Vec<_> = m
        .ids()
        .iter()
        .map(|&id| item(id, folder.join(m.name(id).unwrap())))
        .collect();
    let at = Instant::now();
    s.set_items(items.clone());
    println!("set_items     {:8.2} ms (new)", ms(at));
    let steps = |label: &str| {
        let mut all: Vec<f64> = (1..500)
            .map(|i| {
                let from = i * 331 % (N - 70);
                let at = Instant::now();
                s.set_view(view(from, from + 70));
                let took = ms(at);
                std::thread::sleep(Duration::from_micros(200));
                s.take();
                took
            })
            .collect();
        all.sort_by(f64::total_cmp);
        println!(
            "set_view {label}: median {:.3} p99 {:.3} max {:.3} ms",
            all[all.len() / 2],
            all[all.len() * 99 / 100],
            all[all.len() - 1]
        );
    };
    steps("while working");
    settle(&s, |_| {});
    steps("when warm");
    let at = Instant::now();
    s.set_items(items);
    println!("set_items     {:8.2} ms (unchanged)", ms(at));
}
