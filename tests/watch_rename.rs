//! The batch rename and its recovery as the folder watcher sees them.
//!
//! To pause, slow down or kill the real rename at an exact step, it runs in a
//! forked child that is traced with `ptrace` and stopped before chosen system
//! calls (every move is a `renameat2`, the end of the journal an `unlinkat`).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::Temp;
use rivvc::order::rename::{self, Recovery, Rename};
use rivvc::watch::{Changes, Watcher};

/// Longer than the watcher's maximum latency of 500 ms.
const LONG: Duration = Duration::from_millis(1200);
/// A rename taking this long may rightly be split by the watcher, so that
/// strict expectations only hold below it.
const FAST: Duration = Duration::from_millis(350);

// ---- folders ----

/// Visible files: name to (contents, inode).
type Disk = BTreeMap<OsString, (String, u64)>;

fn os(s: &str) -> OsString {
    s.into()
}

fn visible(dir: &Path) -> Disk {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| !e.file_name().as_bytes().starts_with(b"."))
        .map(|e| {
            let id = fs::read_to_string(e.path()).unwrap();
            (e.file_name(), (id, e.metadata().unwrap().ino()))
        })
        .collect()
}

fn entries(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

/// A folder of files that hold their first names.
struct Folder {
    _temp: Temp,
    dir: PathBuf,
    before: Disk,
    /// The wanted order.
    order: Vec<OsString>,
}

impl Folder {
    fn new(order: &[String]) -> Folder {
        let temp = Temp::new();
        let dir = temp.0.clone();
        for name in order {
            fs::write(dir.join(name), name).unwrap();
        }
        let before = visible(&dir);
        Folder {
            _temp: temp,
            dir,
            before,
            order: order.iter().map(|n| os(n)).collect(),
        }
    }

    fn watch(&self) -> Watcher {
        Watcher::new(&self.dir, visible(&self.dir).into_keys()).unwrap()
    }

    fn plan(&self) -> Vec<Rename> {
        rename::plan(&self.dir, &self.order).unwrap()
    }

    /// What the folder must hold after the rename `done`.
    fn after(&self, done: &[Rename]) -> Disk {
        let mut out = self.before.clone();
        for r in done {
            out.remove(&r.from);
        }
        for r in done {
            out.insert(r.to.clone(), self.before[&r.from].clone());
        }
        out
    }

    /// Renames and returns the changes made and the time taken.
    fn rename(&self) -> (Vec<Rename>, Duration) {
        let start = Instant::now();
        let done = rename::rename(&self.dir, &self.order).unwrap();
        (done, start.elapsed())
    }
}

/// Files in an order that is a permutation of `img000..`, half of them `.jpg`.
fn shuffled(n: usize) -> Vec<String> {
    // Coprime to all sizes used here.
    (0..n)
        .map(|i| {
            let k = i * 7919 % n;
            format!("img{k:05}.{}", if k % 2 == 0 { "png" } else { "jpg" })
        })
        .collect()
}

/// Named cases: swaps, cycles, chains and others, all on numbered files.
fn shapes() -> Vec<(&'static str, Vec<String>)> {
    let png = |v: &[u32]| v.iter().map(|i| format!("{i:03}.png")).collect();
    vec![
        ("swap", png(&[2, 1])),
        ("two swaps", png(&[2, 1, 4, 3])),
        ("3-cycle", png(&[3, 1, 2])),
        ("long cycle", png(&[2, 3, 4, 5, 6, 7, 8, 9, 10, 1])),
        ("reversal", png(&[6, 5, 4, 3, 2, 1])),
        ("chain down", png(&[2, 3, 4, 5])),
        ("chain up", {
            let mut v: Vec<String> = vec!["new.png".into()];
            v.extend((1..=4).map(|i| format!("{i:03}.png")));
            v
        }),
        (
            "swap and a new name",
            vec!["002.png".into(), "001.png".into(), "x.png".into()],
        ),
    ]
}

// ---- the watcher's caller ----

fn readable(w: &Watcher, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd: w.fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut p, 1, ms) > 0 }
}

/// Reads until `stop` is set and nothing has happened for a while.
fn pump(w: &mut Watcher, stop: &AtomicBool) -> Vec<Changes> {
    let mut out = Vec::new();
    let mut last = Instant::now();
    loop {
        if readable(w, 10) {
            out.extend(w.read().unwrap());
            last = Instant::now();
        } else if stop.load(Ordering::SeqCst) && last.elapsed() > Duration::from_millis(1200) {
            return out;
        }
    }
}

