//! Watches one folder and reports how its list of files changed.
//!
//! Only visible (not starting with `.`) regular files and symlinks to them
//! count, as in [`crate::files`]. The caller polls [`Watcher::fd`] for
//! `POLLIN` and then calls [`Watcher::read`], which never blocks and returns a
//! batch of [`Changes`] once the folder has settled.
//!
//! Events are applied to a model of the folder (hidden names included), where
//! every file remembers the name the caller knows it by. A batch is the
//! difference between the two, so renames through temporary names come out as
//! plain renames.
//!
//! A new file is reported when its writer closes it. Some get their name
//! without a close following (`linkat`), so while a created file is unready it
//! is checked again every half second: it is ready once nobody has it open for
//! writing, which a momentary read lease tells. Where leases
//! are not available (files of other users, some network and FUSE
//! filesystems), it must instead stay unchanged for 10 seconds; a writer
//! stalled that long is reported early, then as modified.
//!
//! Limitations: without leases, a file replacing a known one by `linkat` may
//! be reported as removed and later as added. Writes through another name of a
//! file (symlink target, hard link outside the folder) and renames of the
//! folder's parents are not seen.

use crate::files::natural_cmp;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Silence after the last event that ends a batch.
const QUIET: Duration = Duration::from_millis(40);
/// Silence required while the second half of a move is missing.
const UNPAIRED: Duration = Duration::from_millis(100);
/// Longest a change is held back.
const MAX_LATENCY: Duration = Duration::from_millis(500);
/// While known files are parked at hidden names, as in the middle of a bulk
/// rename, flushing would report them removed and lose track of them. So the
/// silence required is longer, and so is the longest wait.
const PARKED_QUIET: Duration = Duration::from_secs(2);
const PARKED_LATENCY: Duration = Duration::from_secs(10);
/// Interval between checks of unready files, and how long an empty one without
/// writers must stay unchanged.
const SETTLE: Duration = Duration::from_millis(500);
/// How long a file must stay unchanged if its writers cannot be told.
const STABLE: Duration = Duration::from_secs(10);
/// `fcntl` command choosing the signal for a broken lease; `libc` lacks it.
const F_SETSIG: libc::c_int = 10;
/// Reads of the inotify queue per call, so that a busy folder cannot keep the
/// caller inside [`Watcher::read`].
const MAX_READS: usize = 64;

/// Identity and content stamp of a file (of the target, for a symlink).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Meta {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
}

impl Meta {
    /// Equal to no real file: no inode is numbered zero.
    const UNKNOWN: Meta = Meta {
        dev: 0,
        ino: 0,
        size: 0,
        mtime_ns: 0,
    };

    fn new(m: &Metadata) -> Meta {
        Meta {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: m
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(m.mtime_nsec()),
        }
    }
}

/// One file of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub name: OsString,
    pub meta: Meta,
}

/// What happened to the folder since the previous batch.
///
/// Apply `removed` first, then all of `renamed` at once (so that swaps and
/// chains work), then `added`. `modified` uses the names after that. A file
/// removed and replaced by another of the same name is only `modified`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub added: Vec<OsString>,
    pub removed: Vec<OsString>,
    /// Pairs of old and new name.
    pub renamed: Vec<(OsString, OsString)>,
    pub modified: Vec<OsString>,
    /// Events were lost and the folder was listed again.
    pub rescan: bool,
    /// The folder was deleted, moved or unmounted. Nothing follows.
    pub gone: bool,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        *self == Changes::default()
    }

    /// Updates a set of file names.
    pub fn apply(&self, names: &mut HashSet<OsString>) {
        for name in &self.removed {
            names.remove(name);
        }
        for (old, _) in &self.renamed {
            names.remove(old);
        }
        names.extend(self.renamed.iter().map(|(_, new)| new.clone()));
        names.extend(self.added.iter().cloned());
    }

    fn sort(&mut self) {
        let cmp = |a: &OsString, b: &OsString| natural_cmp(a.as_bytes(), b.as_bytes());
        self.added.sort_unstable_by(cmp);
        self.removed.sort_unstable_by(cmp);
        self.modified.sort_unstable_by(cmp);
        self.renamed.sort_unstable_by(|a, b| cmp(&a.0, &b.0));
    }
}

