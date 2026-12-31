//! Decides what to thumbnail next, on its own threads, and keeps the results in
//! a byte-budgeted memory cache.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::cache::Encoded;
use super::{DiskCache, Stamp, THUMB_SIZE, thumbnail};
use crate::decode::{self, DecodeError, Format, Image};

/// Workers used for anything that is not on screen.
const BACKGROUND_THREADS: usize = 4;
/// Full images waiting to become thumbnails.
const MAX_OFFERS: usize = 2;
/// The most a thumbnail can take.
const LARGEST: usize = (THUMB_SIZE * THUMB_SIZE * 4) as usize;
/// Compressed thumbnails waiting for the disk; further ones are not cached.
const MAX_WRITES: usize = 256;
/// Memory that concurrent decodes may take, unless one alone needs more.
const DECODE_BUDGET: u64 = 2 << 30;
/// Immediate retries of a visible file that changed while it was read.
const STALE_RETRIES: u8 = 3;

/// What to thumbnail beyond the visible cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Background {
    /// The next and previous pages, then the rest of the folder.
    #[default]
    Folder,
    /// The next and previous pages.
    Nearby,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    Forward,
    Backward,
}

/// Which items are on screen.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct View {
    /// Indices into the item list.
    pub visible: Range<usize>,
    pub cursor: usize,
    /// The way the user is scrolling.
    pub direction: Direction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Unique, and stays with the file through reordering and renaming.
    pub id: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// `None` for no disk cache; see [`super::default_dir`].
    pub cache_dir: Option<PathBuf>,
    pub cache_limit_mb: u64,
    pub memory_limit_mb: u64,
    pub background: Background,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            cache_dir: None,
            cache_limit_mb: super::DEFAULT_CACHE_LIMIT_MB,
            memory_limit_mb: super::DEFAULT_MEMORY_LIMIT_MB,
            background: Background::default(),
        }
    }
}

/// What has happened since the last [`Scheduler::take`].
#[derive(Debug, Default)]
pub struct Batch {
    pub ready: Vec<(u64, Arc<Image>)>,
    /// Files that cannot be shown, and why.
    pub failed: Vec<(u64, String)>,
    /// Files with no thumbnail because they are only rendered when opened
    /// (SVG), to be shown as a placeholder. Not failures.
    pub on_demand: Vec<u64>,
}

/// A view clamped to the list, and the order it implies: visible cells from the
/// cursor outwards, the next page, the previous page, then everything else.
#[derive(Debug, Clone, Default)]
pub(super) struct Plan {
    len: usize,
    visible: Range<usize>,
    cursor: usize,
    forward: bool,
    background: Background,
}

/// The `k`th of `start..end` going outwards from `c`, which lies inside.
fn outward(c: usize, start: usize, end: usize, k: usize) -> usize {
    let (left, right) = (c - start, end - 1 - c);
    let both = left.min(right);
    if k <= 2 * both {
        if k % 2 == 1 {
            c + k.div_ceil(2)
        } else {
            c - k / 2
        }
    } else if right > left {
        c + k - both
    } else {
        c - (k - both)
    }
}

impl Plan {
    pub(super) fn new(len: usize, view: &View, background: Background) -> Self {
        let end = view.visible.end.min(len);
        let start = view.visible.start.min(end);
        Self {
            len,
            visible: start..end,
            cursor: view.cursor.clamp(start, end.saturating_sub(1).max(start)),
            forward: view.direction == Direction::Forward,
            background,
        }
    }

    /// Items after and before the visible range, the scroll direction first.
    fn sides(&self) -> [usize; 2] {
        let after = self.len - self.visible.end;
        let before = self.visible.start;
        if self.forward {
            [after, before]
        } else {
            [before, after]
        }
    }

    /// The index `distance` items beyond the visible range on a side.
    fn beyond(&self, side: usize, distance: usize) -> usize {
        if (side == 0) == self.forward {
            self.visible.end + distance
        } else {
            self.visible.start - 1 - distance
        }
    }

    /// The `k`th index to work on.
    pub(super) fn at(&self, mut k: usize) -> Option<usize> {
        let page = self.visible.len();
        if k < page {
            let Range { start, end } = self.visible;
            return Some(outward(self.cursor, start, end, k));
        }
        k -= page;
        if self.background == Background::Off {
            return None;
        }
        let sides = self.sides();
        let pages = sides.map(|n| n.min(page));
        for (side, &n) in pages.iter().enumerate() {
            if k < n {
                return Some(self.beyond(side, k));
            }
            k -= n;
        }
        if self.background == Background::Nearby {
            return None;
        }
        // The rest, alternating while both sides last.
        let rest = [sides[0] - pages[0], sides[1] - pages[1]];
        let both = rest[0].min(rest[1]);
        let (side, distance) = if k < 2 * both {
            (k % 2, k / 2)
        } else {
            (usize::from(rest[1] > rest[0]), k - both)
        };
        (distance < rest[side]).then(|| self.beyond(side, pages[side] + distance))
    }