fn settle(w: &mut Watcher) -> Vec<Changes> {
    pump(w, &AtomicBool::new(true))
}

/// A thread polling the watcher while the folder changes.
struct Reader {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<(Watcher, Vec<Changes>)>,
}

impl Reader {
    fn start(mut w: Watcher) -> Reader {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let batches = pump(&mut w, &flag);
            (w, batches)
        });
        Reader { stop, thread }
    }

    fn finish(self) -> (Watcher, Vec<Changes>) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().unwrap()
    }
}

/// Runs `change` with the watcher read meanwhile or only afterwards.
fn observe<T>(
    w: Watcher,
    concurrent: bool,
    change: impl FnOnce() -> T,
) -> (T, Watcher, Vec<Changes>) {
    if concurrent {
        let reader = Reader::start(w);
        let out = change();
        let (w, batches) = reader.finish();
        (out, w, batches)
    } else {
        let mut w = w;
        let out = change();
        let batches = settle(&mut w);
        (out, w, batches)
    }
}

/// What a caller applying every batch believes: name to the contents of the
/// file it has followed there, `None` for one it was told is new.
struct Model(BTreeMap<OsString, Option<String>>);

impl Model {
    fn new(disk: &Disk) -> Model {
        let followed = disk
            .iter()
            .map(|(n, (id, _))| (n.clone(), Some(id.clone())));
        Model(followed.collect())
    }

    fn apply(&mut self, c: &Changes) {
        assert!(!c.rescan && !c.gone, "{c:?}");
        let pairs = c.renamed.iter().flat_map(|(a, b)| [a, b]);
        for name in c
            .added
            .iter()
            .chain(&c.removed)
            .chain(&c.modified)
            .chain(pairs)
        {
            let b = name.as_bytes();
            assert!(
                !b.starts_with(b".") && !name.to_str().unwrap().contains("rivvc"),
                "reported {name:?} in {c:?}"
            );
        }
        for n in &c.removed {
            assert!(self.0.remove(n).is_some(), "removed unknown {n:?}");
        }
        let moved: Vec<_> = c
            .renamed
            .iter()
            .map(|(old, new)| {
                let id = self.0.remove(old);
                (new, id.unwrap_or_else(|| panic!("renamed unknown {old:?}")))
            })
            .collect();
        for (new, id) in moved {
            assert!(self.0.insert(new.clone(), id).is_none(), "onto {new:?}");
        }
        for n in &c.added {
            assert!(
                self.0.insert(n.clone(), None).is_none(),
                "added known {n:?}"
            );
        }
        // Contents never change here, so this says another file is there now.
        for n in &c.modified {
            *self.0.get_mut(n).expect("modified unknown") = None;
        }
    }

    /// The names match the folder, every followed file is really where the
    /// model has it, and the watcher itself agrees with the disk.
    fn check(start: &Disk, batches: &[Changes], dir: &Path, w: &mut Watcher) -> Model {
        let mut m = Model::new(start);
        for c in batches {
            m.apply(c);
        }
        let now = visible(dir);
        assert!(m.0.keys().eq(now.keys()), "model {:?}\ndisk {now:?}", m.0);
        for (name, id) in &m.0 {
            if let Some(id) = id {
                assert_eq!(&now[name].0, id, "at {name:?}: {batches:?}");
            }
        }
        let left = w.rescan().unwrap();
        let none = Changes {
            rescan: true,
            ..Changes::default()
        };
        assert_eq!(left, none, "the watcher was behind the disk");
        m
    }
}

/// How many names each kind of change has, over all batches.
fn tally(batches: &[Changes]) -> [usize; 4] {
    let sum = |f: fn(&Changes) -> usize| batches.iter().map(f).sum();
    [
        sum(|c| c.added.len()),
        sum(|c| c.removed.len()),
        sum(|c| c.renamed.len()),
        sum(|c| c.modified.len()),
    ]
}

