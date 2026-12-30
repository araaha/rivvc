use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::dir::fault::{self, Crash, Plan};
use super::super::journal::{encode_for_test, temp_name};
use super::super::saved;
use super::*;

/// Kind, content or link target, and inode of every entry.
type Snapshot = BTreeMap<OsString, (char, Vec<u8>, u64)>;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rivvc-rename-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        Temp(dir)
    }

    fn path(&self, name: impl AsRef<OsStr>) -> PathBuf {
        self.0.join(name.as_ref())
    }

    fn write(&self, name: &[u8], content: &[u8]) {
        fs::write(self.path(os(name)), content).unwrap();
    }

    fn snapshot(&self) -> Snapshot {
        let read = |entry: fs::DirEntry| {
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            let (kind, content) = if meta.is_symlink() {
                let to = fs::read_link(entry.path()).unwrap();
                ('l', to.into_os_string().into_vec())
            } else if meta.is_file() {
                ('f', fs::read(entry.path()).unwrap())
            } else {
                ('d', Vec::new())
            };
            (entry.file_name(), (kind, content, meta.ino()))
        };
        fs::read_dir(&self.0)
            .unwrap()
            .map(|e| read(e.unwrap()))
            .collect()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn os(b: &[u8]) -> OsString {
    OsString::from_vec(b.to_vec())
}

struct Case {
    dir: Temp,
    order: Vec<OsString>,
    before: Snapshot,
    after: Snapshot,
    mapping: Vec<Rename>,
}

impl Case {
    fn new(dir: Temp, order: &[&[u8]]) -> Case {
        let order: Vec<OsString> = order.iter().map(|n| os(n)).collect();
        let before = dir.snapshot();
        let mapping = plan(&dir.0, &order).unwrap();
        let mut after = before.clone();
        for r in &mapping {
            after.remove(&r.from);
        }
        for r in &mapping {
            assert!(
                after
                    .insert(r.to.clone(), before[&r.from].clone())
                    .is_none()
            );
        }
        Case {
            dir,
            order,
            before,
            after,
            mapping,
        }
    }

    fn rename(&self) -> Result<Vec<Rename>, Error> {
        rename(&self.dir.0, &self.order)
    }

    fn recover(&self) -> Result<Recovery, Error> {
        recover(&self.dir.0)
    }

    /// Recovers without faults and demands one of the two good states.
    fn check_recovery(&self, context: &str) {
        let result = self.recover();
        let now = self.dir.snapshot();
        match result.unwrap_or_else(|e| panic!("{context}: {e}")) {
            Recovery::Clean => assert!(now == self.before || now == self.after, "{context}"),
            Recovery::Missing(files) => panic!("{context}: {files:?} not found"),
            Recovery::RolledBack => assert_eq!(now, self.before, "{context}"),
            Recovery::Moved { moved, .. } => panic!("{context}: {moved:?} moved"),
            Recovery::Completed(m, missing) => {
                assert!(missing.is_empty(), "{context}: {missing:?}");
                assert_eq!(now, self.after, "{context}");
                assert_eq!(m, self.mapping, "{context}");
            }
        }
        assert_eq!(self.recover().unwrap(), Recovery::Clean, "{context}");
    }
}

/// A cycle, numbered names, odd bytes, a symlink, hardlinks and bystanders.
fn rich() -> Case {
    let t = Temp::new();
    for (name, content) in [
        (&b"001.png"[..], "one"),
        (b"002.png", "two"),
        (b"003.png", "three"),
        (b"-x", "dash"),
        (b"b\nc.jpg", "newline"),
        (b"\xff\xfe.GIF", "bytes"),
        (b"h1.png", "hard"),
        (b"notes", "bystander"),
        (b".hidden", "hidden"),
    ] {
        t.write(name, content.as_bytes());
    }
    t.write(&[b'n'; 255], b"long");
    fs::hard_link(t.path("h1.png"), t.path("h2.png")).unwrap();
    symlink("notes", t.path("l.webp")).unwrap();
    fs::create_dir(t.path("sub")).unwrap();
    Case::new(
        t,
        &[
            b"002.png",
            b"003.png",
            b"001.png",
            b"-x",
            b"b\nc.jpg",
            b"\xff\xfe.GIF",
            b"h2.png",
            b"h1.png",
            &[b'n'; 255],
            b"l.webp",
        ],
    )
}

/// A swap and one plain rename.
fn small() -> Case {
    let t = Temp::new();
    t.write(b"001", b"one");
    t.write(b"002", b"two");
    t.write(b"c", b"three");
    Case::new(t, &[b"002", b"001", b"c"])
}

/// Runs `f` with faults; `None` if it "died". Also returns the steps taken.
fn run<T>(plan: Plan, f: impl FnOnce() -> T) -> (Option<T>, usize) {
    fault::set(plan);
    let result = catch_unwind(AssertUnwindSafe(f));
    let steps = fault::take().steps;
    match result {
        Ok(v) => (Some(v), steps),
        Err(payload) if payload.is::<Crash>() => (None, steps),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

fn failing(at: usize) -> Plan {
    Plan {
        fail_at: Some(at),
        ..Plan::default()
    }
}

fn crashing(at: usize) -> Plan {
    Plan {
        crash_at: Some(at),
        ..Plan::default()
    }
}

#[test]
fn renames_in_order() {
    for no_renameat2 in [false, true] {
        let case = rich();
        let plan = Plan {
            no_renameat2,
            ..Plan::default()
        };
        let got = run(plan, || case.rename()).0.unwrap().unwrap();
        assert_eq!(got, case.mapping);
        assert_eq!(case.dir.snapshot(), case.after);
        assert_eq!(case.after[&os(b"001.png")].1, b"two");
        assert_eq!(case.after[&os(b"006.GIF")].1, b"bytes");
        assert_eq!(case.after[&os(b"009")].1, b"long");
        assert_eq!(case.after[&os(b"010.webp")].0, 'l');
        assert_eq!(case.recover().unwrap(), Recovery::Clean);
        // Doing it again changes nothing.
        let names: Vec<_> = case
            .order
            .iter()
            .map(|n| {
                let r = case.mapping.iter().find(|r| &r.from == n);
                r.map_or(n.clone(), |r| r.to.clone())
            })
            .collect();
        assert_eq!(rename(&case.dir.0, &names).unwrap(), []);
    }
}

#[test]
fn every_failing_step_restores_everything() {
    for no_renameat2 in [false, true] {
        for n in 1.. {
            let case = rich();
            let plan = Plan {
                no_renameat2,
                ..failing(n)
            };
            let (result, steps) = run(plan, || case.rename());
            let now = case.dir.snapshot();
            match result.unwrap() {
                Ok(_) => assert_eq!(now, case.after, "step {n}"),
                Err(e) => assert_eq!(now, case.before, "step {n}: {e}"),
            }
            if steps < n {
                break;
            }
        }
    }
}

#[test]
fn a_crash_after_any_step_is_recoverable() {
    for no_renameat2 in [false, true] {
        for n in 1.. {
            let case = rich();
            let plan = Plan {
                no_renameat2,
                ..crashing(n)
            };
            let (result, _) = run(plan, || case.rename());
            case.check_recovery(&format!("crash at {n}"));
            if result.is_some() {
                break;
            }
        }
    }
}

/// Interrupts recovery at every step, by crash and by error.
fn interrupt_recovery(setup: impl Fn() -> Case, context: &str) {
    for k in 1.. {
        let case = setup();
        let (result, _) = run(crashing(k), || case.recover());
        case.check_recovery(&format!("{context}, recovery crash at {k}"));
        let finished = result.is_some();

        let case = setup();
        let (result, _) = run(failing(k), || case.recover());
        if let Some(Err(_)) = result {
            case.check_recovery(&format!("{context}, recovery failure at {k}"));
        }
        if finished {
            break;
        }
    }
}

#[test]
fn recovery_can_be_interrupted() {
    let total = run(Plan::default(), || rich().rename()).1;
    for n in 1..=total {
        let setup = || {
            let case = rich();
            run(crashing(n), || case.rename());
            case
        };
        interrupt_recovery(setup, &format!("crash at {n}"));
    }
}

/// The directory without what differs between runs: nonces and inodes.
fn shape(case: &Case) -> Vec<(Vec<u8>, Vec<u8>)> {
    let dir = Dir::open(&case.dir.0).unwrap();
    let journal = Journal::read(&dir).ok().flatten();
    let phases: Vec<u8> = journal.map_or(Vec::new(), |j| {
        j.entries.iter().map(|e| e.phase as u8).collect()
    });
    let mut out = vec![(journal::NAME.into(), phases)];
    for (name, (_, content, _)) in case.dir.snapshot() {
        let name = name.into_vec();
        if name == journal::NAME.as_bytes() {
            continue;
        }
        // A temporary name keeps only its index.
        match name.strip_prefix(b".rivvc-tmp-") {
            Some(rest) => out.push((rest[16..].to_vec(), content)),
            None => out.push((name, content)),
        }
    }
    out.sort();
    out
}

#[test]
fn crashes_during_rollback_are_recoverable() {
    // Recovery is interrupted once for each state a crash can leave.
    let mut states = HashSet::new();
    for f in 1.. {
        let case = small();
        let (_, steps) = run(failing(f), || case.rename());
        if steps < f {
            break;
        }
        for c in f + 1.. {
            let setup = || {
                let case = small();
                let plan = Plan {
                    crash_at: Some(c),
                    ..failing(f)
                };
                let died = run(plan, || case.rename()).0.is_none();
                (case, died)
            };
            let (case, died) = setup();
            let new = states.insert(shape(&case));
            case.check_recovery(&format!("failure at {f}, crash at {c}"));
            if !died {
                break;
            }
            if new {
                interrupt_recovery(|| setup().0, &format!("failure at {f}, crash at {c}"));
            }
        }
    }
}

/// The content of every original file is somewhere exactly once.
fn assert_all_present(case: &Case, now: &Snapshot, context: &str) {
    let inodes = |s: &Snapshot| {
        let mut v: Vec<_> = s.values().map(|v| (v.2, v.1.clone())).collect();
        v.sort();
        v
    };
    let have = inodes(now);
    for wanted in inodes(&case.before) {
        let count = |s: &[(u64, Vec<u8>)]| s.iter().filter(|v| **v == wanted).count();
        assert_eq!(
            count(&have),
            count(&inodes(&case.before)),
            "{context}: {:?}",
            os(&wanted.1)
        );
    }
}

/// Another program creates a file at a name we use, before any step, also
/// while a failure is being rolled back.
#[test]
fn files_of_others_are_never_replaced() {
    let victims: [&[u8]; 6] = [
        b"001",
        b"002",
        b"003",
        b"c",
        b"temp",
        journal::NAME.as_bytes(),
    ];
    let total = run(Plan::default(), || small().rename()).1;
    let mut aside = 0;
    for victim in victims {
        for fail_at in [None].into_iter().chain((1..=total).map(Some)) {
            for m in 1.. {
                let case = small();
                let path = case.dir.0.clone();
                let created = std::rc::Rc::new(std::cell::RefCell::new(None));
                let report = created.clone();
                let meddle = Box::new(move || {
                    let name = if victim == b"temp" {
                        // The nonce is only known from the journal.
                        let Ok(bytes) = fs::read(path.join(journal::NAME)) else {
                            return;
                        };
                        let at = bytes.windows(11).position(|w| w == b".rivvc-tmp-");
                        os(&bytes[at.unwrap()..][..29])
                    } else {
                        os(victim)
                    };
                    if let Ok(mut file) = fs::File::create_new(path.join(&name)) {
                        std::io::Write::write_all(&mut file, b"stranger").unwrap();
                        *report.borrow_mut() = Some((name, file.metadata().unwrap().ino()));
                    }
                });
                let plan = Plan {
                    fail_at,
                    meddle: Some((m, meddle)),
                    ..Plan::default()
                };
                let (result, steps) = run(plan, || case.rename());
                let context = format!("{:?} at {m}, failure {fail_at:?}", os(victim));
                if steps < m {
                    break;
                }
                let now = case.dir.snapshot();
                assert_all_present(&case, &now, &context);
                let Some((name, ino)) = created.take() else {
                    continue;
                };
                let stranger = ('f', b"stranger".to_vec(), ino);
                assert_eq!(now.get(&name), Some(&stranger), "{context}");
                let result = result.unwrap();
                if let Err(Error::Missing { files, moved, .. }) = &result
                    && !moved.is_empty()
                {
                    aside += 1;
                    assert!(files.is_empty(), "{context}");
                    for r in moved {
                        assert_eq!(now[&r.to], case.before[&r.from], "{context}");
                    }
                    assert!(!now.contains_key(OsStr::new(journal::NAME)), "{context}");
                    assert!(!now.keys().any(is_temp_name), "{context}");
                    continue;
                }
                if let Err(Error::Incomplete { files, .. }) = &result {
                    assert!(now.contains_key(OsStr::new(journal::NAME)), "{context}");
                    for s in files {
                        let at = s.now.as_ref().expect("reported as missing");
                        assert_eq!(now[at], case.before[&s.original], "{context}");
                    }
                }
                // Once the stranger is gone, everything can be settled.
                fs::remove_file(case.dir.path(&name)).unwrap();
                if result.is_ok() {
                    assert_eq!(case.dir.snapshot(), case.after, "{context}");
                    continue;
                }
                let last = case.recover();
                let now = case.dir.snapshot();
                match last.unwrap_or_else(|e| panic!("{context}: {e}")) {
                    Recovery::Clean => {
                        assert!(now == case.before || now == case.after, "{context}")
                    }
                    Recovery::RolledBack => assert_eq!(now, case.before, "{context}"),
                    Recovery::Completed(..) => assert_eq!(now, case.after, "{context}"),
                    // A file was moved aside while the stranger kept another
                    // at its name.
                    Recovery::Missing(_) | Recovery::Moved { .. } => {
                        assert_eq!(victim, b"temp", "{context}");
                        assert_all_present(&case, &now, &context);
                        assert!(!now.contains_key(OsStr::new(journal::NAME)));
                        assert!(!now.keys().any(is_temp_name), "{context}");
                    }
                }
            }
        }
    }
    assert!(aside > 0, "no blocked rollback was exercised");
}

/// Another program saves over a source, as editors do.
#[test]
fn a_replaced_source_is_not_lost() {
    for m in 1.. {
        let case = small();
        let path = case.dir.0.clone();
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let report = done.clone();
        let meddle = Box::new(move || {
            if fs::read(path.join("c")).is_ok_and(|c| c == b"three") {
                fs::write(path.join("new"), b"edited").unwrap();
                fs::rename(path.join("new"), path.join("c")).unwrap();
                report.set(true);
            }
        });
        let plan = Plan {
            meddle: Some((m, meddle)),
            ..Plan::default()
        };
        let (_, steps) = run(plan, || case.rename());
        if steps < m {
            break;
        }
        if !done.get() {
            continue;
        }
        let _ = case.recover();
        let now = case.dir.snapshot();
        for content in [&b"one"[..], b"two", b"edited"] {
            let count = now.values().filter(|v| v.1 == content).count();
            assert_eq!(count, 1, "step {m}");
        }
    }
}

fn refused(dir: &Temp, names: &[&[u8]]) {
    let names: Vec<_> = names.iter().map(|n| os(n)).collect();
    let before = dir.snapshot();
    for result in [plan(&dir.0, &names), rename(&dir.0, &names)] {
        assert!(matches!(result, Err(Error::Invalid { .. })), "{names:?}");
    }
    assert_eq!(dir.snapshot(), before);
}

#[test]
fn bad_input_moves_nothing() {
    let t = Temp::new();
    t.write(b"a.png", b"a");
    t.write(b"b", b"b");
    fs::create_dir(t.path("d")).unwrap();
    for names in [
        &[&b""[..]][..],
        &[b"."],
        &[b".."],
        &[b"d/x"],
        &[b"../a.png"],
        &[b"a\0"],
        &[b".rivvc-x"],
        &[b"b", b"b"],
        &[b"b", b"missing"],
        &[b"b", b"d"],
    ] {
        refused(&t, names);
    }
    let long = [&b"l."[..], &[b'x'; 253]].concat();
    t.write(&long, b"long extension");
    refused(&t, &[b"b", &long]);

    // Targets occupied by a file, a directory and a dangling symlink.
    t.write(b"001.png", b"other");
    refused(&t, &[b"a.png"]);
    fs::create_dir(t.path("001")).unwrap();
    refused(&t, &[b"b"]);
    fs::remove_dir(t.path("001")).unwrap();
    symlink("nowhere", t.path("001")).unwrap();
    refused(&t, &[b"b"]);
}

#[test]
fn extensions() {
    let ext = |n: &str| journal::extension(OsStr::new(n)).to_vec();
    assert_eq!(ext("a.tar.GZ"), b".GZ");
    assert_eq!(ext(".png"), b"");
    assert_eq!(ext(".a.png"), b".png");
    assert_eq!(ext("a."), b".");
    assert_eq!(ext("a"), b"");
}

#[test]
fn more_than_999_files_widen_the_numbers() {
    let t = Temp::new();
    let names: Vec<_> = (0..1001).map(|i| os(format!("{i}.p").as_bytes())).collect();
    for name in &names {
        fs::write(t.path(name), name.as_bytes()).unwrap();
    }
    assert_eq!(rename(&t.0, &names).unwrap().len(), 1001);
    assert_eq!(fs::read(t.path("0001.p")).unwrap(), b"0.p");
    assert_eq!(fs::read(t.path("1001.p")).unwrap(), b"1000.p");
    assert_eq!(fs::read_dir(&t.0).unwrap().count(), 1001);
}

#[test]
fn a_second_process_is_busy() {
    let case = small();
    let other = Dir::open(&case.dir.0).unwrap();
    assert!(other.lock().unwrap());
    assert!(matches!(case.rename(), Err(Error::Busy)));
    assert!(matches!(case.recover(), Err(Error::Busy)));
    drop(other);
    case.rename().unwrap();
}

#[test]
fn stale_journal_temporaries() {
    let case = small();
    let tmp = case.dir.path(".rivvc-rename.journal.tmp");
    fs::write(&tmp, b"rivvc-ren").unwrap();
    case.rename().unwrap();
    assert_eq!(case.dir.snapshot(), case.after);

    // Something else of that name is left alone and another name is used.
    let case = small();
    let tmp = case.dir.path(".rivvc-rename.journal.tmp");
    fs::write(&tmp, b"precious").unwrap();
    case.rename().unwrap();
    assert_eq!(fs::read(&tmp).unwrap(), b"precious");
}

fn entry(phase: Phase, ino: u64, from: &[u8], to: &[u8], index: usize) -> Entry {
    Entry {
        phase,
        ino,
        size: 0,
        mtime_ns: 0,
        from: os(from),
        temp: temp_name(7, index),
        to: os(to),
    }
}

const MAGIC_LEN: usize = b"rivvc-rename 2\n".len();

#[test]
fn a_damaged_slot_leaves_the_other() {
    let t = Temp::new();
    let good = encode_for_test(&[entry(Phase::One, 1, b"a", b"001", 0)]);
    for at in [4096, 8192] {
        for byte in at..at + 17 {
            let mut bytes = good.clone();
            bytes[byte] ^= 1;
            fs::write(t.path(journal::NAME), bytes).unwrap();
            let dir = Dir::open(&t.0).unwrap();
            let journal = Journal::read(&dir).ok().flatten().unwrap();
            assert_eq!(journal.entries[0].phase, Phase::One);
        }
    }
}

#[test]
fn crafted_journals_move_nothing() {
    let t = Temp::new();
    t.write(b"001", b"one");
    t.write(b"victim", b"victim");
    let ino = fs::metadata(t.path("001")).unwrap().ino();
    let path = t.path(journal::NAME);
    let one = |from: &[u8], to: &[u8]| entry(Phase::Two, ino, from, to, 0);

    let good = encode_for_test(&[one(b"a", b"001")]);
    let mut bad: Vec<Vec<u8>> = [
        one(b"../a", b"001"),
        one(b"/etc/a", b"001"),
        one(b"a", b"../001"),
        one(b"..", b"001"),
        one(b"a", b"victim"),
        one(b"a.png", b"001"),
        one(b"001", b"001"),
        one(b"a", b"01"),
        Entry {
            temp: os(b"victim"),
            ..one(b"a", b"001")
        },
        Entry {
            temp: temp_name(7, 1),
            ..one(b"a", b"001")
        },
    ]
    .into_iter()
    .map(|e| encode_for_test(&[e]))
    .collect();
    bad.push(encode_for_test(&[]));
    bad.push(encode_for_test(&[
        one(b"a", b"001"),
        entry(Phase::Two, ino, b"a", b"002", 1),
    ]));
    // The part before the two slots, which start blocks of their own.
    let head = MAGIC_LEN + 4 + 30 + 1 + 29 + 3 + 8;
    assert_eq!(good.len(), 2 * 4096 + 17);
    for len in 0..head {
        bad.push(good[..len].to_vec());
        let mut flipped = good.clone();
        flipped[len] ^= 1;
        bad.push(flipped);
    }
    for len in [head, 4096, 4096 + 17, 8192, good.len() - 1] {
        bad.push(good[..len].to_vec());
    }
    let mut both = good.clone();
    both[4096] ^= 1;
    both[8192] ^= 1;
    bad.push(both);
    bad.push([good.clone(), b"x".to_vec()].concat());

    let unchanged = |before: &Snapshot| {
        assert!(matches!(recover(&t.0), Err(Error::BadJournal(_))));
        assert!(matches!(rename(&t.0, &[os(b"001")]), Err(Error::Pending)));
        assert_eq!(&t.snapshot(), before);
    };
    for bytes in bad {
        fs::write(&path, bytes).unwrap();
        unchanged(&t.snapshot());
    }
    // Too large, a symlink to a good journal, a directory, a FIFO.
    fs::File::create(&path).unwrap().set_len(65 << 20).unwrap();
    assert!(matches!(recover(&t.0), Err(Error::BadJournal(_))));
    fs::remove_file(&path).unwrap();
    t.write(b"elsewhere", &good);
    symlink("elsewhere", &path).unwrap();
    unchanged(&t.snapshot());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    unchanged(&t.snapshot());
    fs::remove_dir(&path).unwrap();
    let fifo = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: the path is NUL terminated.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(matches!(recover(&t.0), Err(Error::BadJournal(_))));
}

#[test]
fn a_journal_cannot_move_strangers_or_replace_files() {
    let t = Temp::new();
    t.write(b"001", b"one");
    t.write(b"a", b"other");
    let ino = fs::metadata(t.path("001")).unwrap().ino();
    let put = |e: Entry| fs::write(t.path(journal::NAME), encode_for_test(&[e])).unwrap();
    let check = |gone: Option<&[u8]>| {
        let before = t.snapshot();
        match (recover(&t.0), gone) {
            (Ok(Recovery::Missing(m)), Some(name)) => assert_eq!(m, [os(name)]),
            (Ok(Recovery::Completed(r, m)), Some(name)) => {
                assert!(r.is_empty());
                assert_eq!(m, [os(name)]);
            }
            (Err(Error::Incomplete { .. }), None) => {}
            (Ok(Recovery::Moved { .. }), None) => panic!("moved a stranger"),
            (result, _) => panic!("{result:?}"),
        }
        let after = t.snapshot();
        for name in [&b"001"[..], b"a"] {
            assert_eq!(after[&os(name)], before[&os(name)]);
        }
        assert_eq!(
            after.contains_key(OsStr::new(journal::NAME)),
            gone.is_none()
        );
    };
    // Wrong inode, in either phase.
    put(entry(Phase::One, ino + 1000, b"b", b"001", 0));
    check(Some(b"b"));
    put(entry(Phase::Two, ino + 1000, b"b", b"001", 0));
    check(Some(b"b"));
    // Wrong inode under the temporary name: it may be ours after all.
    fs::write(t.path(temp_name(7, 0)), b"temp").unwrap();
    put(entry(Phase::One, ino + 1000, b"b", b"001", 0));
    check(None);
    // The original name is taken, and so is the target.
    let temp = fs::metadata(t.path(temp_name(7, 0))).unwrap().ino();
    put(entry(Phase::One, temp, b"a", b"001", 0));
    let before = t.snapshot();
    let moved = vec![Rename {
        from: os(b"a"),
        to: os(b"a-1"),
    }];
    let missing = Vec::new();
    assert_eq!(recover(&t.0).unwrap(), Recovery::Moved { moved, missing });
    let after = t.snapshot();
    assert_eq!(after[&os(b"a-1")], before[&temp_name(7, 0)]);
    for name in [&b"001"[..], b"a"] {
        assert_eq!(after[&os(name)], before[&os(name)]);
    }
    assert_eq!(after.len(), 3);
}

fn is_temp_name(name: &OsString) -> bool {
    name.as_bytes().starts_with(b".rivvc-tmp-")
}

/// Deleted or saved over while the rename was interrupted.
#[test]
fn vanished_files_do_not_keep_the_journal() {
    let total = run(Plan::default(), || small().rename()).1;
    for n in 1..=total {
        for name in ["001", "002", "c"] {
            for replace in [false, true] {
                let case = small();
                run(crashing(n), || case.rename());
                let context = format!("crash at {n}, {name}, replaced {replace}");
                let old = case.before[OsStr::new(name)].2;
                let Some(at) = case.dir.snapshot().into_iter().find(|f| f.1.2 == old) else {
                    panic!("{context}: lost");
                };
                let path = case.dir.path(&at.0);
                if replace {
                    case.dir.write(b"new", b"edited");
                    fs::rename(case.dir.path("new"), &path).unwrap();
                } else {
                    fs::remove_file(&path).unwrap();
                }
                let result = case.recover();
                let now = case.dir.snapshot();
                // Only a replacement under a temporary name keeps the journal.
                if replace && is_temp_name(&at.0) {
                    let Err(Error::Incomplete { files, .. }) = result else {
                        panic!("{context}: {result:?}");
                    };
                    assert!(files.iter().any(|s| s.now.as_ref() == Some(&at.0)));
                    assert!(now.contains_key(OsStr::new(journal::NAME)), "{context}");
                    assert_eq!(now[&at.0].1, b"edited", "{context}");
                    continue;
                }
                if replace {
                    assert!(now.values().any(|v| v.1 == b"edited"), "{context}");
                }
                assert!(result.is_ok(), "{context}: {result:?} {:?}", now.keys());
                assert_eq!(case.recover().unwrap(), Recovery::Clean, "{context}");
                assert!(!now.contains_key(OsStr::new(journal::NAME)), "{context}");
                let contents: Vec<_> = now.values().map(|v| &v.1[..]).collect();
                for (other, v) in &case.before {
                    if other != name {
                        assert!(contents.contains(&&v.1[..]), "{context}");
                    }
                }
                assert!(!now.keys().any(is_temp_name), "{context}");
            }
        }
    }
}

#[test]
fn a_file_deleted_during_a_failing_rename_is_reported() {
    let mut reported = 0;
    let total = run(Plan::default(), || small().rename()).1;
    for m in 1..=total {
        let case = small();
        let path = case.dir.path("c");
        let meddle = Box::new(move || {
            let _ = fs::remove_file(path);
        });
        let plan = Plan {
            meddle: Some((m, meddle)),
            ..Plan::default()
        };
        if let Some(Err(Error::Missing { files, .. })) = run(plan, || case.rename()).0 {
            assert_eq!(files, [os(b"c")], "step {m}");
            assert_eq!(case.recover().unwrap(), Recovery::Clean, "step {m}");
            reported += 1;
        }
    }
    assert!(reported > 0);
}

fn full(from: usize, full_in_place: bool) -> Plan {
    Plan {
        full_from: Some(from),
        full_in_place,
        ..Plan::default()
    }
}

/// Something fails and from then on the disk is full.
#[test]
fn a_disk_that_stays_full_leaves_the_old_names() {
    let total = run(Plan::default(), || small().rename()).1;
    let mut left = 0;
    for in_place in [false, true] {
        for from in 1..=total {
            for fail_at in [None].into_iter().chain((1..=total).map(Some)) {
                let case = small();
                let plan = Plan {
                    fail_at,
                    ..full(from, in_place)
                };
                let result = run(plan, || case.rename()).0.unwrap();
                let mut now = case.dir.snapshot();
                // Litter, if removing it was what failed.
                now.remove(OsStr::new(".rivvc-rename.journal.tmp"));
                let context = format!("full from {from} ({in_place}), failure {fail_at:?}");
                match result {
                    Ok(_) => assert_eq!(now, case.after, "{context}"),
                    Err(Error::Io(_)) => assert_eq!(now, case.before, "{context}"),
                    // Only where even overwriting fails.
                    Err(e) => {
                        assert!(in_place, "{context}: {e}");
                        left += 1;
                        case.check_recovery(&context);
                    }
                }
            }
        }
    }
    // Some need the journal to leave phase 2, which then cannot be written.
    assert!(left > 0);
}

/// The reported case: the disk fills up as phase 2 is to be recorded.
#[test]
fn a_disk_full_at_the_change_of_phase_needs_no_recovery() {
    let total = run(Plan::default(), || small().rename()).1;
    let mut failed = 0;
    for from in 1..=total {
        let case = small();
        let result = run(full(from, true), || case.rename()).0.unwrap();
        if let Err(e) = result {
            // Not the sync, after which the new phases may be read back.
            if matches!(e, Error::Io(_)) {
                assert_eq!(case.dir.snapshot(), case.before, "{from}");
                failed += 1;
            }
        }
    }
    assert!(failed > 5);
}

#[test]
fn recovery_on_a_full_disk() {
    let total = run(Plan::default(), || small().rename()).1;
    for n in 1..=total {
        for in_place in [false, true] {
            let case = small();
            run(crashing(n), || case.rename());
            let context = format!("crash at {n}, full ({in_place})");
            match run(full(1, in_place), || case.recover()).0.unwrap() {
                Ok(_) => assert!(
                    case.dir.snapshot() == case.before || case.dir.snapshot() == case.after,
                    "{context}"
                ),
                Err(e) => {
                    assert!(in_place, "{context}: {e}");
                    case.check_recovery(&context);
                }
            }
        }
    }
}

/// Three files that only their names tell apart.
fn twins() -> Case {
    let t = Temp::new();
    for (name, content) in [("001", "one"), ("002", "two"), ("c", "six")] {
        t.write(name.as_bytes(), content.as_bytes());
        set_mtime(&t.path(name));
    }
    Case::new(t, &[b"002", b"001", b"c"])
}

fn set_mtime(path: &Path) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// Gives every file another inode, as a remount of FAT does.
fn remount(case: &Case) {
    let old: Vec<_> = case.dir.snapshot().into_iter().collect();
    for (name, (_, content, ino)) in old {
        if name.as_bytes().starts_with(journal::NAME.as_bytes()) {
            continue;
        }
        let copy = case.dir.path("copy");
        fs::write(&copy, content).unwrap();
        set_mtime(&copy);
        assert_ne!(fs::metadata(&copy).unwrap().ino(), ino);
        fs::rename(copy, case.dir.path(name)).unwrap();
    }
}

fn contents(s: &Snapshot) -> Vec<(&OsString, &[u8])> {
    s.iter().map(|(name, v)| (name, &v.1[..])).collect()
}

fn fat(plan: Plan) -> Plan {
    Plan {
        unstable_inodes: true,
        ..plan
    }
}

#[test]
fn recovery_on_fat_survives_new_inodes() {
    let total = run(fat(Plan::default()), || twins().rename()).1;
    for n in 1..=total {
        // Also a failing rename, so that rollbacks are interrupted too.
        for fail_at in [None].into_iter().chain((1..n).map(Some)) {
            for k in 1.. {
                let case = twins();
                let plan = Plan {
                    fail_at,
                    ..crashing(n)
                };
                run(fat(plan), || case.rename());
                remount(&case);
                let (result, _) = run(fat(crashing(k)), || case.recover());
                remount(&case);
                let context = format!("crash at {n}, failure {fail_at:?}, then at {k}");
                let last = run(fat(Plan::default()), || case.recover()).0.unwrap();
                last.unwrap_or_else(|e| panic!("{context}: {e}"));
                let now = case.dir.snapshot();
                assert!(
                    contents(&now) == contents(&case.before)
                        || contents(&now) == contents(&case.after),
                    "{context}"
                );
                if result.is_some() {
                    break;
                }
            }
        }
    }
}

#[test]
fn elsewhere_new_inodes_are_strangers() {
    let case = twins();
    let total = run(Plan::default(), || twins().rename()).1;
    run(crashing(total / 2), || case.rename());
    remount(&case);
    let before = case.dir.snapshot();
    assert!(matches!(case.recover(), Err(Error::Incomplete { .. })));
    assert_eq!(case.dir.snapshot(), before);
}

/// On FAT a file at a name that another may have gone back to is not moved.
#[test]
fn fat_does_not_guess() {
    let t = Temp::new();
    t.write(b"001", b"one");
    set_mtime(&t.path("001"));
    let meta = fs::metadata(t.path("001")).unwrap();
    let put = |phase, from: &[u8], to: &[u8], index| Entry {
        size: meta.len(),
        mtime_ns: 1_000_000_000_000_000,
        ..entry(phase, 0, from, to, index)
    };
    // `001` is where the second was, or where the first went.
    let entries = [
        put(Phase::Two, b"a", b"001", 0),
        put(Phase::One, b"001", b"002", 1),
    ];
    fs::write(t.path(journal::NAME), encode_for_test(&entries)).unwrap();
    let result = run(fat(Plan::default()), || recover(&t.0)).0.unwrap();
    assert_eq!(result.unwrap(), Recovery::Missing(vec![os(b"a")]));
    assert_eq!(fs::read(t.path("001")).unwrap(), b"one");
}

#[test]
fn saved_order_survives_an_unrecorded_rename() {
    let case = small();
    let state = Temp::new();
    let listed = |names: &[&str]| -> Vec<saved::Entry> {
        let entry = |n: &&str| {
            let meta = fs::symlink_metadata(case.dir.path(n)).unwrap();
            saved::Entry {
                ino: meta.ino(),
                size: meta.len(),
                mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                name: n.into(),
            }
        };
        names.iter().map(entry).collect()
    };
    let order = listed(&["002", "001", "c"]);
    saved::save(&state.0, &case.dir.0, &order).unwrap();
    let load = |names: &[&str]| saved::load(&state.0, &case.dir.0, &listed(names));
    assert_eq!(load(&["001", "002", "c"]), Some(vec![1, 0, 2]));
    case.rename().unwrap();
    // The caller died before saving the new order: it is the natural one.
    assert_eq!(load(&["001", "002", "003"]), None);
}

const KILL_DIR: &str = "RIVVC_TEST_KILL_DIR";
const KILL_FILES: usize = 40;

fn numbered() -> Vec<OsString> {
    (1..=KILL_FILES).map(|i| format!("{i:03}").into()).collect()
}

/// Run by the next test in a process of its own: reverses the files forever.
#[test]
fn kill_child() {
    let Some(dir) = std::env::var_os(KILL_DIR) else {
        return;
    };
    let mut names = numbered();
    names.reverse();
    loop {
        rename(Path::new(&dir), &names).unwrap();
    }
}

#[test]
fn a_killed_process_is_recoverable() {
    let t = Temp::new();
    for (i, name) in numbered().iter().enumerate() {
        fs::write(t.path(name), i.to_string()).unwrap();
    }
    let mut seen = [0; 3];
    for round in 0..150u64 {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "order::rename::tests::kill_child"])
            .env(KILL_DIR, &t.0)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_micros(2000 + round * 7919 % 9000));
        child.kill().unwrap();
        child.wait().unwrap();
        match recover(&t.0).unwrap() {
            Recovery::Clean => seen[0] += 1,
            Recovery::RolledBack => seen[1] += 1,
            Recovery::Completed(..) => seen[2] += 1,
            Recovery::Missing(files) => panic!("round {round}: {files:?} not found"),
            Recovery::Moved { moved, .. } => panic!("round {round}: {moved:?} moved"),
        }
        let got: Vec<usize> = numbered()
            .iter()
            .map(|n| fs::read_to_string(t.path(n)).unwrap().parse().unwrap())
            .collect();
        let mut up = got.clone();
        up.sort_unstable();
        assert_eq!(up, (0..KILL_FILES).collect::<Vec<_>>(), "round {round}");
        assert!(got.is_sorted() || got.iter().rev().is_sorted(), "{got:?}");
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), KILL_FILES);
    }
    println!("clean, rolled back, completed: {seen:?}");
}