    /// Smaller is more important: the class (0 visible, 1 next page, 2 previous
    /// page, 3 rest) and the distance within it.
    fn rank(&self, i: usize) -> (u8, usize) {
        let Range { start, end } = self.visible;
        if self.visible.contains(&i) {
            return (0, i.abs_diff(self.cursor));
        }
        let (after, distance) = if i >= end {
            (true, i - end)
        } else {
            (false, start - 1 - i)
        };
        let class = if distance >= self.visible.len() {
            3
        } else if after == self.forward {
            1
        } else {
            2
        };
        (class, distance)
    }
}

struct Slot {
    id: u64,
    path: Arc<Path>,
    /// Bumped when the contents may have changed, to drop stale results.
    generation: u64,
    busy: bool,
    /// Set if it failed, holding the key of the contents if they are known.
    failed: Option<Option<Stamp>>,
    /// Set if it is only rendered when opened, to the key of its contents.
    on_demand: Option<Stamp>,
    /// Its thumbnail has been made, so it is not loaded again only to fill the
    /// disk cache, even if writing to that failed.
    stored: bool,
    /// Times in a row it changed while being read.
    stale: u8,
}

struct State {
    items: Vec<Slot>,
    index_of: HashMap<u64, usize>,
    view: View,
    background: Background,
    plan: Plan,
    /// Position in `plan`: everything before has been looked at.
    next: usize,
    /// Each with the key of what it was made from.
    memory: HashMap<u64, (Arc<Image>, Stamp)>,
    /// The keys of the latest thumbnails, kept when those are dropped.
    seen: HashMap<u64, Stamp>,
    used: usize,
    budget: usize,
    offers: VecDeque<(u64, Arc<Image>, Stamp)>,
    /// A worker is on an offer.
    offering: bool,
    batch: Batch,
    /// Undecodable contents, for this session.
    broken: HashMap<Stamp, String>,
    generation: u64,
    running: usize,
    running_background: usize,
    /// Each made from the contents with that key.
    writes: VecDeque<(Stamp, Encoded)>,
    /// The writer is on one.
    writing: bool,
    idle_signalled: bool,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    write_work: Condvar,
    decodes: DecodeBudget,
    event: File,
    disk: Option<DiskCache>,
}

/// Bounds the memory taken by the decodes running at once.
struct DecodeBudget {
    used: Mutex<u64>,
    freed: Condvar,
    limit: u64,
}

struct Reserved<'a>(&'a DecodeBudget, u64);

impl DecodeBudget {
    fn new(limit: u64) -> Self {
        Self {
            used: Mutex::new(0),
            freed: Condvar::new(),
            limit,
        }
    }

    /// Waits until `bytes` fit; one decode may always run.
    fn reserve(&self, bytes: u64) -> Reserved<'_> {
        let used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        let mut used = self
            .freed
            .wait_while(used, |u| *u > 0 && u.saturating_add(bytes) > self.limit)
            .unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_add(bytes);
        Reserved(self, bytes)
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        *self.0.used.lock().unwrap_or_else(|e| e.into_inner()) -= self.1;
        self.0.freed.notify_all();
    }
}

/// Roughly what decoding `data` for a thumbnail takes, going by its header.
/// AVIF and JPEG XL include the library's own memory.
fn decode_cost(data: &[u8]) -> u64 {
    let le = |at: usize, n: usize| {
        data.get(at..at + n)
            .map(|b| b.iter().rev().fold(0, |v, &b| v << 8 | u64::from(b)))
    };
    let be = |at: usize, n: usize| {
        data.get(at..at + n)
            .map(|b| b.iter().fold(0, |v, &b| v << 8 | u64::from(b)))
    };
    let size = match decode::sniff(data) {
        Some(Format::Png) => be(16, 4).zip(be(20, 4)),
        Some(Format::Gif) => le(6, 2).zip(le(8, 2)),
        Some(Format::Webp) => match data.get(12..16) {
            Some(b"VP8X") => le(24, 3).zip(le(27, 3)).map(|(w, h)| (w + 1, h + 1)),
            Some(b"VP8 ") => le(26, 2)
                .zip(le(28, 2))
                .map(|(w, h)| (w & 0x3fff, h & 0x3fff)),
            Some(b"VP8L") => le(21, 4).map(|v| ((v & 0x3fff) + 1, (v >> 14 & 0x3fff) + 1)),
            _ => None,
        },
        Some(Format::Jpeg) => return data.len() as u64 + jpeg_cost(data),
        Some(Format::Avif | Format::Jxl) => {
            // Without headers the decode fails, at little cost.
            let peak = decode::probe(data).map_or(0, |p| p.peak_bytes);
            return data.len() as u64 + peak;
        }
        // Not decoded here.
        Some(Format::Svg) | None => return data.len() as u64,
    };
    // Unreadable headers go by the file size.
    let pixels = size.map_or(data.len() as u64, |(w, h)| w.saturating_mul(h));
    let pixels = pixels.min(decode::MAX_PIXELS as u64);
    data.len() as u64 + pixels * 4
}