/// Only renames, which together take every file to where `done` says.
fn assert_plain(f: &Folder, done: &[Rename], batches: &[Changes], w: &mut Watcher) {
    let [added, removed, _, modified] = tally(batches);
    assert_eq!((added, removed, modified), (0, 0, 0), "{batches:?}");
    let now = visible(&f.dir);
    assert_eq!(now, f.after(done), "contents and inodes");
    let m = Model::check(&f.before, batches, &f.dir, w);
    for (name, id) in m.0 {
        assert_eq!(
            id.as_ref(),
            Some(&now[&name].0),
            "{name:?} was not followed"
        );
    }
}

/// Retries a strict case that the machine was too slow for.
fn when_fast(what: &str, mut case: impl FnMut() -> bool) {
    for _ in 0..30 {
        if case() {
            return;
        }
        thread::sleep(Duration::from_millis(200));
    }
    panic!("{what}: never fast enough to tell");
}

// ---- the traced rename ----

/// The rename running in a child that is stopped before chosen system calls.
struct Traced {
    pid: libc::pid_t,
    live: bool,
}

#[derive(Clone, Copy)]
enum Call {
    /// The `n`th move, from 1: the journal's creation is the first, then each
    /// file is hidden, then each is given its number.
    Move(usize),
    /// The removal of the journal, after the last move.
    End,
}

impl Traced {
    fn start(dir: &Path, order: &[OsString]) -> Traced {
        // SAFETY: the child only runs the rename and leaves with `_exit`.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // SAFETY: plain system calls.
            unsafe {
                libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
                libc::raise(libc::SIGSTOP);
            }
            let ok = rename::rename(dir, order).is_ok();
            // SAFETY: ends the child without running the parent's handlers.
            unsafe { libc::_exit(i32::from(!ok)) };
        }
        let t = Traced { pid, live: true };
        let status = t.wait();
        assert!(libc::WIFSTOPPED(status), "cannot trace: {status}");
        let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_EXITKILL;
        // SAFETY: the child is stopped and traced by this thread.
        let ret = unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, pid, 0, options) };
        assert_eq!(ret, 0);
        t
    }

    fn wait(&self) -> libc::c_int {
        let mut status = 0;
        // SAFETY: `status` is valid.
        assert_eq!(unsafe { libc::waitpid(self.pid, &mut status, 0) }, self.pid);
        status
    }

    /// Runs until just before `call`, calling `each` before every move on the
    /// way, counted as in [`Call::Move`]. `moves` counts across calls.
    fn run_to(&mut self, call: Call, moves: &mut usize, mut each: impl FnMut(usize)) {
        loop {
            // SAFETY: the child is stopped.
            unsafe { libc::ptrace(libc::PTRACE_SYSCALL, self.pid, 0, 0) };
            let status = self.wait();
            assert!(libc::WIFSTOPPED(status), "the rename ended early");
            if libc::WSTOPSIG(status) != libc::SIGTRAP | 0x80 {
                continue;
            }
            // SAFETY: a zeroed value is valid and the size is given.
            let info = unsafe {
                let mut info: libc::ptrace_syscall_info = std::mem::zeroed();
                let size = size_of::<libc::ptrace_syscall_info>();
                let ret = libc::ptrace(libc::PTRACE_GET_SYSCALL_INFO, self.pid, size, &mut info);
                assert!(ret > 0);
                info
            };
            if info.op != libc::PTRACE_SYSCALL_INFO_ENTRY {
                continue;
            }
            // SAFETY: `op` says which member is set.
            let nr = unsafe { info.u.entry.nr } as libc::c_long;
            if nr == libc::SYS_renameat2 {
                *moves += 1;
                each(*moves);
                if matches!(call, Call::Move(n) if n == *moves) {
                    return;
                }
            } else if nr == libc::SYS_unlinkat && matches!(call, Call::End) && *moves > 1 {
                return;
            }
        }
    }

    fn pause_at(dir: &Path, order: &[OsString], call: Call) -> Traced {
        let mut t = Traced::start(dir, order);
        t.run_to(call, &mut 0, |_| {});
        t
    }

    /// Lets the rename finish.
    fn resume(mut self) {
        // SAFETY: the child is stopped.
        unsafe { libc::ptrace(libc::PTRACE_DETACH, self.pid, 0, 0) };
        let status = self.wait();
        self.live = false;
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "{status}"
        );
    }

    fn kill(self) {
        drop(self);
    }
}

impl Drop for Traced {
    fn drop(&mut self) {
        if self.live {
            // SAFETY: our own child, not yet reaped.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            while libc::WIFSTOPPED(self.wait()) {}
        }
    }
}

