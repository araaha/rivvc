use super::*;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A fresh folder, with room beside the watched one for moving files away.
struct Tmp(PathBuf);

impl Tmp {
    fn new() -> Tmp {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let root =
            std::env::temp_dir().join(format!("rivvc-watch-{}-{n}-{nanos}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::create_dir(root.join("out")).unwrap();
        Tmp(root)
    }

    fn dir(&self) -> PathBuf {
        self.0.join("dir")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir().join(name)
    }

    fn out(&self, name: &str) -> PathBuf {
        self.0.join("out").join(name)
    }

    fn write(&self, name: &str, data: &str) {
        fs::write(self.path(name), data).unwrap();
    }

    fn mv(&self, from: &str, to: &str) {
        fs::rename(self.path(from), self.path(to)).unwrap();
    }

    fn rm(&self, name: &str) {
        fs::remove_file(self.path(name)).unwrap();
    }

    fn watch(&self) -> Watcher {
        Watcher::new(&self.dir(), disk(&self.dir()).into_keys()).unwrap()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The visible files and their contents.
fn disk(dir: &Path) -> BTreeMap<OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| !hidden(&e.file_name()) && e.path().is_file())
        .map(|e| (e.file_name(), fs::read(e.path()).unwrap()))
        .collect()
}

fn readable(fd: RawFd, timeout: Duration) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    let n = unsafe { libc::poll(&mut p, 1, timeout.as_millis() as libc::c_int) };
    n > 0
}

/// The next batch arriving within `timeout`.
fn next(w: &mut Watcher, timeout: Duration) -> Option<Changes> {
    let end = Instant::now() + timeout;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if !readable(w.fd(), left) {
            return None;
        }
        if let Some(c) = w.read().unwrap() {
            return Some(c);
        }
        if left.is_zero() {
            return None;
        }
    }
}

fn batch(w: &mut Watcher) -> Changes {
    next(w, Duration::from_secs(10)).expect("no batch")
}

fn quiet(w: &mut Watcher) {
    assert_eq!(next(w, Duration::from_millis(700)), None);
}

fn names(v: &[&str]) -> Vec<OsString> {
    v.iter().map(OsString::from).collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    v.iter().map(|&(a, b)| (a.into(), b.into())).collect()
}

fn added(v: &[&str]) -> Changes {
    Changes {
        added: names(v),
        ..Changes::default()
    }
}

fn removed(v: &[&str]) -> Changes {
    Changes {
        removed: names(v),
        ..Changes::default()
    }
}

fn renamed(v: &[(&str, &str)]) -> Changes {
    Changes {
        renamed: pairs(v),
        ..Changes::default()
    }
}

fn modified(v: &[&str]) -> Changes {
    Changes {
        modified: names(v),
        ..Changes::default()
    }
}

#[test]
fn add_modify_rename_remove() {
    let t = Tmp::new();
    let mut w = t.watch();
    quiet(&mut w);
    t.write("a", "1");
    assert_eq!(batch(&mut w), added(&["a"]));
    t.write("a", "22");
    assert_eq!(batch(&mut w), modified(&["a"]));
    t.mv("a", "b");
    assert_eq!(batch(&mut w), renamed(&[("a", "b")]));
    t.rm("b");
    assert_eq!(batch(&mut w), removed(&["b"]));
    quiet(&mut w);
}

#[test]
fn move_in_and_out() {
    let t = Tmp::new();
    t.write("a", "1");
    fs::write(t.out("b"), "2").unwrap();
    let mut w = t.watch();
    fs::rename(t.path("a"), t.out("a")).unwrap();
    assert_eq!(batch(&mut w), removed(&["a"]));
    fs::rename(t.out("b"), t.path("b")).unwrap();
    assert_eq!(batch(&mut w), added(&["b"]));
    // Out and back again is no change.
    fs::rename(t.path("b"), t.out("b")).unwrap();
    fs::rename(t.out("b"), t.path("b")).unwrap();
    quiet(&mut w);
}