/// Baseline JPEGs are decoded scaled down and take next to nothing; other kinds
/// hold the whole image.
fn jpeg_cost(data: &[u8]) -> u64 {
    let mut at = 2;
    while let Some(&[0xff, marker, a, b]) = data.get(at..at + 4) {
        match marker {
            // A fill byte.
            0xff => at += 1,
            0xc0 | 0xc1 | 0xc9 => return 0,
            0xc2 | 0xc3 | 0xc5..=0xc7 | 0xca | 0xcb | 0xcd..=0xcf => {
                let Some(&[h0, h1, w0, w1]) = data.get(at + 5..at + 9) else {
                    break;
                };
                let pixels = u64::from(u16::from_be_bytes([h0, h1]))
                    * u64::from(u16::from_be_bytes([w0, w1]));
                return pixels.min(decode::MAX_PIXELS as u64) * 4;
            }
            _ => at += 2 + usize::from(u16::from_be_bytes([a, b])),
        }
    }
    0
}

enum Work {
    Load {
        /// Whether the pixels are wanted, or only the disk cache filled.
        pixels: bool,
        /// Whether the thumbnail had been made when this was picked.
        stored: bool,
    },
    Offer(Arc<Image>, Stamp),
}

struct Job {
    id: u64,
    path: Arc<Path>,
    generation: u64,
    background: bool,
    work: Work,
}

enum Outcome {
    /// A thumbnail, the key of its contents, and whether it is new.
    Thumb(Arc<Image>, Stamp, bool),
    /// The disk cache has it already.
    Stored,
    Failed(String, Option<Stamp>),
    /// Not to be decoded unasked: see [`DecodeError::OnDemand`].
    OnDemand(Stamp),
    /// The file changed under us.
    Stale,
}

fn cost(img: &Image) -> usize {
    img.pixels.len() * 4 + size_of::<Image>()
}

impl State {
    fn replan(&mut self) {
        self.plan = Plan::new(self.items.len(), &self.view, self.background);
        self.next = 0;
        self.idle_signalled = false;
    }

    fn rank(&self, id: u64) -> (u8, usize) {
        self.index_of
            .get(&id)
            .map_or((u8::MAX, 0), |&i| self.plan.rank(i))
    }

    fn forget(&mut self, id: u64) {
        if let Some((img, _)) = self.memory.remove(&id) {
            self.used -= cost(&img);
        }
    }

    /// Resident thumbnails that `rank` may push out, least important last.
    /// Visible ones stay, and the rest of the folder pushes out nothing.
    fn victims(&self, rank: (u8, usize)) -> Vec<((u8, usize), u64)> {
        if rank.0 >= 3 {
            return Vec::new();
        }
        let mut victims: Vec<_> = self
            .memory
            .keys()
            .map(|&id| (self.rank(id), id))
            .filter(|&(r, _)| r.0 > 0 && r > rank)
            .collect();
        victims.sort_unstable();
        victims
    }

    fn has_room(&self, rank: (u8, usize)) -> bool {
        rank.0 == 0
            || self.used + LARGEST <= self.budget
            || (rank.0 < 3
                && self.memory.keys().any(|&id| {
                    let r = self.rank(id);
                    r.0 > 0 && r > rank
                }))
    }

    /// Keeps `img` if its importance earns the room.
    fn insert(&mut self, id: u64, img: Arc<Image>, stamp: Stamp) -> bool {
        self.forget(id);
        let rank = self.rank(id);
        let size = cost(&img);
        if self.used + size > self.budget {
            let mut victims = self.victims(rank);
            let freeable: usize = victims.iter().map(|v| cost(&self.memory[&v.1].0)).sum();
            // Visible thumbnails are kept even over budget.
            if rank.0 > 0 && self.used - freeable + size > self.budget {
                return false;
            }
            while self.used + size > self.budget {
                let Some((_, victim)) = victims.pop() else {
                    break;
                };
                self.forget(victim);
            }
        }
        self.used += size;
        self.memory.insert(id, (img, stamp));
        true
    }