fn set_time(path: &Path, secs: u64) {
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// The last crash point of `case` at which `wanted` holds.
fn crashed(case: fn() -> Case, plan: fn(usize) -> Plan, wanted: fn(&Case) -> bool) -> Case {
    let total = run(plan(usize::MAX), || case().rename()).1;
    for n in (1..=total).rev() {
        let case = case();
        run(plan(n), || case.rename());
        if case.dir.path(journal::NAME).exists() && wanted(&case) {
            return case;
        }
    }
    panic!("no such crash point");
}

fn hidden(case: &Case) -> usize {
    case.dir
        .snapshot()
        .keys()
        .filter(|n| is_temp_name(n))
        .count()
}

/// Another time zone at the next mount.
#[test]
fn recovery_on_fat_survives_shifted_times() {
    let total = run(fat(Plan::default()), || twins().rename()).1;
    // A whole number of quarter hours, and one that only temporary names allow.
    for secs in [1_003_600, 996_400, 1_000_007] {
        for n in 1..=total {
            let case = twins();
            run(fat(crashing(n)), || case.rename());
            for name in case.dir.snapshot().into_keys() {
                if name != journal::NAME {
                    set_time(&case.dir.path(name), secs);
                }
            }
            let result = run(fat(Plan::default()), || case.recover()).0.unwrap();
            let context = format!("{secs}, crash at {n}: {result:?}");
            assert_eq!(hidden(&case), 0, "{context}");
            let now = case.dir.snapshot();
            if secs != 1_000_007 {
                result.expect(&context);
                assert!(
                    contents(&now) == contents(&case.before)
                        || contents(&now) == contents(&case.after),
                    "{context}"
                );
            }
        }
    }
}

#[test]
fn an_unrecognised_file_at_a_temporary_name_is_named() {
    for plan in [Plan::default(), fat(Plan::default())] {
        let case = crashed(twins, crashing, |c| hidden(c) == 3);
        let temp = case.dir.snapshot().into_keys().find(is_temp_name).unwrap();
        fs::remove_file(case.dir.path(&temp)).unwrap();
        fs::write(case.dir.path(&temp), b"longer than before").unwrap();
        let result = run(plan, || case.recover()).0.unwrap();
        let Err(Error::Incomplete { files, .. }) = result else {
            panic!("{result:?}");
        };
        assert!(files.iter().any(|s| s.now.as_ref() == Some(&temp)));
    }
}

/// A swap, then saved over while the journal was still there.
#[test]
fn a_finished_rename_is_not_rolled_back() {
    for plan in [Plan::default, || fat(Plan::default())] {
        let case = crashed(twins, crashing, |c| hidden(c) == 0);
        case.dir.write(b"new", b"edited");
        fs::rename(case.dir.path("new"), case.dir.path("001")).unwrap();
        let before = case.dir.snapshot();
        let result = run(plan(), || case.recover()).0.unwrap().unwrap();
        let Recovery::Completed(renamed, missing) = result else {
            panic!("{result:?}");
        };
        assert_eq!((renamed.len(), missing), (2, vec![os(b"002")]));
        let mut now = case.dir.snapshot();
        let backup = now.remove(OsStr::new("rivvc-rename.journal.bak"));
        assert_eq!(backup.is_some(), plan().unstable_inodes);
        let mut before = before;
        before.remove(OsStr::new(journal::NAME));
        assert_eq!(now, before);
    }
}

/// On FAT a power cut can leave a file under both names of a rename.
#[test]
fn a_file_under_two_names_is_reported_with_both() {
    let case = crashed(twins, crashing, |c| hidden(c) == 3);
    let temp = case.dir.snapshot().into_keys().find(is_temp_name).unwrap();
    let dir = Dir::open(&case.dir.0).unwrap();
    let entries = Journal::read(&dir).ok().flatten().unwrap().entries;
    let from = &entries.iter().find(|e| e.temp == temp).unwrap().from;
    fs::hard_link(case.dir.path(&temp), case.dir.path(from)).unwrap();
    drop(dir);
    let result = run(fat(Plan::default()), || case.recover()).0.unwrap();
    let Err(e @ Error::Incomplete { .. }) = result else {
        panic!("{result:?}");
    };
    let text = e.to_string();
    assert!(text.contains(&format!("{temp:?} and {from:?}")), "{text}");
}

#[test]
fn a_huge_sequence_number_is_refused() {
    let t = Temp::new();
    let mut bytes = encode_for_test(&[entry(Phase::One, 1, b"a", b"001", 0)]);
    let mut slot = u64::MAX.to_le_bytes().to_vec();
    slot.push(1);
    slot.extend(journal::fnv1a(&slot).to_le_bytes());
    bytes[8192..][..slot.len()].copy_from_slice(&slot);
    fs::write(t.path(journal::NAME), bytes).unwrap();
    assert!(matches!(recover(&t.0), Err(Error::BadJournal(_))));
}

#[test]
fn other_names() {
    let name = |from: &[u8], max| other_name(OsStr::from_bytes(from), 1, max);
    assert_eq!(name(b"a.png", 255), "a-1.png");
    assert_eq!(name(b".hidden", 255), "hidden-1");
    assert_eq!(name("\u{e9}\u{e9}.p".as_bytes(), 7), "\u{e9}-1.p");
    assert_eq!(name(&[b'n'; 255], 255).len(), 255);
}