#[test]
fn swap_chain_and_replace() {
    let t = Tmp::new();
    for (name, data) in [("a", "1"), ("b", "22"), ("c", "333"), ("d", "4444")] {
        t.write(name, data);
    }
    let mut w = t.watch();
    t.mv("a", "tmp");
    t.mv("b", "a");
    t.mv("tmp", "b");
    assert_eq!(batch(&mut w), renamed(&[("a", "b"), ("b", "a")]));
    t.mv("c", "e");
    t.mv("b", "c");
    t.mv("a", "b");
    assert_eq!(
        batch(&mut w),
        renamed(&[("a", "b"), ("b", "c"), ("c", "e")])
    );
    t.mv("e", "d");
    let want = Changes {
        removed: names(&["d"]),
        ..renamed(&[("e", "d")])
    };
    assert_eq!(batch(&mut w), want);
}

#[test]
fn exchange() {
    let t = Tmp::new();
    t.write("a", "1");
    t.write("b", "22");
    let mut w = t.watch();
    let c = |n: &str| CString::new(t.path(n).into_os_string().into_vec()).unwrap();
    let (a, b) = (c("a"), c("b"));
    // SAFETY: two NUL-terminated paths.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    assert_eq!(r, 0);
    assert_eq!(batch(&mut w), modified(&["a", "b"]));
}

fn bulk(temp: impl Fn(usize) -> String) {
    let t = Tmp::new();
    let n = 300;
    let name = |i: usize| format!("{:03}.png", i + 1);
    for i in 0..n {
        t.write(&name(i), &"x".repeat(i + 1));
    }
    let mut w = t.watch();
    // Reorder: 7 is coprime to 300, so this is a permutation.
    for i in 0..n {
        t.mv(&name(i), &temp(i));
    }
    for i in 0..n {
        t.mv(&temp(i), &name((i * 7 + 1) % n));
    }
    let want: Vec<_> = (0..n)
        .map(|i| (name(i).into(), name((i * 7 + 1) % n).into()))
        .filter(|(a, b): &(OsString, OsString)| a != b)
        .collect();
    let got = batch(&mut w);
    assert_eq!(got.renamed, want);
    assert_eq!(
        Changes {
            renamed: Vec::new(),
            ..got
        },
        Changes::default()
    );
    quiet(&mut w);
}

#[test]
fn bulk_rename_through_hidden_names() {
    bulk(|i| format!(".tmp{i}"));
}

#[test]
fn bulk_rename_through_visible_names() {
    bulk(|i| format!("tmp{i}"));
}

/// A reorder of many files that is still going on while the batches are read,
/// now and then late, adds up to the final listing.
#[test]
fn bulk_rename_with_a_slow_intermittent_reader() {
    for hide in ["", "."] {
        let t = Tmp::new();
        let n = 500;
        let name = |i: usize| format!("{i:03}.png");
        for i in 0..n {
            t.write(&name(i), &"x".repeat(i + 1));
        }
        let mut seen = disk(&t.dir());
        let mut w = t.watch();
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let temp = |i: usize| format!("{hide}tmp{i}");
                let steps = (0..n)
                    .map(|i| (name(i), temp(i)))
                    .chain((0..n).map(|i| (temp(i), name((i * 7 + 1) % n))));
                for (step, (from, to)) in steps.enumerate() {
                    t.mv(&from, &to);
                    // Long enough, now and then, for a batch to end midway.
                    if step % 170 == 169 {
                        let ms = if step % 3 == 0 { 600 } else { 60 };
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                }
            });
            let mut pause = [0, 70, 1, 250].into_iter().cycle();
            while !writer.is_finished() {
                std::thread::sleep(Duration::from_millis(pause.next().unwrap()));
                if let Some(c) = w.read().unwrap() {
                    follow(&t.dir(), &c, &mut seen);
                }
            }
        });
        while let Some(c) = next(&mut w, Duration::from_millis(700)) {
            follow(&t.dir(), &c, &mut seen);
        }
        assert_eq!(seen, disk(&t.dir()), "temporaries {hide:?}tmp");
    }
}

#[test]
fn hidden_park_is_waited_for() {
    let t = Tmp::new();
    t.write("a", "1");
    let mut w = t.watch();
    t.mv("a", ".a");
    assert_eq!(next(&mut w, Duration::from_millis(150)), None);
    t.mv(".a", "b");
    assert_eq!(batch(&mut w), renamed(&[("a", "b")]));
    // Left there, it counts as removed.
    t.mv("b", ".b");
    assert_eq!(batch(&mut w), removed(&["b"]));
    t.mv(".b", "b");
    assert_eq!(batch(&mut w), added(&["b"]));
}