    /// Back under budget, as far as the visible thumbnails allow.
    fn trim(&mut self) {
        if self.used <= self.budget {
            return;
        }
        let mut victims = self.victims((0, usize::MAX));
        while self.used > self.budget {
            let Some((_, victim)) = victims.pop() else {
                break;
            };
            self.forget(victim);
        }
    }

    fn pick(&mut self, disk: bool) -> Option<Job> {
        // One at a time, which bounds the full images held.
        if !self.offering
            && let Some((id, img, stamp)) = self.offers.pop_front()
            && let Some(&i) = self.index_of.get(&id)
        {
            self.offering = true;
            let slot = &self.items[i];
            return Some(Job {
                id,
                path: slot.path.clone(),
                generation: slot.generation,
                background: false,
                work: Work::Offer(img, stamp),
            });
        }
        while let Some(i) = self.plan.at(self.next) {
            let slot = &self.items[i];
            if slot.busy
                || slot.failed.is_some()
                || slot.on_demand.is_some()
                || self.memory.contains_key(&slot.id)
            {
                self.next += 1;
                continue;
            }
            let rank = self.plan.rank(i);
            let pixels = self.has_room(rank);
            if !pixels && (slot.stored || !disk) {
                self.next += 1;
                continue;
            }
            let background = rank.0 > 0;
            if background && self.running_background >= BACKGROUND_THREADS {
                return None;
            }
            self.next += 1;
            let slot = &mut self.items[i];
            slot.busy = true;
            return Some(Job {
                id: slot.id,
                path: slot.path.clone(),
                generation: slot.generation,
                background,
                work: Work::Load {
                    pixels,
                    stored: slot.stored,
                },
            });
        }
        None
    }

    fn idle(&self) -> bool {
        self.running == 0
            && self.writes.is_empty()
            && !self.writing
            && self.offers.is_empty()
            && self.plan.at(self.next).is_none()
    }

    /// Frees the slot a load was on. The plan may have moved past it while it
    /// was busy, so a visible one still without a thumbnail rewinds the plan.
    /// Returns whether it did.
    fn release(&mut self, job: &Job) -> bool {
        let Some(&i) = self.index_of.get(&job.id) else {
            return false;
        };
        let slot = &mut self.items[i];
        if slot.generation != job.generation {
            return false;
        }
        slot.busy = false;
        let rewind = self.plan.rank(i).0 == 0
            && slot.failed.is_none()
            && slot.on_demand.is_none()
            && slot.stale <= STALE_RETRIES
            && !self.memory.contains_key(&slot.id);
        if rewind {
            self.next = 0;
        }
        rewind
    }

