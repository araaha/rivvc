//! The persistent thumbnail cache, shared by all rivvc processes.
//!
//! `index` is a header followed by fixed-size records, all little-endian, and
//! `thumbs.N.data` holds the JPEGs, N being the generation in the header. Both
//! are only appended to, apart from the last-used stamps. Writers hold
//! `flock` on `lock`. Compaction writes new files and commits by renaming the
//! new index over the old one, so an open file never shrinks, and a reader
//! still on the old generation keeps valid data.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Stamp, jpeg};
use crate::decode::Image;

const MAGIC: &[u8; 8] = b"RVVCIDX1";
const RECORD_MAGIC: u32 = u32::from_le_bytes(*b"RVVR");
const VERSION: u32 = 1;
/// Size of a record, and of the header.
pub(super) const RECORD: u64 = 80;
/// Where the checksum of a record sits; it covers everything before.
const SUM_AT: usize = 64;
const LAST_USED_AT: usize = 72;
/// Longest colour or alpha JPEG.
const MAX_BLOB: u32 = 4 << 20;
/// A longer index is damaged.
const MAX_INDEX: u64 = 256 << 20;
const TOUCH_AFTER_SECS: u64 = 86_400;

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A word-at-a-time FNV variant: detects damage, not tampering.
fn checksum(data: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ data.len() as u64;
    let mut add = |w: u64| h = (h ^ w).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(23);
    let (words, rest) = data.as_chunks::<8>();
    words.iter().for_each(|w| add(u64::from_le_bytes(*w)));
    rest.iter().for_each(|&b| add(u64::from(b)));
    h
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    mtime_ns: i64,
    size: u64,
    offset: u64,
    color_len: u32,
    alpha_len: u32,
    data_sum: u64,
    last_used: u64,
    /// Position of the record in the index.
    at: u64,
}

impl Entry {
    fn matches(&self, stamp: &Stamp) -> bool {
        (self.mtime_ns, self.size) == (stamp.mtime_ns, stamp.size)
    }

    fn len(&self) -> u64 {
        u64::from(self.color_len) + u64::from(self.alpha_len)
    }

    fn encode(&self, (dev, ino): (u64, u64)) -> [u8; RECORD as usize] {
        let mut r = [0; RECORD as usize];
        r[0..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        r[4..8].copy_from_slice(&self.color_len.to_le_bytes());
        r[8..12].copy_from_slice(&self.alpha_len.to_le_bytes());
        let words = [
            dev,
            ino,
            self.mtime_ns as u64,
            self.size,
            self.offset,
            self.data_sum,
        ];
        for (dst, w) in r[16..SUM_AT].as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *dst = w.to_le_bytes();
        }
        let sum = checksum(&r[..SUM_AT]);
        r[SUM_AT..LAST_USED_AT].copy_from_slice(&sum.to_le_bytes());
        r[LAST_USED_AT..].copy_from_slice(&self.last_used.to_le_bytes());
        r
    }

    fn decode(r: &[u8; RECORD as usize], at: u64) -> Option<((u64, u64), Self)> {
        let u32_at = |i: usize| u32::from_le_bytes(r[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_le_bytes(r[i..i + 8].try_into().unwrap());
        if u32_at(0) != RECORD_MAGIC || u64_at(SUM_AT) != checksum(&r[..SUM_AT]) {
            return None;
        }
        let (color_len, alpha_len) = (u32_at(4), u32_at(8));
        if color_len == 0 || color_len > MAX_BLOB || alpha_len > MAX_BLOB {
            return None;
        }
        let entry = Self {
            mtime_ns: u64_at(32) as i64,
            size: u64_at(40),
            offset: u64_at(48),
            color_len,
            alpha_len,
            data_sum: u64_at(56),
            last_used: u64_at(LAST_USED_AT),
            at,
        };
        entry.offset.checked_add(entry.len())?;
        Some(((u64_at(16), u64_at(24)), entry))
    }
}

fn header(generation: u64) -> [u8; RECORD as usize] {
    let mut h = [0; RECORD as usize];
    h[..8].copy_from_slice(MAGIC);
    h[8..12].copy_from_slice(&VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&(RECORD as u32).to_le_bytes());
    h[16..24].copy_from_slice(&generation.to_le_bytes());
    let sum = checksum(&h[..24]);
    h[24..32].copy_from_slice(&sum.to_le_bytes());
    h
}

/// Opens a regular file for reading and writing, never following a symlink or
/// blocking on a FIFO. std adds O_CLOEXEC.
fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// Removes something that is in the way of a cache file.
fn remove(path: &Path) {
    if fs::remove_file(path).is_err() {
        let _ = fs::remove_dir(path);
    }
}

fn data_path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("thumbs.{generation}.data"))
}