#[test]
fn safe_save_is_a_modification() {
    let t = Tmp::new();
    t.write("a", "1");
    let mut w = t.watch();
    t.write(".a.swp", "22");
    t.mv(".a.swp", "a");
    assert_eq!(batch(&mut w), modified(&["a"]));
    // With a backup.
    t.mv("a", "a~");
    t.write("a", "333");
    t.rm("a~");
    assert_eq!(batch(&mut w), modified(&["a"]));
    // Short lived files.
    t.write("b", "1");
    t.rm("b");
    quiet(&mut w);
}

#[test]
fn links() {
    let t = Tmp::new();
    t.write("a", "1");
    fs::create_dir(t.path("sub")).unwrap();
    let mut w = t.watch();
    symlink("a", t.path("s")).unwrap();
    assert_eq!(batch(&mut w), added(&["s"]));
    fs::hard_link(t.path("a"), t.path("h")).unwrap();
    assert_eq!(batch(&mut w), added(&["h"]));
    symlink("sub", t.path("dirlink")).unwrap();
    symlink("nothing", t.path("broken")).unwrap();
    quiet(&mut w);
    // Linked and unlinked before the watcher looks.
    fs::hard_link(t.path("h"), t.path("i")).unwrap();
    t.rm("h");
    t.rm("a");
    let got = batch(&mut w);
    let mut set: HashSet<OsString> = names(&["a", "h", "s"]).into_iter().collect();
    got.apply(&mut set);
    assert!(set.contains(OsStr::new("i")), "{got:?}");
    assert!(!set.contains(OsStr::new("a")));
}

#[test]
fn slow_writer_is_reported_when_done() {
    use std::io::Write;
    let t = Tmp::new();
    let mut w = t.watch();
    let mut f = File::create(t.path("a")).unwrap();
    f.write_all(b"half").unwrap();
    quiet(&mut w);
    t.mv("a", "b");
    quiet(&mut w);
    f.write_all(b"done").unwrap();
    drop(f);
    assert_eq!(batch(&mut w), added(&["b"]));
}

#[test]
fn continuous_changes_are_still_reported() {
    let t = Tmp::new();
    let mut w = t.watch();
    let end = Instant::now() + Duration::from_secs(20);
    let mut i = 0;
    loop {
        t.write(&i.to_string(), "x");
        i += 1;
        if next(&mut w, Duration::from_millis(5)).is_some() {
            break;
        }
        assert!(Instant::now() < end);
    }
}

#[test]
fn hidden_and_subfolders_are_ignored() {
    let t = Tmp::new();
    t.write("a", "1");
    let mut w = t.watch();
    t.write(".h", "1");
    fs::create_dir(t.path("sub")).unwrap();
    t.write("sub/inner", "1");
    fs::rename(t.path("sub"), t.path("sub2")).unwrap();
    quiet(&mut w);
    // A file replaced by a folder, and back.
    t.rm("a");
    fs::create_dir(t.path("a")).unwrap();
    assert_eq!(batch(&mut w), removed(&["a"]));
    fs::remove_dir(t.path("a")).unwrap();
    t.write("a", "1");
    assert_eq!(batch(&mut w), added(&["a"]));
}

#[test]
fn non_utf8_names() {
    let t = Tmp::new();
    let mut w = t.watch();
    let a = OsString::from_vec(b"\xff1".to_vec());
    let b = OsString::from_vec(b"\xfe 2".to_vec());
    fs::write(t.dir().join(&a), "1").unwrap();
    assert_eq!(batch(&mut w).added, std::slice::from_ref(&a));
    fs::rename(t.dir().join(&a), t.dir().join(&b)).unwrap();
    assert_eq!(batch(&mut w).renamed, [(a, b)]);
}