    /// The slot a job was made for, if it still means the same file.
    fn slot_of(&mut self, job: &Job) -> Option<&mut Slot> {
        let &i = self.index_of.get(&job.id)?;
        Some(&mut self.items[i]).filter(|s| s.generation == job.generation)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn signal(&self) {
        // Only fails if the counter is full, and then the fd is readable.
        let _ = (&self.event).write(&1u64.to_ne_bytes());
    }

    fn worker(&self) {
        let mut state = self.lock();
        while !state.shutdown {
            let Some(job) = state.pick(self.disk.is_some()) else {
                if !state.idle_signalled && state.idle() {
                    state.idle_signalled = true;
                    self.signal();
                }
                state = self.work.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            state.running += 1;
            state.running_background += usize::from(job.background);
            drop(state);

            let outcome = catch_unwind(AssertUnwindSafe(|| self.execute(&job)))
                .unwrap_or_else(|_| Outcome::Failed("decoder panicked".into(), None));
            state = self.lock();
            let store = self.deliver(&mut state, &job, outcome);
            if matches!(job.work, Work::Load { .. }) && state.release(&job) {
                self.work.notify_one();
            }
            if let Some((img, stamp)) = store
                && let Some(disk) = &self.disk
            {
                // Delivered first: the screen need not wait for this.
                drop(state);
                let encoded = catch_unwind(AssertUnwindSafe(|| disk.encode(&img)));
                state = self.lock();
                // Never wait for the disk: it may be compacting or locked.
                if let Ok(Ok(Some(encoded))) = encoded
                    && state.writes.len() < MAX_WRITES
                {
                    state.writes.push_back((stamp, encoded));
                    self.write_work.notify_one();
                }
            }
            if matches!(job.work, Work::Offer(..)) {
                state.offering = false;
            }
            state.running -= 1;
            state.running_background -= usize::from(job.background);
        }
    }

    /// Writes to the disk cache, alone, so that only this thread ever waits.
    fn writer(&self) {
        let Some(disk) = &self.disk else { return };
        let mut state = self.lock();
        loop {
            let Some((stamp, encoded)) = state.writes.pop_front() else {
                if state.shutdown {
                    return;
                }
                state = self
                    .write_work
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            };
            state.writing = true;
            drop(state);
            // A failure only means that it is not cached.
            let _ = catch_unwind(AssertUnwindSafe(|| disk.write(&stamp, &encoded)));
            state = self.lock();
            state.writing = false;
            if !state.idle_signalled && state.idle() {
                state.idle_signalled = true;
                self.signal();
            }
        }
    }

    /// Takes in a result; returns what still has to go to the disk cache.
    fn deliver(
        &self,
        state: &mut State,
        job: &Job,
        outcome: Outcome,
    ) -> Option<(Arc<Image>, Stamp)> {
        let current = state.slot_of(job).is_some();
        match outcome {
            Outcome::Thumb(img, stamp, new) => {
                if current {
                    state.seen.insert(job.id, stamp);
                }
                if current && state.insert(job.id, img.clone(), stamp) {
                    state.batch.ready.push((job.id, img.clone()));
                    self.signal();
                }
                if let Some(slot) = state.slot_of(job) {
                    (slot.stored, slot.stale) = (true, 0);
                    // Offered after being opened.
                    slot.on_demand = None;
                    state.batch.on_demand.retain(|&id| id != job.id);
                }
                // The key matches the contents even if the result is stale.
                return new.then_some((img, stamp));
            }
            Outcome::Stored if current => {
                if let Some(slot) = state.slot_of(job) {
                    (slot.stored, slot.stale) = (true, 0);
                }
            }
            Outcome::Stale if current => {
                if let Some(slot) = state.slot_of(job) {
                    slot.stale = slot.stale.saturating_add(1);
                }
            }
            Outcome::Failed(why, stamp) if current => {
                if let Some(slot) = state.slot_of(job) {
                    slot.failed = Some(stamp);
                }
                state.batch.failed.push((job.id, why));
                self.signal();
            }
            Outcome::OnDemand(stamp) if current => {
                // A load picked before an offered image became the thumbnail
                // has nothing to say any more.
                let resident = state.memory.contains_key(&job.id);
                let before = matches!(job.work, Work::Load { stored: false, .. });
                if resident || before && state.slot_of(job).is_some_and(|s| s.stored) {
                    return None;
                }
                if let Some(slot) = state.slot_of(job) {
                    slot.on_demand = Some(stamp);
                }
                state.batch.on_demand.push(job.id);
                self.signal();
            }
            _ => {}
        }
        None
    }

    fn execute(&self, job: &Job) -> Outcome {
        let pixels = match &job.work {
            Work::Offer(img, stamp) => {
                return if Stamp::of(&job.path).is_ok_and(|s| s == *stamp) {
                    Outcome::Thumb(Arc::new(thumbnail(img)), *stamp, true)
                } else {
                    Outcome::Stale
                };
            }
            Work::Load { pixels, .. } => *pixels,
        };
        let stamp = match Stamp::of(&job.path) {
            Ok(stamp) => stamp,
            Err(e) => return Outcome::Failed(DecodeError::from(e).to_string(), None),
        };
        if let Some(why) = self.lock().broken.get(&stamp) {
            return Outcome::Failed(why.clone(), Some(stamp));
        }
        if let Some(disk) = &self.disk {
            if pixels {
                if let Some(img) = disk.get(&stamp) {
                    return Outcome::Thumb(Arc::new(img), stamp, false);
                }
            } else if disk.contains(&stamp) {
                return Outcome::Stored;
            }
        }
        let (result, stamp) = match read(&job.path) {
            Ok(Some((data, stamp))) => {
                let _reserved = self.decodes.reserve(decode_cost(&data));
                // Shrunk while the full image is still accounted for.
                let thumb = decode::decode_bytes_thumb(&data, THUMB_SIZE).map(|i| thumbnail(&i));
                (thumb, stamp)
            }
            Ok(None) => return Outcome::Stale,
            // Not remembered: the path may name another file by now.
            Err(e) => return Outcome::Failed(e.to_string(), None),
        };
        match result {
            Ok(img) => Outcome::Thumb(Arc::new(img), stamp, true),
            Err(DecodeError::OnDemand(_)) => Outcome::OnDemand(stamp),
            Err(e) => {
                let why = e.to_string();
                // Running out of memory says nothing about the file.
                if !matches!(e, DecodeError::OutOfMemory) {
                    self.lock().broken.insert(stamp, why.clone());
                }
                Outcome::Failed(why, Some(stamp))
            }
        }
    }
}

/// The contents of a file and their key, or `None` if it changed while being
/// read. The same checks as `decode_file`.
fn read(path: &Path) -> Result<Option<(Vec<u8>, Stamp)>, DecodeError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(DecodeError::NotRegularFile);
    }
    if meta.len() > decode::MAX_FILE_SIZE {
        return Err(DecodeError::TooLarge);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(meta.len() as usize + 1)
        .map_err(|_| DecodeError::OutOfMemory)?;
    Read::by_ref(&mut file)
        .take(decode::MAX_FILE_SIZE + 1)
        .read_to_end(&mut data)?;
    let stamp = Stamp::from_metadata(&meta);
    if Stamp::from_metadata(&file.metadata()?) != stamp || data.len() as u64 != stamp.size {
        return Ok(None);
    }
    Ok(Some((data, stamp)))
}

/// Makes thumbnails for a folder. Poll [`Scheduler::fd`] and then call
/// [`Scheduler::take`].
pub struct Scheduler {
    shared: Arc<Shared>,
}

impl Scheduler {
    /// An unusable cache directory only means there is no disk cache.
    pub fn new(config: Config) -> io::Result<Self> {
        // SAFETY: no preconditions.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        let event = unsafe { File::from_raw_fd(fd) };
        let disk = config
            .cache_dir
            .filter(|_| config.cache_limit_mb > 0)
            .and_then(|dir| DiskCache::open(&dir, config.cache_limit_mb).ok());
        let budget = usize::try_from(config.memory_limit_mb.saturating_mul(1 << 20));
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                items: Vec::new(),
                index_of: HashMap::new(),
                view: View::default(),
                background: config.background,
                plan: Plan::default(),
                next: 0,
                memory: HashMap::new(),
                seen: HashMap::new(),
                used: 0,
                budget: budget.unwrap_or(usize::MAX),
                offers: VecDeque::new(),
                offering: false,
                batch: Batch::default(),
                broken: HashMap::new(),
                generation: 0,
                running: 0,
                running_background: 0,
                writes: VecDeque::new(),
                writing: false,
                idle_signalled: true,
                shutdown: false,
            }),
            work: Condvar::new(),
            write_work: Condvar::new(),
            decodes: DecodeBudget::new(DECODE_BUDGET),
            event,
            disk,
        });
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let scheduler = Self { shared };
        if scheduler.shared.disk.is_some() {
            let shared = scheduler.shared.clone();
            std::thread::Builder::new()
                .name("rivvc-cache".into())
                .spawn(move || shared.writer())?;
        }
        for spawned in 0..threads {
            let shared = scheduler.shared.clone();
            let worker = std::thread::Builder::new()
                .name("rivvc-thumb".into())
                .spawn(move || shared.worker());
            match worker {
                Ok(_) => {}
                Err(e) if spawned == 0 => return Err(e),
                Err(_) => break,
            }
        }
        Ok(scheduler)
    }

    /// Replaces the list. Items keeping their id keep their thumbnail, so this
    /// also serves reordering and renaming; report changed contents with
    /// [`Scheduler::invalidate`]. Where a path changed, what is kept is
    /// checked against the file now there, as it may have been loaded from the
    /// old path after another file took it.
    pub fn set_items(&self, items: Vec<Item>) {
        let mut state = self.shared.lock();
        let mut old = std::mem::take(&mut state.items);
        let old_index = std::mem::take(&mut state.index_of);
        let mut moved = HashSet::new();
        for (i, item) in items.into_iter().enumerate() {
            let path: Arc<Path> = item.path.into();
            let kept = old_index.get(&item.id).map(|&j| &mut old[j]);
            let slot = match kept {
                Some(kept) if kept.path == path => Slot {
                    id: item.id,
                    path,
                    ..*kept
                },
                kept => {
                    let (mut failed, mut on_demand) = (None, None);
                    if let Some(kept) = kept {
                        moved.insert(item.id);
                        let made = state.memory.get(&item.id).map(|m| m.1);
                        let why = kept.failed.flatten();
                        // Only stat what has something to lose.
                        if made.or(why).or(kept.on_demand).is_some() {
                            let now = Stamp::of(&path).ok();
                            if made.is_some() && made != now {
                                state.forget(item.id);
                            }
                            if why.is_some() && why == now {
                                failed = kept.failed;
                            }
                            on_demand = kept.on_demand.filter(|&s| now == Some(s));
                        }
                    }
                    // A new generation drops what is in flight for the old path.
                    state.generation += 1;
                    Slot {
                        id: item.id,
                        path,
                        generation: state.generation,
                        busy: false,
                        failed,
                        on_demand,
                        stored: false,
                        stale: 0,
                    }
                }
            };
            state.index_of.insert(item.id, i);
            state.items.push(slot);
        }
        let State {
            items,
            memory,
            index_of,
            used,
            batch,
            ..
        } = &mut *state;
        memory.retain(|id, (img, _)| {
            let keep = index_of.contains_key(id);
            if !keep {
                *used -= cost(img);
            }
            keep
        });
        batch
            .ready
            .retain(|r| !moved.contains(&r.0) || memory.contains_key(&r.0));
        batch.on_demand.retain(|id| {
            !moved.contains(id)
                || index_of
                    .get(id)
                    .is_some_and(|&i| items[i].on_demand.is_some())
        });
        batch.failed.retain(|f| {
            !moved.contains(&f.0)
                || index_of
                    .get(&f.0)
                    .is_some_and(|&i| items[i].failed.is_some())
        });
        state.replan();
        drop(state);
        self.shared.work.notify_all();
    }

    /// Reprioritises at once. Cheap, and free if nothing changed.
    pub fn set_view(&self, view: View) {
        let mut state = self.shared.lock();
        if state.view == view {
            return;
        }
        state.view = view;
        state.replan();
        state.trim();
        drop(state);
        self.shared.work.notify_all();
    }

    pub fn set_background(&self, background: Background) {
        let mut state = self.shared.lock();
        state.background = background;
        state.replan();
        drop(state);
        self.shared.work.notify_all();
    }

    /// Hands in an image the viewer has decoded anyway. `stamp` must be taken
    /// before the file was read, so that a later change is not cached as this.
    /// Only the latest few are kept waiting.
    pub fn offer(&self, id: u64, image: Arc<Image>, stamp: Stamp) {
        let mut state = self.shared.lock();
        let Some(&i) = state.index_of.get(&id) else {
            return;
        };
        let done = state.items[i].stored && state.memory.contains_key(&id);
        if done || image.width == 0 || image.height == 0 {
            return;
        }
        state.offers.retain(|o| o.0 != id);
        if state.offers.len() >= MAX_OFFERS {
            state.offers.pop_front();
        }
        state.offers.push_back((id, image, stamp));
        state.idle_signalled = false;
        drop(state);
        self.shared.work.notify_one();
    }

    /// The file's contents changed: drops what was made from the old ones.
    pub fn invalidate(&self, id: u64) {
        let mut state = self.shared.lock();
        let Some(&i) = state.index_of.get(&id) else {
            return;
        };
        state.generation += 1;
        let generation = state.generation;
        let slot = &mut state.items[i];
        slot.generation = generation;
        (slot.busy, slot.failed, slot.stored, slot.stale) = (false, None, false, 0);
        slot.on_demand = None;
        state.forget(id);
        state.offers.retain(|o| o.0 != id);
        state.batch.ready.retain(|r| r.0 != id);
        state.batch.failed.retain(|f| f.0 != id);
        state.batch.on_demand.retain(|&i| i != id);
        state.replan();
        drop(state);
        self.shared.work.notify_all();
    }

    /// The thumbnail, if it is in memory. Ask again when drawing: holding on to
    /// the `Arc` keeps evicted thumbnails alive.
    pub fn get(&self, id: u64) -> Option<Arc<Image>> {
        self.shared.lock().memory.get(&id).map(|m| m.0.clone())
    }

    /// The key of what the latest thumbnail was made from, even if the file has
    /// changed since.
    pub fn seen_stamp(&self, id: u64) -> Option<Stamp> {
        self.shared.lock().seen.get(&id).copied()
    }

    /// The user has been told that the file has changed to this.
    pub fn acknowledge(&self, id: u64, stamp: Stamp) {
        self.shared.lock().seen.insert(id, stamp);
    }

    /// Whether to draw a placeholder instead of waiting.
    pub fn is_failed(&self, id: u64) -> bool {
        let state = self.shared.lock();
        state
            .index_of
            .get(&id)
            .is_some_and(|&i| state.items[i].failed.is_some())
    }

    /// Whether to draw the placeholder for a file only rendered when opened.
    pub fn is_on_demand(&self, id: u64) -> bool {
        let state = self.shared.lock();
        state
            .index_of
            .get(&id)
            .is_some_and(|&i| state.items[i].on_demand.is_some())
    }

    /// Nothing is running or left to do.
    pub fn is_idle(&self) -> bool {
        self.shared.lock().idle()
    }

    /// Bytes of thumbnails in memory.
    pub fn memory_used(&self) -> usize {
        self.shared.lock().used
    }

    /// Readable when there is something to [`Scheduler::take`], and once all
    /// work is done.
    pub fn fd(&self) -> RawFd {
        self.shared.event.as_raw_fd()
    }

    pub fn take(&self) -> Batch {
        let mut state = self.shared.lock();
        // Fails if nothing was signalled, which is fine.
        let _ = (&self.shared.event).read(&mut [0; 8]);
        std::mem::take(&mut state.batch)
    }
}