/// The changes turning the listing `old` into `new`. Names must be unique
/// within each.
pub fn diff(old: &[FileEntry], new: &[FileEntry]) -> Changes {
    let mut changes = Changes::default();
    let mut gone: HashMap<&OsStr, Meta> = old.iter().map(|e| (&*e.name, e.meta)).collect();

    // The same file under the same name.
    let mut rest = Vec::new();
    for e in new {
        match gone.get(&*e.name) {
            Some(m) if (m.dev, m.ino) == (e.meta.dev, e.meta.ino) => {
                if *m != e.meta {
                    changes.modified.push(e.name.clone());
                }
                gone.remove(&*e.name);
            }
            _ => rest.push(e),
        }
    }

    // The same file under another name. The stamp must match too, as inode
    // numbers get reused.
    let mut sources: HashMap<Meta, Vec<&OsStr>> = HashMap::new();
    for e in old.iter().rev() {
        if gone.contains_key(&*e.name) {
            sources.entry(e.meta).or_default().push(&e.name);
        }
    }
    rest.retain(|e| match sources.get_mut(&e.meta).and_then(Vec::pop) {
        Some(from) => {
            changes.renamed.push((from.to_owned(), e.name.clone()));
            false
        }
        None => true,
    });
    for (from, _) in &changes.renamed {
        gone.remove(&**from);
    }

    // Another file under the same name.
    for e in rest {
        if gone.remove(&*e.name).is_some() {
            changes.modified.push(e.name.clone());
        } else {
            changes.added.push(e.name.clone());
        }
    }
    changes.removed = gone.into_keys().map(OsStr::to_owned).collect();
    changes.sort();
    changes
}

/// A file of the model.
struct Entry {
    /// The name the caller knows this file by.
    origin: Option<OsString>,
    /// Of the last successful stat; `None` if never, or not a regular file.
    meta: Option<Meta>,
    /// Created, and possibly still being written.
    unready: bool,
    /// Must be stat'ed before the next batch.
    stale: bool,
    /// When `meta` was last seen to change.
    changed: Option<Instant>,
}

impl Entry {
    fn new(unready: bool) -> Entry {
        Entry {
            origin: None,
            meta: None,
            unready,
            stale: true,
            changed: None,
        }
    }
}

fn hidden(name: &OsStr) -> bool {
    name.as_bytes().starts_with(b".")
}

struct Probe {
    meta: Meta,
    /// A symlink or a hard link: it gets no close-write.
    link: bool,
}

/// `Ok(None)` for anything but a regular file or a symlink to one; an error if
/// there is nothing at `path`.
fn probe(path: &Path) -> io::Result<Option<Probe>> {
    Ok(classify(path, std::fs::symlink_metadata(path)?))
}

fn classify(path: &Path, m: Metadata) -> Option<Probe> {
    let symlink = m.file_type().is_symlink();
    let m = if symlink {
        std::fs::metadata(path).ok()?
    } else {
        m
    };
    m.is_file().then(|| Probe {
        meta: Meta::new(&m),
        link: symlink || m.nlink() > 1,
    })
}

/// All regular files of `dir`, hidden ones included.
fn list(dir: &Path) -> io::Result<Vec<FileEntry>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // Fails if the file vanished meanwhile.
        let Ok(m) = entry.metadata() else {
            continue;
        };
        if let Some(p) = classify(&entry.path(), m) {
            out.push(FileEntry {
                name: entry.file_name(),
                meta: p.meta,
            });
        }
    }
    Ok(out)
}

/// Whether someone has the file open for writing; `None` if that cannot be
/// told. A read lease is refused while there is a writer. It is given up at
/// once; a writer arriving in between waits for that, and the signal telling
/// us so is one that is ignored by default (the usual `SIGIO` kills).
fn writers(path: &Path) -> Option<bool> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is open and these commands take integers.
    check(unsafe { libc::fcntl(fd, F_SETSIG, libc::SIGURG) }).ok()?;
    // SAFETY: as above.
    match check(unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK) }) {
        // Closing the file releases the lease.
        Ok(_) => Some(false),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Some(true),
        Err(_) => None,
    }
}

