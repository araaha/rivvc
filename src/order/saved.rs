//! Per-folder persistence of a custom order.
//!
//! One file per folder, named by a hash of the folder's canonical path: magic,
//! `u32` length and bytes of that path, `u32` count, per image `u64` inode,
//! `u64` size, `i64` mtime in nanoseconds, `u32` length and name, and last a
//! `u64` checksum of all of it.

use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, DirEntryExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use super::journal::{fnv1a, take, take_array};
use crate::files::natural_cmp;

const MAGIC: &[u8] = b"rivvc-order 2\n";
const MAX_BYTES: u64 = 64 << 20;

/// An image of a folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    /// Of the name itself, not of what a symlink points to.
    pub ino: u64,
    pub size: u64,
    /// Modification time in nanoseconds since the epoch.
    pub mtime_ns: i64,
    pub name: OsString,
}

/// `$XDG_STATE_HOME/rivvc`, or `~/.local/state/rivvc`.
pub fn default_dir() -> Option<PathBuf> {
    dir_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn dir_from(state: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute(state).or_else(|| Some(absolute(home)?.join(".local/state")))?;
    Some(base.join("rivvc"))
}

/// The canonical folder path and the file that holds its order.
fn locate(state_dir: &Path, folder: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let folder = fs::canonicalize(folder)?;
    let file = state_dir.join(format!("{:016x}", fnv1a(folder.as_os_str().as_bytes())));
    Ok((folder, file))
}

/// Saves the order of `folder`. An order that is the natural one is not kept:
/// the saved file is removed.
pub fn save(state_dir: &Path, folder: &Path, order: &[Entry]) -> io::Result<()> {
    let (folder, file) = locate(state_dir, folder)?;
    if order.is_sorted_by(|a, b| natural_cmp(a.name.as_bytes(), b.name.as_bytes()).is_le()) {
        // Another folder with the same hash keeps its file.
        return match read(&file) {
            Ok(Some((path, _))) if path != folder => Ok(()),
            _ => match fs::remove_file(&file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
    }

    let mut bytes = MAGIC.to_vec();
    let put = |bytes: &mut Vec<u8>, s: &OsStr| {
        bytes.extend((s.len() as u32).to_le_bytes());
        bytes.extend(s.as_bytes());
    };
    put(&mut bytes, folder.as_os_str());
    bytes.extend((order.len() as u32).to_le_bytes());
    for entry in order {
        bytes.extend(entry.ino.to_le_bytes());
        bytes.extend(entry.size.to_le_bytes());
        bytes.extend(entry.mtime_ns.to_le_bytes());
        put(&mut bytes, &entry.name);
    }
    bytes.extend(fnv1a(&bytes).to_le_bytes());
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("too many files to save their order"));
    }

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)?;
    let temp = file.with_extension(format!("{}.tmp", std::process::id()));
    // Left over from a crash of a process with our id.
    let _ = fs::remove_file(&temp);
    let written = (|| {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        out.write_all(&bytes)?;
        out.sync_all()?;
        fs::rename(&temp, &file)?;
        File::open(state_dir)?.sync_all()
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// The saved order of `folder` applied to `current`, its files in natural
/// order: indices into `current`, each once. `None` means natural order, also
/// when nothing usable is saved.
///
/// Recover an interrupted rename before listing the folder.
pub fn load(state_dir: &Path, folder: &Path, current: &[Entry]) -> Option<Vec<usize>> {
    let order = reconcile(&saved_entries(state_dir, folder)?, current);
    (!order.iter().copied().eq(0..current.len())).then_some(order)
}

fn saved_entries(state_dir: &Path, folder: &Path) -> Option<Vec<Entry>> {
    let (folder, file) = locate(state_dir, folder).ok()?;
    let (path, saved) = read(&file).ok()??;
    (path == folder).then_some(saved)
}

/// Puts `paths`, the files of `folder` in natural order, in the saved order, if
/// there is one.
pub fn arrange(state_dir: &Path, folder: &Path, paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let Some(saved) = saved_entries(state_dir, folder) else {
        return paths;
    };
    // Listing the folder gives the inodes at once. Only files that are not the
    // ones saved under their names have to be looked at one by one.
    let listed: HashMap<OsString, u64> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| (e.file_name(), e.ino()))
        .collect();
    let known: HashMap<&OsStr, u64> = saved.iter().map(|e| (&*e.name, e.ino)).collect();
    let current = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default();
        let ino = listed.get(name).copied();
        let same = ino.is_some() && ino == known.get(name).copied();
        let looked = if same { None } else { entry(path).ok() };
        // A file that has just gone still has its place.
        looked.unwrap_or_else(|| Entry {
            ino: ino.unwrap_or(0),
            size: 0,
            mtime_ns: 0,
            name: name.to_owned(),
        })
    };
    let entries: Vec<Entry> = paths.iter().map(current).collect();
    let order = reconcile(&saved, &entries);
    let mut paths: Vec<Option<PathBuf>> = paths.into_iter().map(Some).collect();
    let taken = order.into_iter().filter_map(|i| paths[i].take());
    taken.collect()
}

fn entry(path: &Path) -> io::Result<Entry> {
    let m = path.symlink_metadata()?;
    Ok(Entry {
        ino: m.ino(),
        size: m.size(),
        mtime_ns: (m.mtime().saturating_mul(1_000_000_000)).saturating_add(m.mtime_nsec()),
        name: path.file_name().unwrap_or_default().to_owned(),
    })
}

struct Job {
    folder: PathBuf,
    files: Vec<PathBuf>,
}

/// What `Saver` has to do next, and whether it is to end.
#[derive(Default)]
struct Queue {
    job: Option<Job>,
    quit: bool,
}

/// Saves orders on a thread of its own. Of those that wait only the latest is
/// saved, and that is done before this is dropped.
pub struct Saver {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Saver {
    /// `failed` is called on that thread.
    pub fn new(
        state_dir: PathBuf,
        failed: impl Fn(io::Error) + Send + 'static,
    ) -> io::Result<Self> {
        let queue = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let shared = queue.clone();
        let thread = thread::Builder::new()
            .name("rivvc-order".into())
            .spawn(move || {
                let (queue, work) = &*shared;
                loop {
                    let idle = |q: &mut Queue| q.job.is_none() && !q.quit;
                    let waiting = queue.lock().unwrap_or_else(PoisonError::into_inner);
                    let job = work
                        .wait_while(waiting, idle)
                        .unwrap_or_else(PoisonError::into_inner)
                        .job
                        .take();
                    let Some(Job { folder, files }) = job else {
                        return;
                    };
                    if let Err(e) = save_files(&state_dir, &folder, &files) {
                        failed(e);
                    }
                }
            })?;
        Ok(Self {
            queue,
            thread: Some(thread),
        })
    }

    /// `files` are those of `folder` in their order.
    pub fn save(&self, folder: PathBuf, files: Vec<PathBuf>) {
        self.lock().job = Some(Job { folder, files });
        self.queue.1.notify_one();
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.lock().quit = true;
        self.queue.1.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn save_files(state_dir: &Path, folder: &Path, files: &[PathBuf]) -> io::Result<()> {
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        match entry(file) {
            Ok(entry) => entries.push(entry),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    if entries.is_empty() && !files.is_empty() {
        // The drive is gone, rather than every file.
        return Err(io::Error::other("the files cannot be found"));
    }
    save(state_dir, folder, &entries)
}

/// The folder and entries in `file`; `None` if it is damaged.
fn read(file: &Path) -> io::Result<Option<(PathBuf, Vec<Entry>)>> {
    let mut bytes = Vec::new();
    File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Ok(None);
    }
    Ok(decode(&bytes))
}

fn decode(bytes: &[u8]) -> Option<(PathBuf, Vec<Entry>)> {
    let (body, sum) = bytes.split_last_chunk::<8>()?;
    if u64::from_le_bytes(*sum) != fnv1a(body) {
        return None;
    }
    let mut input = body.strip_prefix(MAGIC)?;
    let string = |input: &mut &[u8]| {
        let len = u32::from_le_bytes(take_array(input)?);
        Some(OsString::from_vec(take(input, len as usize)?.to_vec()))
    };
    let path = PathBuf::from(string(&mut input)?);
    let count = u32::from_le_bytes(take_array(&mut input)?);
    let mut entries = Vec::new();
    for _ in 0..count {
        let ino = u64::from_le_bytes(take_array(&mut input)?);
        let size = u64::from_le_bytes(take_array(&mut input)?);
        let mtime_ns = i64::from_le_bytes(take_array(&mut input)?);
        let name = string(&mut input)?;
        entries.push(Entry {
            ino,
            size,
            mtime_ns,
            name,
        });
    }
    input.is_empty().then_some((path, entries))
}

/// Matches saved entries to current files by name and inode, then by inode,
/// size and mtime (renamed meanwhile; the inode alone may have been reused),
/// then by name (replaced or copied). Unmatched current
/// files follow in their natural order.
fn reconcile(saved: &[Entry], current: &[Entry]) -> Vec<usize> {
    let by_name: HashMap<&OsStr, usize> = current
        .iter()
        .enumerate()
        .map(|(i, e)| (e.name.as_os_str(), i))
        .collect();
    let mut found = vec![None; saved.len()];
    let mut used = vec![false; current.len()];

    for (slot, s) in found.iter_mut().zip(saved) {
        if let Some(&i) = by_name.get(s.name.as_os_str())
            && current[i].ino == s.ino
            && !used[i]
        {
            *slot = Some(i);
            used[i] = true;
        }
    }
    let key = |e: &Entry| (e.ino, e.size, e.mtime_ns);
    let mut by_ino: HashMap<_, VecDeque<usize>> = HashMap::new();
    for (i, e) in current.iter().enumerate() {
        if !used[i] {
            by_ino.entry(key(e)).or_default().push_back(i);
        }
    }
    for (slot, s) in found.iter_mut().zip(saved) {
        if slot.is_none()
            && let Some(i) = by_ino.get_mut(&key(s)).and_then(VecDeque::pop_front)
        {
            *slot = Some(i);
            used[i] = true;
        }
    }
    for (slot, s) in found.iter_mut().zip(saved) {
        if slot.is_none()
            && let Some(&i) = by_name.get(s.name.as_os_str())
            && !used[i]
        {
            *slot = Some(i);
            used[i] = true;
        }
    }

    let mut order: Vec<usize> = found.into_iter().flatten().collect();
    order.extend((0..current.len()).filter(|&i| !used[i]));
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_open_in_the_order_last_saved() {
        let base = std::env::temp_dir().join(format!("rivvc-saver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (state, folder) = (base.join("state"), base.join("folder"));
        fs::create_dir_all(&folder).unwrap();
        let paths = |names: &str| -> Vec<PathBuf> {
            names.chars().map(|c| folder.join(c.to_string())).collect()
        };
        for path in paths("abcd") {
            fs::write(path, "").unwrap();
        }
        assert_eq!(arrange(&state, &folder, paths("abcd")), paths("abcd"));
        let saver = Saver::new(state.clone(), |e| panic!("{e}")).unwrap();
        for order in ["bacd", "cabd", "dcab"] {
            saver.save(folder.clone(), paths(order));
        }
        drop(saver);
        assert_eq!(arrange(&state, &folder, paths("abcd")), paths("dcab"));
        // Names swapped behind our back: the order is that of the files.
        let swap = |a: &str, b: &str| fs::rename(folder.join(a), folder.join(b)).unwrap();
        let swap_ab = || {
            swap("a", "x");
            swap("b", "a");
            swap("x", "b");
        };
        swap_ab();
        assert_eq!(arrange(&state, &folder, paths("abcd")), paths("dcba"));
        swap_ab();
        // Renamed, gone and new files.
        fs::rename(folder.join("c"), folder.join("x")).unwrap();
        fs::remove_file(folder.join("a")).unwrap();
        fs::write(folder.join("e"), "").unwrap();
        assert_eq!(arrange(&state, &folder, paths("bdex")), paths("dxbe"));
        // Nothing is saved for a folder that has gone.
        assert!(save_files(&state, &folder, &paths("qr")).is_err());
        assert_eq!(arrange(&state, &folder, paths("bdex")), paths("dxbe"));
        save_files(&state, &folder, &paths("bdex")).unwrap();
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        fs::remove_dir_all(&base).unwrap();
    }

    fn entry(ino: u64, name: &[u8]) -> Entry {
        Entry {
            ino,
            size: ino * 10,
            mtime_ns: ino as i64,
            name: OsString::from_vec(name.to_vec()),
        }
    }

    /// A folder and a state directory, both removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("rivvc-saved-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("folder")).unwrap();
            fs::create_dir_all(dir.join("other")).unwrap();
            Temp(dir)
        }

        fn state(&self) -> PathBuf {
            self.0.join("state")
        }

        fn folder(&self) -> PathBuf {
            self.0.join("folder")
        }

        fn file(&self) -> PathBuf {
            locate(&self.state(), &self.folder()).unwrap().1
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn state_directory_ignores_relative_values() {
        let v = |s: &str| Some(OsString::from(s));
        assert_eq!(dir_from(v("/s"), v("/h")), Some("/s/rivvc".into()));
        let home = Some("/h/.local/state/rivvc".into());
        assert_eq!(dir_from(v("s"), v("/h")), home);
        assert_eq!(dir_from(v(""), v("/h")), home);
        assert_eq!(dir_from(None, v("h")), None);
        assert_eq!(dir_from(None, None), None);
    }

    #[test]
    fn round_trip_of_odd_names() {
        let t = Temp::new("odd");
        let natural = [
            entry(1, b"-a"),
            entry(2, b"b\nc"),
            entry(3, &[b'x'; 255]),
            entry(4, b"\xff\xfe"),
        ];
        let order = [3, 1, 0, 2].map(|i| natural[i].clone());
        save(&t.state(), &t.folder(), &order).unwrap();
        let got = load(&t.state(), &t.folder(), &natural);
        assert_eq!(got, Some(vec![3, 1, 0, 2]));
        assert_eq!(fs::read_dir(t.state()).unwrap().count(), 1);
    }

    #[test]
    fn natural_order_removes_the_file() {
        let t = Temp::new("natural");
        let natural = [entry(1, b"2"), entry(2, b"10")];
        let swapped = [natural[1].clone(), natural[0].clone()];
        save(&t.state(), &t.folder(), &swapped).unwrap();
        assert!(t.file().exists());
        save(&t.state(), &t.folder(), &natural).unwrap();
        assert!(!t.file().exists());
        assert_eq!(load(&t.state(), &t.folder(), &natural), None);
        save(&t.state(), &t.folder(), &natural).unwrap();
    }

    #[test]
    fn reconciles_with_changes() {
        let saved = [
            entry(3, b"c"),
            entry(1, b"a"),
            entry(9, b"gone"),
            entry(2, b"b"),
            entry(4, b"d"),
        ];
        // a was renamed to z, b replaced, e is new.
        let current = [
            entry(8, b"b"),
            entry(3, b"c"),
            entry(4, b"d"),
            entry(7, b"e"),
            entry(1, b"z"),
        ];
        assert_eq!(reconcile(&saved, &current), [1, 4, 0, 2, 3]);
    }

    #[test]
    fn a_rename_before_the_order_was_updated() {
        // Swapped names: inodes win over names.
        let saved = [entry(1, b"002"), entry(2, b"001")];
        let current = [entry(1, b"001"), entry(2, b"002")];
        assert_eq!(reconcile(&saved, &current), [0, 1]);
        // Hardlinks, each used once.
        let saved = [entry(5, b"b"), entry(5, b"a")];
        let current = [entry(5, b"001"), entry(5, b"002")];
        assert_eq!(reconcile(&saved, &current), [0, 1]);
        // A copy of the folder has other inodes.
        let saved = [entry(1, b"b"), entry(2, b"a")];
        let current = [entry(10, b"a"), entry(11, b"b")];
        assert_eq!(reconcile(&saved, &current), [1, 0]);
    }

    #[test]
    fn a_reused_inode_does_not_take_a_place() {
        let saved = [entry(2, b"b"), entry(1, b"a")];
        // `a` was deleted and its inode went to a new file.
        for reused in [
            Entry {
                size: 0,
                ..entry(1, b"0")
            },
            Entry {
                mtime_ns: 0,
                ..entry(1, b"0")
            },
        ] {
            let current = [reused, entry(2, b"b")];
            assert_eq!(reconcile(&saved, &current), [1, 0]);
        }
    }

    #[test]
    fn another_version_means_natural_order() {
        let t = Temp::new("version");
        let natural = [entry(1, b"a"), entry(2, b"b")];
        let swapped = [natural[1].clone(), natural[0].clone()];
        save(&t.state(), &t.folder(), &swapped).unwrap();
        let mut old = fs::read(t.file()).unwrap();
        old.truncate(old.len() - 8);
        old[MAGIC.len() - 2] = b'1';
        old.extend(fnv1a(&old).to_le_bytes());
        fs::write(t.file(), old).unwrap();
        assert_eq!(load(&t.state(), &t.folder(), &natural), None);
    }

    #[test]
    fn damaged_and_foreign_files_are_ignored() {
        let t = Temp::new("damaged");
        let natural = [entry(1, b"a"), entry(2, b"b")];
        let swapped = [natural[1].clone(), natural[0].clone()];
        save(&t.state(), &t.folder(), &swapped).unwrap();
        let good = fs::read(t.file()).unwrap();
        let load = || load(&t.state(), &t.folder(), &natural);
        for len in 0..good.len() {
            fs::write(t.file(), &good[..len]).unwrap();
            assert_eq!(load(), None);
            let mut flipped = good.clone();
            flipped[len] ^= 1;
            fs::write(t.file(), flipped).unwrap();
            assert_eq!(load(), None);
        }
        // A huge count with a right checksum allocates nothing for it.
        let mut huge = MAGIC.to_vec();
        huge.extend(0u32.to_le_bytes());
        huge.extend(u32::MAX.to_le_bytes());
        huge.extend(fnv1a(&huge).to_le_bytes());
        assert_eq!(decode(&huge), None);

        // Another folder's order under our name, as with a hash collision.
        let other = t.0.join("other");
        save(&t.state(), &other, &swapped).unwrap();
        let theirs = locate(&t.state(), &other).unwrap().1;
        fs::copy(theirs, t.file()).unwrap();
        assert_eq!(load(), None);
        save(&t.state(), &t.folder(), &natural).unwrap();
        assert!(t.file().exists());
    }
}