impl Drop for Scheduler {
    /// Does not wait: the threads finish what they are on and end by themselves.
    /// The disk cache stays consistent if the process exits first.
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.work.notify_all();
        self.shared.write_work.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(len: u64) -> State {
        let items: Vec<Slot> = (0..len)
            .map(|id| Slot {
                id,
                path: Path::new("x").into(),
                generation: 0,
                busy: false,
                failed: None,
                on_demand: None,
                stored: false,
                stale: 0,
            })
            .collect();
        State {
            index_of: (0..len).map(|id| (id, id as usize)).collect(),
            items,
            view: View::default(),
            background: Background::Folder,
            plan: Plan::default(),
            next: 0,
            memory: HashMap::new(),
            seen: HashMap::new(),
            used: 0,
            budget: usize::MAX,
            offers: VecDeque::new(),
            offering: false,
            batch: Batch::default(),
            broken: HashMap::new(),
            generation: 0,
            running: 0,
            running_background: 0,
            writes: VecDeque::new(),
            writing: false,
            idle_signalled: true,
            shutdown: false,
        }
    }

    #[test]
    fn a_visible_cell_skipped_while_busy_is_picked_again() {
        let mut state = state(8);
        state.replan();
        let job = state.pick(false).unwrap();
        assert_eq!(job.id, 0);
        // The user scrolls onto it while it is still busy.
        state.view.visible = 0..1;
        state.replan();
        while state.pick(false).is_some() {}
        assert!(state.release(&job));
        assert_eq!(state.pick(false).unwrap().id, 0);
    }