fn data_generation(name: &str) -> Option<u64> {
    name.strip_prefix("thumbs.")?
        .strip_suffix(".data")?
        .parse()
        .ok()
}

/// One generation as seen by this process.
struct Files {
    index: Arc<File>,
    data: Arc<File>,
    /// Device and inode of `index`.
    id: (u64, u64),
    generation: u64,
    /// The index has been read up to here.
    scanned: u64,
    /// The last record of every file.
    map: HashMap<(u64, u64), Entry>,
}

impl Files {
    /// `None` if the cache is missing or damaged.
    fn open(dir: &Path) -> Option<Self> {
        let index = open_regular(&dir.join("index"), &mut OpenOptions::new()).ok()?;
        let meta = index.metadata().ok()?;
        let mut h = [0; RECORD as usize];
        index.read_exact_at(&mut h, 0).ok()?;
        let generation = u64::from_le_bytes(h[16..24].try_into().unwrap());
        if h != header(generation) {
            return None;
        }
        let data = open_regular(&data_path(dir, generation), &mut OpenOptions::new()).ok()?;
        let mut files = Self {
            index: Arc::new(index),
            data: Arc::new(data),
            id: (meta.dev(), meta.ino()),
            generation,
            scanned: RECORD,
            map: HashMap::new(),
        };
        files.scan().then_some(files)
    }

    /// Reads the records appended since the last call. False if damaged.
    fn scan(&mut self) -> bool {
        let Ok(len) = self.index.metadata().map(|m| m.len()) else {
            return false;
        };
        if len > MAX_INDEX {
            return false;
        }
        let mut buf = [0; 512 * RECORD as usize];
        while self.scanned + RECORD <= len {
            let whole = (len - self.scanned) / RECORD * RECORD;
            let chunk = &mut buf[..whole.min(512 * RECORD) as usize];
            if self.index.read_exact_at(chunk, self.scanned).is_err() {
                return false;
            }
            for record in chunk.as_chunks::<{ RECORD as usize }>().0 {
                match Entry::decode(record, self.scanned) {
                    Some((file, entry)) => {
                        self.map.insert(file, entry);
                    }
                    // The last one may still be being written: look again.
                    None if self.scanned + 2 * RECORD > len => return true,
                    None => {}
                }
                self.scanned += RECORD;
            }
        }
        true
    }

    fn read(&self, entry: &Entry) -> Option<Vec<u8>> {
        // Both lengths were validated when the record was parsed.
        let mut data = vec![0; entry.len() as usize];
        self.data.read_exact_at(&mut data, entry.offset).ok()?;
        (checksum(&data) == entry.data_sum).then_some(data)
    }
}

pub struct DiskCache {
    dir: PathBuf,
    /// In bytes; 0 disables the cache.
    limit: u64,
    files: Mutex<Option<Files>>,
    /// `flock` only excludes other open file descriptions, not other threads.
    /// `None` if the cache is disabled.
    writer: Option<Mutex<Writer>>,
}

struct Writer {
    lock: File,
    /// The mtime of `dir` when it was last swept.
    swept: Option<(i64, i64)>,
}

/// A compressed thumbnail, ready to be written.
pub(super) struct Encoded {
    /// The colour JPEG followed by the alpha JPEG.
    blob: Vec<u8>,
    color_len: usize,
}

/// Creates `dir` and the lock file as needed.
fn open_lock(dir: &Path) -> io::Result<File> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let path = dir.join("lock");
    // Nobody can be locking something that is not a regular file.
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        remove(&path);
    }
    open_regular(&path, OpenOptions::new().create(true))
}

/// Releases the `flock`.
struct Flock<'a>(&'a File);