#[test]
fn changes_between_listing_and_watching() {
    let t = Tmp::new();
    t.write("a", "1");
    t.write("b", "2");
    let known: Vec<OsString> = disk(&t.dir()).into_keys().collect();
    t.rm("a");
    t.write("c", "3");
    let mut w = Watcher::new(&t.dir(), known.clone()).unwrap();
    let want = Changes {
        added: names(&["c"]),
        ..removed(&["a"])
    };
    assert_eq!(batch(&mut w), want);
    quiet(&mut w);
    // Nothing to say if nothing changed.
    let mut w = t.watch();
    quiet(&mut w);
}

#[test]
fn folder_deleted_or_moved() {
    for moved in [false, true] {
        let t = Tmp::new();
        t.write("a", "1");
        let mut w = t.watch();
        if moved {
            fs::rename(t.dir(), t.out("dir")).unwrap();
        } else {
            fs::remove_dir_all(t.dir()).unwrap();
        }
        let got = batch(&mut w);
        assert!(got.gone, "{got:?}");
        assert_eq!(got.removed, if moved { names(&[]) } else { names(&["a"]) });
        if moved {
            fs::write(t.out("dir").join("b"), "1").unwrap();
        }
        quiet(&mut w);
    }
    let t = Tmp::new();
    t.write("f", "1");
    assert!(Watcher::new(&t.path("f"), []).is_err());
    assert!(Watcher::new(&t.path("none"), []).is_err());
}

#[test]
fn listing_diff() {
    let e = |name: &str, ino, size| FileEntry {
        name: name.into(),
        meta: Meta {
            dev: 1,
            ino,
            size,
            mtime_ns: 0,
        },
    };
    let old = [
        e("a", 1, 1),
        e("b", 2, 2),
        e("c", 3, 3),
        e("d", 4, 4),
        e("h1", 5, 5),
        e("h2", 5, 5),
        e("k", 6, 6),
        e("r", 9, 9),
    ];
    let new = [
        e("a", 2, 2),
        e("b", 1, 1),
        e("c", 3, 30),
        e("d", 7, 4),
        e("h1", 5, 5),
        e("h3", 5, 5),
        e("n", 8, 8),
        // The inode of "k", reused.
        e("m", 6, 7),
    ];
    let want = Changes {
        added: names(&["m", "n"]),
        removed: names(&["k", "r"]),
        renamed: pairs(&[("a", "b"), ("b", "a"), ("h2", "h3")]),
        modified: names(&["c", "d"]),
        ..Changes::default()
    };
    assert_eq!(diff(&old, &new), want);
}

#[test]
fn overflow_lists_again() {
    let t = Tmp::new();
    t.write("a", "1");
    t.write("b", "22");
    let mut w = t.watch();
    t.mv("a", "c");
    t.rm("b");
    t.write("d", "333");
    let mut record = Vec::new();
    for field in [u32::MAX, libc::IN_Q_OVERFLOW, 0, 0] {
        record.extend(field.to_ne_bytes());
    }
    w.process(&record);
    // The timer is armed by the next read.
    assert_eq!(w.read().unwrap(), None);
    let want = Changes {
        added: names(&["d"]),
        removed: names(&["b"]),
        renamed: pairs(&[("a", "c")]),
        rescan: true,
        ..Changes::default()
    };
    assert_eq!(batch(&mut w), want);
    t.mv("c", "a");
    assert_eq!(batch(&mut w), renamed(&[("c", "a")]));
}

#[test]
fn overflow_is_not_held_back_by_parked_files() {
    let t = Tmp::new();
    t.write("a", "1");
    let mut w = t.watch();
    t.mv("a", ".a");
    assert_eq!(next(&mut w, Duration::from_millis(150)), None);
    assert_eq!(w.parked, 1);
    let record = [u32::MAX, libc::IN_Q_OVERFLOW, 0, 0].map(u32::to_ne_bytes);
    w.process(&record.concat());
    // The timer is armed anew by the next read.
    assert_eq!(w.read().unwrap(), None);
    let want = Changes {
        rescan: true,
        ..removed(&["a"])
    };
    assert_eq!(next(&mut w, PARKED_QUIET / 2), Some(want));
}