    #[test]
    fn a_file_that_stays_stale_is_retried_a_few_times() {
        let mut state = state(1);
        state.view.visible = 0..1;
        state.replan();
        let mut picked = 0;
        while let Some(job) = state.pick(false) {
            picked += 1;
            assert!(picked < 100);
            state.items[0].stale += 1;
            state.release(&job);
        }
        assert_eq!(picked, 1 + STALE_RETRIES);
    }

    fn shared() -> Shared {
        Shared {
            state: Mutex::new(state(0)),
            work: Condvar::new(),
            write_work: Condvar::new(),
            decodes: DecodeBudget::new(1),
            event: OpenOptions::new().write(true).open("/dev/null").unwrap(),
            disk: None,
        }
    }

    #[test]
    fn a_late_refusal_does_not_override_an_offered_thumbnail() {
        let shared = shared();
        let stamp = Stamp::of(Path::new("/dev/null")).unwrap();
        let image = Arc::new(Image {
            width: 1,
            height: 1,
            pixels: vec![0],
            opaque: false,
        });
        for refusal_first in [false, true] {
            let mut state = state(1);
            state.view.visible = 0..1;
            state.replan();
            let load = state.pick(false).unwrap();
            state.offers.push_back((0, image.clone(), stamp));
            let offer = state.pick(false).unwrap();
            let thumb = Outcome::Thumb(image.clone(), stamp, true);
            if refusal_first {
                shared.deliver(&mut state, &load, Outcome::OnDemand(stamp));
                shared.deliver(&mut state, &offer, thumb);
            } else {
                shared.deliver(&mut state, &offer, thumb);
                shared.deliver(&mut state, &load, Outcome::OnDemand(stamp));
            }
            state.release(&load);
            assert_eq!(state.items[0].on_demand, None, "{refusal_first}");
            assert!(state.batch.on_demand.is_empty(), "{refusal_first}");
            assert_eq!(state.batch.ready.len(), 1);

            // Once evicted, and with no copy on disk, the refusal is all there
            // is: it must be recorded, or the cell is loaded for ever.
            state.forget(0);
            state.replan();
            let load = state.pick(false).unwrap();
            shared.deliver(&mut state, &load, Outcome::OnDemand(stamp));
            assert!(!state.release(&load));
            assert_eq!(state.items[0].on_demand, Some(stamp));
            assert_eq!(state.batch.on_demand, [0]);
        }
    }

    #[test]
    fn decodes_are_bounded_but_never_blocked_alone() {
        let budget = DecodeBudget::new(10);
        let alone = budget.reserve(100);
        std::thread::scope(|scope| {
            let next = scope.spawn(|| drop(budget.reserve(1)));
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!next.is_finished());
            drop(alone);
        });
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\x10\0\0\0\x10\0";
        assert_eq!(decode_cost(png), png.len() as u64 + (4096 * 4096 * 4));
        // Unreadable AVIF and JPEG XL fail at once: no need to decode alone.
        let jxl = b"\xff\x0a";
        assert_eq!(decode_cost(jxl), jxl.len() as u64);
    }
}