impl<'a> Flock<'a> {
    fn new(file: &'a File) -> io::Result<Self> {
        loop {
            // SAFETY: a valid descriptor.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Self(file));
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

impl Drop for Flock<'_> {
    fn drop(&mut self) {
        // SAFETY: a valid descriptor.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl DiskCache {
    /// Creates `dir` if needed. A `limit_mb` of 0 disables the cache. The index
    /// is read on first use, and a damaged one is rebuilt on the next write.
    pub fn open(dir: &Path, limit_mb: u64) -> io::Result<Self> {
        let limit = limit_mb.saturating_mul(1 << 20);
        let writer = if limit == 0 {
            None
        } else {
            let lock = open_lock(dir)?;
            Some(Mutex::new(Writer { lock, swept: None }))
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            limit,
            files: Mutex::new(None),
            writer,
        })
    }

    /// Picks up what other processes did: a replaced index or new records.
    fn refresh(&self, files: &mut Option<Files>) {
        let id = fs::symlink_metadata(self.dir.join("index"))
            .ok()
            .map(|m| (m.dev(), m.ino()));
        match files {
            Some(f) if Some(f.id) == id => {
                if !f.scan() {
                    *files = None;
                }
            }
            _ => *files = Files::open(&self.dir),
        }
    }

    /// The entry for `stamp`, and the generation it belongs to.
    fn find(&self, stamp: &Stamp) -> Option<(Entry, Arc<File>, Arc<File>)> {
        self.writer.as_ref()?;
        let key = (stamp.dev, stamp.ino);
        let mut files = lock_mutex(&self.files);
        let hit = |f: &Option<Files>| {
            let f = f.as_ref()?;
            let entry = f.map.get(&key).filter(|e| e.matches(stamp))?;
            Some((*entry, f.index.clone(), f.data.clone()))
        };
        let found = hit(&files).or_else(|| {
            self.refresh(&mut files);
            hit(&files)
        })?;
        // At most daily, and without the lock: records never move, and writing
        // into a replaced index does no harm.
        let now = now();
        if now.saturating_sub(found.0.last_used) >= TOUCH_AFTER_SECS {
            let _ = found
                .1
                .write_all_at(&now.to_le_bytes(), found.0.at + LAST_USED_AT as u64);
            if let Some(e) = files.as_mut().and_then(|f| f.map.get_mut(&key)) {
                e.last_used = now;
            }
        }
        Some(found)
    }

    /// Whether a thumbnail is stored, without reading it.
    pub fn contains(&self, stamp: &Stamp) -> bool {
        self.find(stamp).is_some()
    }

    pub fn get(&self, stamp: &Stamp) -> Option<Image> {
        let (entry, _, data) = self.find(stamp)?;
        let mut blob = vec![0; entry.len() as usize];
        let image = data
            .read_exact_at(&mut blob, entry.offset)
            .ok()
            .filter(|()| checksum(&blob) == entry.data_sum)
            .and_then(|()| {
                let (color, alpha) = blob.split_at(entry.color_len as usize);
                jpeg::decode(color, alpha)
            });
        if image.is_none() {
            // Forget it, so that `put` stores it again.
            if let Some(f) = lock_mutex(&self.files).as_mut() {
                f.map.remove(&(stamp.dev, stamp.ino));
            }
        }
        image
    }

    /// Stores a thumbnail, as made by [`super::thumbnail`].
    pub fn put(&self, stamp: &Stamp, thumb: &Image) -> io::Result<()> {
        match self.encode(thumb)? {
            Some(encoded) => self.write(stamp, &encoded),
            None => Ok(()),
        }
    }

    /// The part of [`Self::put`] that needs no lock. `None` if there is nothing
    /// to store.
    pub(super) fn encode(&self, thumb: &Image) -> io::Result<Option<Encoded>> {
        if self.writer.is_none() {
            return Ok(None);
        }
        let Some((mut blob, alpha)) = jpeg::encode(thumb) else {
            return Err(io::Error::other("cannot compress thumbnail"));
        };
        let color_len = blob.len();
        blob.extend_from_slice(&alpha);
        // What compaction could not keep must not be stored, or every write
        // would compact again.
        if color_len.max(alpha.len()) > MAX_BLOB as usize
            || blob.len() as u64 + 2 * RECORD > self.limit / 4 * 3
        {
            return Ok(None);
        }
        Ok(Some(Encoded { blob, color_len }))
    }

    /// Waits for other writers, and compacts when the cache is full.
    pub(super) fn write(&self, stamp: &Stamp, encoded: &Encoded) -> io::Result<()> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let Encoded { blob, color_len } = encoded;
        let color_len = *color_len;
        let alpha_len = blob.len() - color_len;

        let mut writer = lock_mutex(writer);
        let Writer { lock, swept } = &mut *writer;
        // The directory may have been removed, and another process be locking a
        // new file.
        let _flock = loop {
            let flock = Flock::new(lock)?;
            let held = lock.metadata()?;
            if fs::symlink_metadata(self.dir.join("lock"))
                .is_ok_and(|m| (m.dev(), m.ino()) == (held.dev(), held.ino()))
            {
                break flock;
            }
            drop(flock);
            *lock = open_lock(&self.dir)?;
            *swept = None;
        };
        let key = (stamp.dev, stamp.ino);
        {
            let mut files = lock_mutex(&self.files);
            self.refresh(&mut files);
            if files.is_none() {
                drop(files);
                self.rewrite()?;
                files = lock_mutex(&self.files);
            }
            let Some(f) = files.as_mut() else {
                return Err(io::Error::other("cannot rebuild the thumbnail cache"));
            };
            // Leftovers count against the limit. They can only have appeared if
            // the directory changed, which spares reading it every time.
            let meta = fs::metadata(&self.dir)?;
            let changed = Some((meta.mtime(), meta.mtime_nsec()));
            if *swept != changed {
                self.sweep(f.generation)?;
                *swept = changed;
            }
            if f.map.get(&key).is_some_and(|e| e.matches(stamp)) {
                return Ok(());
            }
            let offset = f.data.metadata()?.len();
            // Data first: a record must never point at what is not there.
            f.data.write_all_at(blob, offset)?;
            let len = f.index.metadata()?.len();
            let at = len.next_multiple_of(RECORD);
            // Pad over a torn record; zeros fail the checksum.
            f.index
                .write_all_at(&[0; RECORD as usize][..(at - len) as usize], len)?;
            let entry = Entry {
                mtime_ns: stamp.mtime_ns,
                size: stamp.size,
                offset,
                color_len: color_len as u32,
                alpha_len: alpha_len as u32,
                data_sum: checksum(blob),
                last_used: now(),
                at,
            };
            f.index.write_all_at(&entry.encode(key), at)?;
            f.scan();
            let index_len = at + RECORD;
            let total = (offset.saturating_add(blob.len() as u64)).saturating_add(index_len);
            if total <= self.limit && index_len <= MAX_INDEX / 2 {
                return Ok(());
            }
        }
        self.rewrite()
    }

    /// Removes other generations and temporary files, such as a killed
    /// compaction leaves. The caller holds the flock, and `current` is what the
    /// index names now. Readers of removed files keep them open.
    fn sweep(&self, current: u64) -> io::Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else { continue };
            if data_generation(name).is_some_and(|n| n != current) || name.ends_with(".tmp") {
                remove(&self.dir.join(name));
            }
        }
        Ok(())
    }

    /// Writes a new generation holding the most recently used entries of the
    /// current one, or nothing if that is damaged. The caller holds the flock.
    fn rewrite(&self) -> io::Result<()> {
        // Read afresh for the current last-used stamps.
        let old = Files::open(&self.dir);
        // Make room first. With no usable index, nothing is known to be stale.
        if let Some(old) = &old {
            self.sweep(old.generation)?;
        }
        let mut generation = old.as_ref().map_or(0, |f| f.generation);
        for entry in fs::read_dir(&self.dir)? {
            if let Some(n) = entry?.file_name().to_str().and_then(data_generation) {
                generation = generation.max(n);
            }
        }
        let generation = generation.wrapping_add(1);

        let mut keep = Vec::new();
        if let Some(old) = &old {
            let mut all: Vec<_> = old.map.iter().collect();
            all.sort_by_key(|(_, e)| std::cmp::Reverse((e.last_used, e.at)));
            // Down to three quarters, so that this stays rare.
            let mut room = (self.limit / 4 * 3).saturating_sub(RECORD);
            let count = (MAX_INDEX / 4 / RECORD) as usize;
            for (&file, &entry) in all.into_iter().take(count) {
                let Some(left) = room.checked_sub(entry.len() + RECORD) else {
                    break;
                };
                room = left;
                keep.push((file, entry));
            }
        }

        let fresh = |path: &Path| {
            remove(path);
            open_regular(path, OpenOptions::new().create_new(true))
        };
        let data = fresh(&data_path(&self.dir, generation))?;
        let mut index = header(generation).to_vec();
        let mut offset = 0;
        // Oldest first: position breaks ties between equal stamps.
        for (file, mut entry) in keep.into_iter().rev() {
            let Some(blob) = old.as_ref().and_then(|f| f.read(&entry)) else {
                continue;
            };
            data.write_all_at(&blob, offset)?;
            entry.offset = offset;
            offset += entry.len();
            index.extend_from_slice(&entry.encode(file));
        }
        let tmp = self.dir.join("index.tmp");
        fresh(&tmp)?.write_all_at(&index, 0)?;
        let path = self.dir.join("index");
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir(&path)?;
        }
        // The commit point.
        fs::rename(&tmp, &path)?;

        self.sweep(generation)?;
        *lock_mutex(&self.files) = Files::open(&self.dir);
        Ok(())
    }
}