/// An overflow that only the drain after stat'ing sees must not be flushed.
#[test]
fn overflow_while_stating_lists_again() {
    let t = Tmp::new();
    t.write("a", "1");
    let mut w = t.watch();
    // Stand in for the inotify queue: one datagram per read, so that the
    // overflow is left for the second drain.
    let (queue, kernel) = UnixDatagram::pair().unwrap();
    queue.set_nonblocking(true).unwrap();
    w.inotify = File::from(OwnedFd::from(queue));
    let record = |mask: u32| [u32::MAX, mask, 0, 0].map(u32::to_ne_bytes).concat();
    for _ in 0..MAX_READS {
        kernel.send(&record(0)).unwrap();
    }
    kernel.send(&record(libc::IN_Q_OVERFLOW)).unwrap();
    // Its event is lost.
    t.write("b", "2");
    w.immediate = true;
    let want = Changes {
        rescan: true,
        ..added(&["b"])
    };
    assert_eq!(w.read().unwrap(), Some(want));
}

/// A file without a name yet, as `linkat` publishes them.
fn unnamed(t: &Tmp, data: &str) -> File {
    use std::io::Write;
    let mut f = File::options()
        .write(true)
        .custom_flags(libc::O_TMPFILE)
        .open(t.dir())
        .unwrap();
    f.write_all(data.as_bytes()).unwrap();
    f
}

fn link_unnamed(f: &File, to: &Path) {
    let from = CString::new(format!("/proc/self/fd/{}", f.as_raw_fd())).unwrap();
    let to = CString::new(to.as_os_str().as_bytes()).unwrap();
    // SAFETY: two NUL-terminated paths.
    let r = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    check(r).unwrap();
}

#[test]
fn linked_in_files_are_reported() {
    let t = Tmp::new();
    let mut w = t.watch();
    // No close-write follows, whether closed before the event is read...
    link_unnamed(&unnamed(&t, "1"), &t.path("a"));
    assert_eq!(batch(&mut w), added(&["a"]));
    link_unnamed(&unnamed(&t, ""), &t.path("empty"));
    assert_eq!(batch(&mut w), added(&["empty"]));
    // ...or after. Meanwhile it counts as being written.
    let f = unnamed(&t, "2");
    link_unnamed(&f, &t.path("b"));
    let end = Instant::now() + Duration::from_millis(1600);
    let mut wakeups = 0;
    while readable(w.fd(), end.saturating_duration_since(Instant::now())) {
        assert_eq!(w.read().unwrap(), None);
        wakeups += 1;
    }
    assert!(wakeups <= 8, "busy: {wakeups}");
    drop(f);
    assert_eq!(batch(&mut w), added(&["b"]));
    // Nothing left to wait for.
    assert!(!readable(w.fd(), SETTLE * 2));
}

#[test]
fn safe_save_by_link_is_a_modification() {
    let t = Tmp::new();
    t.write("a", "1");
    let mut w = t.watch();
    t.write(".tmp", "22");
    t.rm("a");
    fs::hard_link(t.path(".tmp"), t.path("a")).unwrap();
    t.rm(".tmp");
    assert_eq!(batch(&mut w), modified(&["a"]));
    quiet(&mut w);
}

#[test]
fn settling() {
    let ms = Duration::from_millis(1);
    assert!(!settled(Some(true), 1, STABLE * 100));
    assert!(settled(Some(false), 1, Duration::ZERO));
    assert!(!settled(Some(false), 0, SETTLE - ms));
    assert!(settled(Some(false), 0, SETTLE));
    assert!(!settled(None, 1, STABLE - ms));
    assert!(settled(None, 1, STABLE));
}

#[test]
fn hidden_known_names_are_ignored() {
    let t = Tmp::new();
    t.write("a", "1");
    t.write(".h", "1");
    let mut w = Watcher::new(&t.dir(), names(&["a", ".h", ".none"])).unwrap();
    quiet(&mut w);
    t.write("b", "2");
    assert_eq!(batch(&mut w), added(&["b"]));
    t.mv(".h", "c");
    assert_eq!(batch(&mut w), added(&["c"]));
}

#[test]
fn truncated_records_are_dropped() {
    assert!(Events(&[0; 15]).next().is_none());
    let mut record = [0; 16];
    record[12..].copy_from_slice(&8u32.to_ne_bytes());
    assert!(Events(&record).next().is_none());
}