/// Places in a rename of `n` files.
fn stops(n: usize) -> [(&'static str, Call); 4] {
    [
        ("while hiding", Call::Move(2 + n / 2)),
        ("all hidden", Call::Move(2 + n)),
        ("while numbering", Call::Move(2 + n + n / 2)),
        ("one left", Call::Move(1 + 2 * n)),
    ]
}

// ---- uninterrupted renames ----

fn check_shapes(concurrent: bool) {
    for (what, order) in shapes() {
        when_fast(what, || {
            let f = Folder::new(&order);
            let w = f.watch();
            let ((done, took), mut w, batches) = observe(w, concurrent, || f.rename());
            if took >= FAST {
                return false;
            }
            assert!(!done.is_empty(), "{what}");
            assert_plain(&f, &done, &batches, &mut w);
            if !concurrent {
                assert_eq!(batches.len(), 1, "{what}");
            }
            true
        });
    }
}

#[test]
fn shapes_read_afterwards() {
    check_shapes(false);
}

#[test]
fn shapes_read_concurrently() {
    check_shapes(true);
}

fn check_hundreds(concurrent: bool) {
    when_fast("hundreds", || {
        let f = Folder::new(&shuffled(600));
        let w = f.watch();
        let ((done, took), mut w, batches) = observe(w, concurrent, || f.rename());
        if took >= FAST {
            return false;
        }
        assert_eq!(done.len(), 600);
        assert!(done.iter().all(|r| r.to.len() == "001.ext".len()));
        assert_plain(&f, &done, &batches, &mut w);
        true
    });
}

#[test]
fn hundreds_read_afterwards() {
    check_hundreds(false);
}

#[test]
fn hundreds_read_concurrently() {
    check_hundreds(true);
}

/// Unslowed, but big: whatever the watcher says, it must add up.
#[test]
fn thousands_read_concurrently() {
    let f = Folder::new(&shuffled(3000));
    let w = f.watch();
    let ((done, took), mut w, batches) = observe(w, true, || f.rename());
    assert_eq!(visible(&f.dir), f.after(&done));
    println!(
        "3000 files took {took:?}: {} batches, [added, removed, renamed, modified] = {:?}",
        batches.len(),
        tally(&batches)
    );
    Model::check(&f.before, &batches, &f.dir, &mut w);
    if took < FAST {
        assert_plain_tally(&batches);
    }
}

fn assert_plain_tally(batches: &[Changes]) {
    let [added, removed, _, modified] = tally(batches);
    assert_eq!((added, removed, modified), (0, 0, 0), "{batches:?}");
}

// ---- slow renames ----

/// Pauses the rename at `call` for longer than the maximum latency.
fn paused(n: usize, call: Call, concurrent: bool) -> (Folder, Vec<Rename>, Watcher, Vec<Changes>) {
    let f = Folder::new(&shuffled(n));
    let done = f.plan();
    let w = f.watch();
    let ((), w, batches) = observe(w, concurrent, || {
        let t = Traced::pause_at(&f.dir, &f.order, call);
        thread::sleep(LONG);
        t.resume();
    });
    assert_eq!(visible(&f.dir), f.after(&done), "contents and inodes");
    (f, done, w, batches)
}

/// Sleeps before every move, as a slow disk or network share would. The last
/// value tells whether it kept well within the watcher's limits for renames,
/// 2 s without a move and 10 s in all.
fn crawling(n: usize, concurrent: bool) -> (Folder, Vec<Rename>, Watcher, Vec<Changes>, bool) {
    let f = Folder::new(&shuffled(n));
    let done = f.plan();
    let w = f.watch();
    let (steady, w, batches) = observe(w, concurrent, || {
        let mut t = Traced::start(&f.dir, &f.order);
        let start = Instant::now();
        let (mut last, mut stall) = (start, Duration::ZERO);
        let pause = LONG * 2 / (2 * n as u32);
        t.run_to(Call::End, &mut 0, |_| {
            thread::sleep(pause);
            stall = stall.max(last.elapsed());
            last = Instant::now();
        });
        assert!(start.elapsed() > LONG);
        t.resume();
        stall.max(last.elapsed()) < Duration::from_secs(1)
            && start.elapsed() < Duration::from_secs(8)
    });
    assert_eq!(visible(&f.dir), f.after(&done), "contents and inodes");
    (f, done, w, batches, steady)
}

/// However long it takes, a caller that reads only afterwards sees renames.
#[test]
fn slow_rename_read_afterwards() {
    for (what, call) in stops(40) {
        let (f, done, mut w, batches) = paused(40, call, false);
        assert_eq!(batches.len(), 1, "{what}");
        assert_plain(&f, &done, &batches, &mut w);
    }
    let (f, done, mut w, batches, _) = crawling(200, false);
    assert_plain(&f, &done, &batches, &mut w);
}

/// Read concurrently the files may be lost track of, but the batches must
/// still add up to what is on disk.
#[test]
fn slow_rename_read_concurrently_still_adds_up() {
    for (what, call) in stops(40) {
        let (f, _, mut w, batches) = paused(40, call, true);
        println!(
            "paused {what}: [added, removed, renamed, modified] = {:?}",
            tally(&batches)
        );
        for c in &batches {
            println!(
                "  +{} -{} >{} ~{}",
                c.added.len(),
                c.removed.len(),
                c.renamed.len(),
                c.modified.len()
            );
        }
        Model::check(&f.before, &batches, &f.dir, &mut w);
    }
    let (f, _, mut w, batches, _) = crawling(300, true);
    println!(
        "crawling: {} batches, [added, removed, renamed, modified] = {:?}",
        batches.len(),
        tally(&batches)
    );
    Model::check(&f.before, &batches, &f.dir, &mut w);
}

#[test]
fn paused_rename_is_reported_as_renames() {
    for (what, call) in stops(40) {
        let (f, done, mut w, batches) = paused(40, call, true);
        println!("{what}:");
        assert_plain(&f, &done, &batches, &mut w);
    }
}

#[test]
fn crawling_rename_is_reported_as_renames() {
    when_fast("crawling", || {
        let (f, done, mut w, batches, steady) = crawling(300, true);
        if steady {
            assert_plain(&f, &done, &batches, &mut w);
        }
        steady
    });
}

// ---- watcher started mid-rename ----

fn check_started_midway(concurrent: bool) {
    const N: usize = 40;
    for (what, call) in stops(N) {
        when_fast(what, || {
            let f = Folder::new(&shuffled(N));
            let done = f.plan();
            let t = Traced::pause_at(&f.dir, &f.order, call);
            assert!(entries(&f.dir) > visible(&f.dir).len(), "not midway");
            let start = visible(&f.dir);
            let w = f.watch();
            let begun = Instant::now();
            let (took, mut w, batches) = observe(w, concurrent, || {
                t.resume();
                begun.elapsed()
            });
            assert_eq!(visible(&f.dir), f.after(&done), "contents and inodes");
            let m = Model::check(&start, &batches, &f.dir, &mut w);
            if took >= FAST {
                return false;
            }
            // Every file that was listed is followed to its number.
            let followed: BTreeSet<_> = m.0.values().flatten().cloned().collect();
            for (id, _) in start.values() {
                assert!(followed.contains(id), "{what}: lost {id}: {batches:?}");
            }
            let [added, removed, ..] = tally(&batches);
            assert_eq!(
                (added, removed),
                (N - start.len(), 0),
                "{what}: {batches:?}"
            );
            true
        });
    }
}

#[test]
fn started_midway_read_afterwards() {
    check_started_midway(false);
}

#[test]
fn started_midway_read_concurrently() {
    check_started_midway(true);
}

// ---- interrupted renames ----

fn check_rolled_back(f: &Folder, planned: &[Rename]) {
    match rename::recover(&f.dir).unwrap() {
        Recovery::RolledBack(mut r) => {
            r.sort_by(|a, b| a.from.cmp(&b.from));
            let mut want = planned.to_vec();
            want.sort_by(|a, b| a.from.cmp(&b.from));
            assert_eq!(r, want);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(visible(&f.dir), f.before, "contents and inodes");
    assert_eq!(entries(&f.dir), f.before.len(), "leftovers");
}

/// Killed and recovered at once: nothing has changed, and nothing is said. A
/// second, complete rename then comes out as plain renames.
fn check_roll_back(concurrent: bool) {
    const N: usize = 40;
    for (what, call) in stops(N) {
        when_fast(what, || {
            let f = Folder::new(&shuffled(N));
            let planned = f.plan();
            let w = f.watch();
            let (took, mut w, batches) = observe(w, concurrent, || {
                let start = Instant::now();
                Traced::pause_at(&f.dir, &f.order, call).kill();
                check_rolled_back(&f, &planned);
                start.elapsed()
            });
            if took >= FAST {
                Model::check(&f.before, &batches, &f.dir, &mut w);
                return false;
            }
            assert_eq!(batches, [], "{what}");

            let ((done, took), mut w, batches) = observe(w, concurrent, || f.rename());
            if took >= FAST {
                return false;
            }
            assert_plain(&f, &done, &batches, &mut w);
            true
        });
    }
}

#[test]
fn roll_back_read_afterwards() {
    check_roll_back(false);
}

#[test]
fn roll_back_read_concurrently() {
    check_roll_back(true);
}

/// The process is gone for a while before anything recovers.
fn late_recovery(n: usize, call: Call) -> (Folder, Watcher, Vec<Changes>) {
    let f = Folder::new(&shuffled(n));
    let planned = f.plan();
    let w = f.watch();
    let ((), w, batches) = observe(w, true, || {
        Traced::pause_at(&f.dir, &f.order, call).kill();
        thread::sleep(LONG);
        check_rolled_back(&f, &planned);
    });
    (f, w, batches)
}

#[test]
fn late_roll_back_still_adds_up() {
    for (what, call) in stops(40) {
        let (f, mut w, batches) = late_recovery(40, call);
        println!(
            "late recovery, {what}: [added, removed, renamed, modified] = {:?}",
            tally(&batches)
        );
        Model::check(&f.before, &batches, &f.dir, &mut w);
    }
}

#[test]
fn late_roll_back_is_not_reported_as_removal() {
    for (what, call) in stops(40) {
        let (f, mut w, batches) = late_recovery(40, call);
        let [added, removed, ..] = tally(&batches);
        assert_eq!((added, removed), (0, 0), "{what}: {batches:?}");
        Model::check(&f.before, &batches, &f.dir, &mut w);
    }
}

/// Watching starts on a crashed folder, then it is recovered.
#[test]
fn watcher_started_on_a_crashed_folder() {
    const N: usize = 40;
    for (what, call) in stops(N) {
        let f = Folder::new(&shuffled(N));
        let planned = f.plan();
        Traced::pause_at(&f.dir, &f.order, call).kill();
        let start = visible(&f.dir);
        let w = f.watch();
        let ((), mut w, batches) = observe(w, false, || check_rolled_back(&f, &planned));
        let m = Model::check(&start, &batches, &f.dir, &mut w);
        let followed: BTreeSet<_> = m.0.values().flatten().cloned().collect();
        assert!(
            start.values().all(|(id, _)| followed.contains(id)),
            "{what}: {batches:?}"
        );
        let [added, removed, ..] = tally(&batches);
        assert_eq!((added, removed), (N - start.len(), 0), "{what}");
    }
}

/// Killed after the last move: recovery only drops the journal.
#[test]
fn a_finished_rename_is_recovered_as_completed() {
    for concurrent in [false, true] {
        when_fast("completed", || {
            let f = Folder::new(&shuffled(40));
            let planned = f.plan();
            let w = f.watch();
            let (took, mut w, batches) = observe(w, concurrent, || {
                let start = Instant::now();
                Traced::pause_at(&f.dir, &f.order, Call::End).kill();
                match rename::recover(&f.dir).unwrap() {
                    Recovery::Completed(done, missing) => {
                        assert_eq!(done, planned);
                        assert_eq!(missing, Vec::<OsString>::new());
                    }
                    other => panic!("{other:?}"),
                }
                start.elapsed()
            });
            assert_eq!(entries(&f.dir), 40, "leftovers");
            if took >= FAST {
                return false;
            }
            assert_plain(&f, &planned, &batches, &mut w);
            true
        });
    }
}

/// Recovery itself sees nothing to do in a clean folder, and says nothing.
#[test]
fn recovering_a_clean_folder_is_silent() {
    let f = Folder::new(&["a.png".into(), "b.png".into()]);
    let w = f.watch();
    let ((), _, batches) = observe(w, false, || {
        assert_eq!(rename::recover(&f.dir).unwrap(), Recovery::Clean);
    });
    assert_eq!(batches, []);
}