/// Whether a created file, unchanged for `age`, is complete.
fn settled(writers: Option<bool>, size: u64, age: Duration) -> bool {
    match writers {
        Some(true) => false,
        // A file just created may be empty because its writer is not yet
        // counted as one.
        Some(false) => size > 0 || age >= SETTLE,
        None => age >= STABLE,
    }
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Takes ownership of a descriptor just returned by the kernel.
fn owned(ret: libc::c_int) -> io::Result<OwnedFd> {
    let fd = check(ret)?;
    // SAFETY: `fd` is open and nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub struct Watcher {
    dir: PathBuf,
    epoll: OwnedFd,
    inotify: File,
    timer: File,

    /// The files the caller knows.
    known: HashMap<OsString, Meta>,
    /// The folder as of the last event read.
    model: HashMap<OsString, Entry>,
    /// Files between the two halves of a move, by cookie.
    moving: HashMap<u32, Entry>,
    /// Names emptied by a move or deletion since the last batch.
    vacated: Vec<OsString>,
    /// Number of known files now at hidden names.
    parked: usize,

    /// Times of the first and last event of the batch being collected.
    since: Option<(Instant, Instant)>,
    /// The first batch is ready without waiting.
    immediate: bool,
    overflow: bool,
    gone: bool,
    /// `gone` has been reported.
    dead: bool,
}

impl Watcher {
    /// Watches `dir`. `known` are the names the caller has listed; how the
    /// folder differs from them by now is the first batch. Hidden names in
    /// `known` are ignored and changes to such files are never reported, so a
    /// caller showing a hidden file has to look after it itself.
    ///
    /// Stats every file of the folder before returning: call it after the
    /// first image is shown, possibly on a worker thread.
    pub fn new(dir: &Path, known: impl IntoIterator<Item = OsString>) -> io::Result<Watcher> {
        let path = CString::new(dir.as_os_str().as_bytes())?;
        // SAFETY: plain system calls without pointer arguments.
        let (epoll, inotify, timer) = unsafe {
            (
                owned(libc::epoll_create1(libc::EPOLL_CLOEXEC))?,
                owned(libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC))?,
                owned(libc::timerfd_create(
                    libc::CLOCK_MONOTONIC,
                    libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
                ))?,
            )
        };
        let mask = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_EXCL_UNLINK
            | libc::IN_ONLYDIR;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        check(unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), mask) })?;
        for fd in [&inotify, &timer] {
            let mut event = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: 0,
            };
            // SAFETY: both descriptors are open and `event` is valid.
            check(unsafe {
                libc::epoll_ctl(
                    epoll.as_raw_fd(),
                    libc::EPOLL_CTL_ADD,
                    fd.as_raw_fd(),
                    &mut event,
                )
            })?;
        }
        let mut w = Watcher {
            dir: dir.to_path_buf(),
            epoll,
            inotify: inotify.into(),
            timer: timer.into(),
            known: HashMap::new(),
            model: HashMap::new(),
            moving: HashMap::new(),
            vacated: Vec::new(),
            parked: 0,
            since: None,
            immediate: false,
            overflow: false,
            gone: false,
            dead: false,
        };
        let (listing, written) = w.snapshot()?;
        w.known = known
            .into_iter()
            .filter(|n| !hidden(n))
            .map(|n| (n, Meta::UNKNOWN))
            .collect();
        for e in listing {
            let mut entry = Entry::new(false);
            entry.meta = Some(e.meta);
            entry.stale = false;
            if let Some(meta) = w.known.get_mut(&e.name) {
                entry.origin = Some(e.name.clone());
                // Left unknown, a file written meanwhile counts as modified.
                if !written.contains(&e.name) {
                    *meta = e.meta;
                }
            }
            w.model.insert(e.name, entry);
        }
        let differs = w
            .model
            .iter()
            .any(|(name, e)| !hidden(name) && w.known.get(name) != e.meta.as_ref())
            || w.known.keys().any(|name| !w.model.contains_key(name));
        if differs || w.gone {
            let now = Instant::now();
            w.since = Some((now, now));
            w.immediate = true;
            w.arm(Duration::ZERO)?;
        }
        Ok(w)
    }

    /// The descriptor to poll for `POLLIN`.
    pub fn fd(&self) -> RawFd {
        self.epoll.as_raw_fd()
    }

    /// Takes in pending events and returns the changes once they have settled.
    ///
    /// Never waits for events, but stats the files they touched, and lists the
    /// whole folder (see [`Watcher::rescan`]) if events were lost.
    pub fn read(&mut self) -> io::Result<Option<Changes>> {
        // Clears an expiration; there may be none.
        let _ = self.timer.read(&mut [0; 8]);
        self.drain()?;
        if self.dead {
            return Ok(None);
        }
        // Without events, an unready file may still have become ready.
        let unready = self.unready();
        if self.since.is_none() && unready > 0 {
            self.refresh();
            if self.unready() < unready {
                let now = Instant::now();
                self.since = Some((now, now));
                self.immediate = true;
            } else {
                self.arm(SETTLE)?;
            }
        }
        let Some((first, last)) = self.since else {
            return Ok(None);
        };
        // After lost events the folder is listed again, so there is no point
        // in waiting for any particular one.
        let wait = if self.overflow {
            QUIET
        } else if self.parked > 0 {
            PARKED_QUIET
        } else if !self.moving.is_empty() {
            UNPAIRED
        } else {
            QUIET
        };
        let deadline = (first + self.latency()).min(last + wait);
        let now = Instant::now();
        if now < deadline && !self.immediate && !self.gone {
            self.arm(deadline - now)?;
            return Ok(None);
        }
        if self.overflow && !self.gone {
            return self.recover();
        }

        // Events that arrive while stat'ing make the results doubtful.
        self.refresh();
        if self.drain()? > 0 && !self.gone {
            if Instant::now() < first + self.latency() && !self.immediate {
                self.arm(QUIET)?;
                return Ok(None);
            }
            self.refresh();
        }
        // The second drain may have found that events were lost.
        if self.overflow && !self.gone {
            return self.recover();
        }
        let mut changes = self.flush();
        changes.rescan = self.overflow;
        changes.gone = self.gone;
        self.overflow = false;
        self.dead = self.gone;
        if self.unready() > 0 && !self.dead {
            self.arm(SETTLE)?;
        } else {
            self.disarm()?;
        }
        Ok((!changes.is_empty()).then_some(changes))
    }

    /// Longest the pending changes may be held back.
    fn latency(&self) -> Duration {
        if self.parked > 0 && !self.overflow {
            PARKED_LATENCY
        } else {
            MAX_LATENCY
        }
    }

    /// Makes up for lost events, to be retried later on failure.
    fn recover(&mut self) -> io::Result<Option<Changes>> {
        match self.rescan() {
            Ok(changes) => Ok(Some(changes)),
            Err(e) => {
                self.arm(MAX_LATENCY)?;
                Err(e)
            }
        }
    }

    /// Number of visible files waiting to become ready.
    fn unready(&self) -> usize {
        self.model
            .iter()
            .filter(|(name, e)| e.unready && !hidden(name))
            .count()
    }

    /// Lists the folder again and returns how it differs from what the caller
    /// knows, discarding pending events. If the folder is no longer there,
    /// the result has `gone` set.
    ///
    /// Stats every file of the folder before returning: call it after the
    /// first image is shown, possibly on a worker thread.
    pub fn rescan(&mut self) -> io::Result<Changes> {
        let mut changes = Changes {
            rescan: true,
            ..Changes::default()
        };
        if self.dead {
            return Ok(changes);
        }
        let listing = match self.snapshot() {
            Ok((listing, _)) => listing,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.gone = true;
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        if !self.gone {
            let old: Vec<FileEntry> = self
                .known
                .drain()
                .map(|(name, meta)| FileEntry { name, meta })
                .collect();
            let new: Vec<FileEntry> = listing
                .iter()
                .filter(|e| !hidden(&e.name))
                .cloned()
                .collect();
            changes = diff(&old, &new);
            changes.rescan = true;
            self.model.clear();
            for e in listing {
                let mut entry = Entry::new(false);
                entry.meta = Some(e.meta);
                entry.stale = false;
                if !hidden(&e.name) {
                    entry.origin = Some(e.name.clone());
                    self.known.insert(e.name.clone(), e.meta);
                }
                self.model.insert(e.name, entry);
            }
        }
        self.moving.clear();
        self.vacated.clear();
        self.parked = 0;
        self.since = None;
        self.immediate = false;
        self.overflow = false;
        changes.gone = self.gone;
        self.dead = self.gone;
        self.disarm()?;
        Ok(changes)
    }

    /// Lists the folder, retrying while it changes underneath. The events up to
    /// then are dropped, as the listing reflects them; returns also the names
    /// they say were written.
    fn snapshot(&mut self) -> io::Result<(Vec<FileEntry>, HashSet<OsString>)> {
        let mut written = HashSet::new();
        self.discard(&mut written)?;
        let mut listing = list(&self.dir)?;
        for _ in 0..3 {
            if !self.discard(&mut written)? {
                break;
            }
            listing = list(&self.dir)?;
        }
        Ok((listing, written))
    }

    /// Drops queued events, noting written names and the folder's demise.
    /// Returns whether there were any.
    fn discard(&mut self, written: &mut HashSet<OsString>) -> io::Result<bool> {
        let mut any = false;
        let mut buf = [0; 16 * 1024];
        for _ in 0..MAX_READS {
            let Some(n) = self.read_events(&mut buf)? else {
                break;
            };
            any = true;
            for event in Events(&buf[..n]) {
                if event.mask & SELF_GONE != 0 {
                    self.gone = true;
                } else if event.mask & (libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO) != 0 {
                    written.insert(event.name.to_owned());
                }
            }
        }
        Ok(any)
    }

    fn read_events(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        loop {
            match self.inotify.read(buf) {
                Ok(n) => return Ok((n > 0).then_some(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Applies queued events to the model; returns how many reads had any.
    fn drain(&mut self) -> io::Result<usize> {
        let mut buf = [0; 16 * 1024];
        let mut reads = 0;
        while reads < MAX_READS {
            let Some(n) = self.read_events(&mut buf)? else {
                break;
            };
            reads += 1;
            self.process(&buf[..n]);
        }
        Ok(reads)
    }

    fn process(&mut self, buf: &[u8]) {
        if self.dead {
            return;
        }
        for event in Events(buf) {
            self.event(&event);
            let now = Instant::now();
            let first = self.since.map_or(now, |(first, _)| first);
            self.since = Some((first, now));
        }
    }

    fn take(&mut self, name: &OsStr) -> Option<Entry> {
        let entry = self.model.remove(name)?;
        if hidden(name) && entry.origin.is_some() {
            self.parked -= 1;
        }
        Some(entry)
    }

    fn put(&mut self, name: &OsStr, entry: Entry) {
        self.take(name);
        if hidden(name) && entry.origin.is_some() {
            self.parked += 1;
        }
        self.model.insert(name.to_owned(), entry);
    }

    fn event(&mut self, event: &Event) {
        let Event {
            mask, cookie, name, ..
        } = *event;
        let has = |bits| mask & bits != 0;
        let dir = has(libc::IN_ISDIR);
        if has(SELF_GONE) {
            self.gone = true;
        } else if has(libc::IN_Q_OVERFLOW) {
            self.overflow = true;
        } else if has(libc::IN_MOVED_FROM) {
            if let Some(entry) = self.take(name) {
                self.moving.insert(cookie, entry);
            }
            self.vacated.push(name.to_owned());
        } else if has(libc::IN_MOVED_TO) {
            // Whatever was there is replaced.
            self.take(name);
            let moved = self.moving.remove(&cookie);
            if !dir {
                let mut entry = moved.unwrap_or_else(|| Entry::new(false));
                entry.stale = true;
                self.put(name, entry);
            }
        } else if has(libc::IN_DELETE) {
            self.take(name);
            self.vacated.push(name.to_owned());
        } else if has(libc::IN_CREATE) {
            self.take(name);
            if !dir {
                // Decided now: the other name of a hard link may soon be gone.
                let link = matches!(probe(&self.dir.join(name)), Ok(Some(p)) if p.link);
                self.put(name, Entry::new(!link));
            }
        } else if has(libc::IN_CLOSE_WRITE) {
            let mut entry = self.take(name).unwrap_or_else(|| Entry::new(false));
            entry.unready = false;
            entry.stale = true;
            self.put(name, entry);
        }
    }

    /// Stats the files that events have touched.
    fn refresh(&mut self) {
        // A vacated name that is occupied without an event saying so: the
        // files were exchanged (`RENAME_EXCHANGE`).
        for name in std::mem::take(&mut self.vacated) {
            if !self.model.contains_key(&name) && probe(&self.dir.join(&name)).is_ok() {
                self.put(&name, Entry::new(false));
            }
        }
        let mut unready = Vec::new();
        let now = Instant::now();
        for (name, entry) in &mut self.model {
            if !entry.stale && !entry.unready {
                continue;
            }
            let path = self.dir.join(name);
            // On error the file has moved on; an event will tell where.
            let Ok(found) = probe(&path) else {
                continue;
            };
            entry.stale = false;
            // Nothing to wait for if it is a link or not a file at all.
            entry.unready &= found.as_ref().is_some_and(|p| !p.link);
            let meta = found.map(|p| p.meta);
            if entry.meta != meta {
                entry.changed = None;
            }
            entry.meta = meta;
            let age = now - *entry.changed.get_or_insert(now);
            if let Some(m) = meta.filter(|_| entry.unready) {
                entry.unready = !settled(writers(&path), m.size, age);
            }
            if entry.unready {
                unready.push(name.clone());
            }
        }
        if unready.is_empty() {
            return;
        }
        // A hard link to a known file whose other name is gone by now.
        let known: HashSet<Meta> = self.known.values().copied().collect();
        for name in unready {
            if let Some(entry) = self.model.get_mut(&name) {
                entry.unready = !entry.meta.is_some_and(|m| known.contains(&m));
            }
        }
    }

    /// Compares the model with what the caller knows, which it then becomes.
    fn flush(&mut self) -> Changes {
        let mut changes = Changes::default();
        let mut known = std::mem::take(&mut self.known);
        let mut now = HashMap::with_capacity(known.len());
        let mut new = Vec::new();
        for (name, entry) in &mut self.model {
            let meta = entry.meta.filter(|_| !entry.unready && !hidden(name));
            let origin = entry.origin.take();
            let Some(meta) = meta else {
                continue;
            };
            entry.origin = Some(name.clone());
            now.insert(name.clone(), meta);
            new.push((origin, name, meta));
        }
        // Each known name is the origin of at most one file.
        let mut before = Vec::with_capacity(new.len());
        for (origin, ..) in &new {
            before.push(origin.as_ref().and_then(|o| known.remove(o)));
        }
        for ((origin, name, meta), before) in new.into_iter().zip(before) {
            match (origin, before) {
                (Some(origin), Some(before)) => {
                    if before != meta {
                        changes.modified.push(name.clone());
                    }
                    if origin != *name {
                        changes.renamed.push((origin, name.clone()));
                    }
                }
                // Replaced by another file, or by itself.
                _ => match known.remove(name) {
                    Some(before) if before != meta => changes.modified.push(name.clone()),
                    Some(_) => {}
                    None => changes.added.push(name.clone()),
                },
            }
        }
        changes.removed = known.into_keys().collect();
        changes.sort();
        self.known = now;
        self.moving.clear();
        self.parked = 0;
        self.since = None;
        self.immediate = false;
        changes
    }

    fn arm(&self, after: Duration) -> io::Result<()> {
        // A zero value would disarm the timer.
        self.set_timer(after.max(Duration::from_nanos(1)))
    }

    fn disarm(&self) -> io::Result<()> {
        self.set_timer(Duration::ZERO)
    }

    fn set_timer(&self, after: Duration) -> io::Result<()> {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let value = libc::itimerspec {
            it_interval: zero,
            it_value: libc::timespec {
                tv_sec: after.as_secs() as libc::time_t,
                tv_nsec: after.subsec_nanos() as libc::c_long,
            },
        };
        // SAFETY: `value` is valid and the old value is not asked for.
        check(unsafe {
            libc::timerfd_settime(self.timer.as_raw_fd(), 0, &value, std::ptr::null_mut())
        })?;
        Ok(())
    }
}

/// The watch is over.
const SELF_GONE: u32 =
    libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT | libc::IN_IGNORED;

struct Event<'a> {
    mask: u32,
    cookie: u32,
    name: &'a OsStr,
}

/// The records of an inotify read: four native-endian 32-bit fields (watch,
/// mask, cookie, length) followed by `length` bytes of NUL-padded name.
struct Events<'a>(&'a [u8]);

impl<'a> Iterator for Events<'a> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        let (header, rest) = self.0.split_first_chunk::<16>()?;
        let field = |i: usize| u32::from_ne_bytes(std::array::from_fn(|j| header[4 * i + j]));
        let (name, rest) = rest.split_at_checked(field(3) as usize)?;
        self.0 = rest;
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        Some(Event {
            mask: field(1),
            cookie: field(2),
            name: OsStr::from_bytes(&name[..end]),
        })
    }
}

#[cfg(test)]
mod tests;