/// Keeps names and contents the way a caller would.
fn follow(dir: &Path, c: &Changes, seen: &mut BTreeMap<OsString, Vec<u8>>) {
    let read = |n: &OsString| fs::read(dir.join(n)).unwrap_or_default();
    for n in &c.removed {
        assert!(seen.remove(n).is_some(), "removed unknown {n:?}: {c:?}");
    }
    let moved: Vec<_> = c
        .renamed
        .iter()
        .map(|(a, b)| (b.clone(), seen.remove(a).expect("renamed unknown")))
        .collect();
    for (n, data) in moved {
        assert!(seen.insert(n, data).is_none(), "clash: {c:?}");
    }
    for n in &c.added {
        assert!(
            seen.insert(n.clone(), read(n)).is_none(),
            "added twice: {c:?}"
        );
    }
    for n in &c.modified {
        assert!(seen.insert(n.clone(), read(n)).is_some(), "{c:?}");
    }
}

#[test]
fn random_operations() {
    for seed in 1..=40u64 {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut rand = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        const NAMES: [&str; 8] = ["a", "b", "c", "d", "e", "f", ".g", ".h"];
        let t = Tmp::new();
        let mut counter = 0;
        let mut data = move || {
            counter += 1;
            "x".repeat(counter)
        };
        for n in &NAMES[..4] {
            t.write(n, &data());
        }
        let mut seen = disk(&t.dir());
        let mut w = t.watch();
        let mut log = Vec::new();
        let sync = |w: &mut Watcher, seen: &mut BTreeMap<_, _>, log: &[String]| {
            let end = Instant::now() + Duration::from_secs(10);
            while *seen != disk(&t.dir()) {
                let left = end.saturating_duration_since(Instant::now());
                let c = next(w, left).unwrap_or_else(|| {
                    panic!(
                        "seed {seed}: {seen:?} vs {:?} after {log:?}",
                        disk(&t.dir())
                    )
                });
                follow(&t.dir(), &c, seen);
            }
        };
        for _ in 0..120 {
            let (a, b) = (NAMES[rand(8)], NAMES[rand(8)]);
            let (pa, pb) = (t.path(a), t.path(b));
            let there = fs::symlink_metadata(&pa).is_ok();
            let free = fs::symlink_metadata(&pb).is_err();
            let op = rand(10);
            log.push(format!("{op} {a} {b}"));
            match op {
                // Writing through a hard link would change the other name
                // silently.
                0 if !pa.is_dir() && fs::metadata(&pa).map_or(true, |m| m.nlink() == 1) => {
                    t.write(a, &data());
                }
                1 if there && !pa.is_dir() => t.rm(a),
                2 | 3 if there && !pb.is_dir() && !pa.is_dir() => t.mv(a, b),
                4 if there && !pa.is_dir() => {
                    fs::rename(&pa, t.out("x")).unwrap();
                    if rand(2) == 0 {
                        fs::rename(t.out("x"), &pb).unwrap_or_default();
                    }
                }
                5 if !pa.is_dir() => {
                    fs::write(t.out("y"), data()).unwrap();
                    fs::rename(t.out("y"), &pa).unwrap();
                }
                // Links are made to files the watcher has reported.
                6 if free && pa.is_file() && !hidden(OsStr::new(a)) => {
                    sync(&mut w, &mut seen, &log);
                    fs::hard_link(&pa, &pb).unwrap();
                    sync(&mut w, &mut seen, &log);
                }
                7 if !there => fs::create_dir(&pa).unwrap(),
                7 if pa.is_dir() => fs::remove_dir(&pa).unwrap(),
                8 => {
                    if let Some(c) = w.read().unwrap() {
                        follow(&t.dir(), &c, &mut seen);
                    }
                }
                9 if rand(4) == 0 => {
                    if let Some(c) = next(&mut w, Duration::from_millis(60)) {
                        follow(&t.dir(), &c, &mut seen);
                    }
                }
                _ => {}
            }
        }
        sync(&mut w, &mut seen, &log);
        // Whatever is still pending changes nothing.
        if let Some(c) = next(&mut w, Duration::from_millis(60)) {
            follow(&t.dir(), &c, &mut seen);
        }
        assert_eq!(seen, disk(&t.dir()), "seed {seed}: {log:#?}");
    }
}
