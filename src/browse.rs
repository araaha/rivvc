//! The list of files, the position in it, and the decoding ahead of it.
//!
//! The application calls [`open`] on its startup thread, [`Browser::new`] with
//! the result, and [`Browser::drawn`] after every frame it commits. It polls
//! [`Browser::fd`] and calls [`Browser::process`] when that is readable.

mod changes;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};

use crate::cache::{Cache, Value, levels_bytes};
use crate::decode::{self, DecodeError, Image, Probe};
use crate::order::model::{Changed, Model};
use crate::order::rename;
use crate::order::saved;
use crate::thumb::Stamp;
use crate::{files, render};

pub use changes::Applied;

/// Images decoded ahead in the direction of travel, and behind it.
const AHEAD: usize = 4;
const BEHIND: usize = 1;
/// Threads that are kept free of background work, so that the image being
/// waited for does not queue even while a decode nobody wants any more runs.
const URGENT_THREADS: usize = 2;
/// Newly decoded images remembered for `take_fresh`.
const MAX_FRESH: usize = AHEAD + BEHIND + 1;
/// Memory that decodes running at once may take while they run, apart from the
/// cache budget, unless one alone needs more or the cache budget is larger.
const DECODE_BUDGET: usize = 1 << 30;

type ReadFn = dyn Fn(&Path) -> Result<Vec<u8>, DecodeError> + Send + Sync;
type ProbeFn = dyn Fn(&[u8]) -> Option<Probe> + Send + Sync;
type OnDemandFn = dyn Fn(&[u8]) -> bool + Send + Sync;
type DecodeFn = dyn Fn(&[u8]) -> Result<Image, DecodeError> + Send + Sync;

/// How files are loaded, in steps, so that the size is known and room made
/// before there are any pixels.
struct Loader {
    read: Box<ReadFn>,
    probe: Box<ProbeFn>,
    /// Such a file is decoded only once it is waited for, never ahead.
    on_demand: Box<OnDemandFn>,
    decode: Box<DecodeFn>,
}

/// Bytes an image of this size will take in the cache, levels included.
fn needed((width, height): (u32, u32)) -> usize {
    let pixels = (width as usize).saturating_mul(height as usize);
    let bytes = pixels.saturating_mul(size_of::<u32>());
    bytes.saturating_add(levels_bytes(pixels))
}

/// The files and the first of them that decodes.
pub struct Opened {
    paths: Vec<PathBuf>,
    bad: Vec<bool>,
    index: usize,
    /// `None` if it was not asked for.
    image: Option<Arc<Image>>,
    /// Of the file `image` came from.
    stamp: Option<Stamp>,
    /// The folder, if these are the files of just one.
    folder: Option<PathBuf>,
    /// What the user should be told.
    notice: Option<String>,
}

/// Collects the files and decodes the first good one, reporting problems to
/// stderr. `None` if nothing can be decoded; that has been reported too.
///
/// With `adjacent`, a single file argument stands for its whole folder,
/// starting at that file. Without `load`, for a start in the gallery, nothing
/// is decoded. A path given twice is listed once. The files of a single folder
/// have the order saved for it. An interrupted rename is recovered first.
pub fn open(args: &[OsString], adjacent: bool, load: bool) -> Option<Opened> {
    let mut notice = None;
    let mut recover = |dir: &Path| {
        let message = match rename::recover(dir) {
            Ok(recovery) => recovery.message(),
            Err(e) => Some(e.to_string()),
        };
        notice = message
            .map(|m| format!("{}: {m}", dir.display()))
            .or(notice.take());
    };
    let mut folder = None;
    let (mut paths, errors, mut start) = match args {
        [file] if adjacent && Path::new(file).is_file() => {
            folder = Some(files::folder_of(Path::new(file)));
            files::collect_adjacent(Path::new(file), &mut recover)
        }
        _ => {
            if let [dir] = args
                && Path::new(dir).is_dir()
            {
                folder = Some(Path::new(dir));
            }
            let (paths, errors) = files::collect_recovering(args, &mut recover);
            (paths, errors, 0)
        }
    };
    if let Some(folder) = folder
        && let Some(state) = saved::default_dir()
    {
        let given = matches!(args, [file] if Path::new(file) != folder);
        let wanted = paths.get(start).filter(|_| given).cloned();
        paths = saved::arrange(&state, folder, paths);
        start = wanted
            .and_then(|w| paths.iter().position(|p| *p == w))
            .unwrap_or(0);
    }
    for e in errors {
        errln!("rivvc: {e}");
    }
    let (paths, start) = unique(paths, start);
    let folder = folder.map(Path::to_path_buf);
    if load {
        let opened = open_paths(paths, start, open_file)?;
        return Some(Opened {
            folder,
            notice,
            ..opened
        });
    }
    if paths.is_empty() {
        errln!("rivvc: no image could be decoded");
        return None;
    }
    Some(Opened {
        bad: vec![false; paths.len()],
        index: start.min(paths.len() - 1),
        paths,
        image: None,
        stamp: None,
        folder,
        notice,
    })
}

/// Drops repeated paths, keeping `start` on its file.
fn unique(paths: Vec<PathBuf>, start: usize) -> (Vec<PathBuf>, usize) {
    let wanted = paths.get(start).cloned();
    let mut seen = HashSet::new();
    let mut paths = paths;
    paths.retain(|p| seen.insert(p.as_os_str().to_owned()));
    let start = wanted.and_then(|w| paths.iter().position(|p| *p.as_os_str() == *w.as_os_str()));
    (paths, start.unwrap_or(0))
}

/// The file at the start is one the user has asked to see; those gone on to
/// because it is broken are not.
fn open_file(path: &Path, asked: bool) -> Result<Image, DecodeError> {
    if asked {
        decode::decode_opened_file(path)
    } else {
        decode::decode_file(path)
    }
}

fn open_paths(
    paths: Vec<PathBuf>,
    start: usize,
    decode: impl Fn(&Path, bool) -> Result<Image, DecodeError>,
) -> Option<Opened> {
    let mut bad = vec![false; paths.len()];
    for index in (start..paths.len()).chain(0..start.min(paths.len())) {
        let path = &paths[index];
        // Taken first, so that a later change is not cached as this.
        let stamp = Stamp::of(path).ok();
        match decode(path, index == start) {
            Ok(image) => {
                return Some(Opened {
                    paths,
                    bad,
                    index,
                    image: Some(Arc::new(image)),
                    stamp,
                    folder: None,
                    notice: None,
                });
            }
            Err(e) => {
                report(path, &e);
                // Not broken: it can still be gone to.
                bad[index] = !matches!(e, DecodeError::OnDemand(_));
            }
        }
    }
    errln!("rivvc: no image could be decoded");
    None
}

fn report(path: &Path, e: &DecodeError) {
    errln!("rivvc: {}: {e}", path.display());
}

/// A move through the list. Nothing wraps around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Next,
    Previous,
    First,
    Last,
    /// The file at this position, from zero.
    At(usize),
    /// This many files forward, or backward if negative.
    Skip(isize),
}

/// Where a navigation wants to go, kept so that another file can be chosen if
/// the wanted one turns out to be broken. All are positions in the order.
#[derive(Clone, Copy)]
struct Query {
    start: usize,
    forward: bool,
    /// The files that may be chosen are those in `lo..end`.
    lo: usize,
    end: usize,
    /// Chosen because another file turned out to be broken: files decoded on
    /// demand only are passed over, unless cached. The user has not asked for
    /// what would have to be rendered.
    unasked: bool,
}

impl Query {
    /// The id of the first usable file from `start` on, else of the nearest
    /// one before it.
    fn resolve(self, ids: &[u64], usable: impl Fn(usize) -> bool) -> Option<usize> {
        let good = |&p: &usize| usable(ids[p] as usize);
        let end = self.end.min(ids.len());
        let start = self.start.min(end.checked_sub(1)?);
        let lo = self.lo;
        let found = if self.forward {
            let ahead = (start..end).find(good);
            ahead.or_else(|| (lo..start).rev().find(good))
        } else {
            let ahead = (lo..=start).rev().find(good);
            ahead.or_else(|| (start + 1..end).find(good))
        };
        found.map(|p| ids[p] as usize)
    }
}

enum Job {
    /// Reads the file and learns the size of the image.
    Read { index: usize, path: PathBuf },
    /// Decodes a file that has been read and has room set aside for it.
    Decode { index: usize, data: Vec<u8> },
    /// Makes the levels, unless the image has been evicted meanwhile.
    Shrink { index: usize, image: Weak<Image> },
}

impl Job {
    fn index(&self) -> usize {
        match *self {
            Self::Read { index, .. } | Self::Decode { index, .. } | Self::Shrink { index, .. } => {
                index
            }
        }
    }
}

/// The most memory that decoding takes, the image kept included.
fn peak(probe: Probe) -> usize {
    let peak = usize::try_from(probe.peak_bytes).unwrap_or(usize::MAX);
    needed((probe.width, probe.height)).max(peak)
}

/// A file that has been read and waits to be admitted.
struct Loaded {
    index: usize,
    data: Vec<u8>,
    probe: Option<Probe>,
    on_demand: bool,
    stamp: Option<Stamp>,
}

/// What became of a file that had been read.
enum Admission {
    /// It is to be decoded, waits for room in the cache, or is not wanted.
    Done,
    /// It waits for working memory.
    Held,
    /// It would have to be rendered unasked, so another file is to be chosen.
    PassedOver(Query),
}

enum Done {
    Read(Loaded),
    Decoded {
        index: usize,
        result: Result<Arc<Image>, DecodeError>,
    },
    Levels {
        index: usize,
        /// The image they were made from.
        image: Weak<Image>,
        /// `None` if the image was gone.
        levels: Option<Vec<Image>>,
    },
}

#[derive(Default)]
struct State {
    /// The decode somebody is waiting for.
    urgent: Option<Job>,
    /// Admitted decodes, which go before `queue`.
    ready: VecDeque<Job>,
    queue: VecDeque<Job>,
    done: Vec<Done>,
    threads: usize,
    busy: usize,
    /// Threads working on jobs from `queue`.
    background: usize,
    quit: bool,
}

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    wake: UnixStream,
    loader: Loader,
    /// Most jobs from `ready` and `queue` to run at once.
    limit: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, done: Done) {
        self.lock().done.push(done);
        // If the socket is full it is readable already.
        let _ = (&self.wake).write(&[0]);
    }

    fn worker(&self) {
        let mut state = self.lock();
        while !state.quit {
            let mut background = false;
            let mut job = state.urgent.take();
            if job.is_none() && state.background < self.limit {
                job = state.ready.pop_front();
                job = job.or_else(|| state.queue.pop_front());
                background = job.is_some();
            }
            let Some(job) = job else {
                state = self.work.wait(state).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            state.busy += 1;
            state.background += usize::from(background);
            drop(state);
            self.run(job);
            state = self.lock();
            state.busy -= 1;
            state.background -= usize::from(background);
        }
    }

    /// Always answers, even if the decoder panics (which in release builds
    /// ends the process anyway).
    fn run(&self, job: Job) {
        fn guarded<T>(f: impl FnOnce() -> Result<T, DecodeError>) -> Result<T, DecodeError> {
            catch_unwind(AssertUnwindSafe(f))
                .unwrap_or_else(|_| Err(io::Error::other("the decoder panicked").into()))
        }
        match job {
            Job::Read { index, path } => {
                let stamp = Stamp::of(&path).ok();
                let read = guarded(|| {
                    let data = (self.loader.read)(&path)?;
                    let probe = (self.loader.probe)(&data);
                    let on_demand = (self.loader.on_demand)(&data);
                    Ok((data, probe, on_demand))
                });
                self.send(match read {
                    Ok((data, probe, on_demand)) => Done::Read(Loaded {
                        index,
                        data,
                        probe,
                        on_demand,
                        stamp,
                    }),
                    Err(e) => Done::Decoded {
                        index,
                        result: Err(e),
                    },
                });
            }
            Job::Decode { index, data } => {
                let result = guarded(|| (self.loader.decode)(&data)).map(Arc::new);
                drop(data);
                self.send(Done::Decoded { index, result });
            }
            Job::Shrink { index, image } => {
                let levels = image.upgrade().map(|image| {
                    let levels = catch_unwind(AssertUnwindSafe(|| render::shrink_levels(&image)));
                    levels.unwrap_or_default()
                });
                self.send(Done::Levels {
                    index,
                    image,
                    levels,
                });
            }
        }
    }
}

/// Files are told apart by their ids in `order`, which index `paths` and `bad`
/// and are what everything here is keyed by.
pub struct Browser {
    paths: Vec<PathBuf>,
    bad: Vec<bool>,
    /// As in `Opened`.
    folder: Option<PathBuf>,
    notice: Option<String>,
    /// The list of files, in the order shown, with the gallery's cursor.
    order: Model,
    /// Counts the changes to the list.
    revision: u64,
    /// Where the current file was, if it has been removed.
    gap: usize,
    /// The gallery is up: nothing is decoded.
    paused: bool,
    /// Keys of the files read, and the ids decoded since `take_fresh`.
    stamps: HashMap<usize, Stamp>,
    fresh: Vec<usize>,
    /// The keys the files had when they were last shown, which says what the
    /// user takes them for.
    shown: HashMap<usize, Stamp>,
    current: usize,
    /// The image shown before the current one.
    previous: Option<usize>,
    /// The file of the current image has changed since it was decoded.
    outdated: bool,
    /// Those of `decoding` whose file has changed or moved since.
    stale: HashSet<usize>,
    /// Names of files that commands made disappear.
    vanished: HashSet<OsString>,
    /// The file being decoded for a navigation, and how it was chosen.
    pending: Option<(usize, Query)>,
    /// Direction of travel.
    forward: bool,
    /// The current image has been on screen.
    drawn: bool,
    /// The current image and those worth preloading, most valuable first.
    plan: Vec<usize>,
    cache: Cache,
    /// The peak of each admitted decode, which together stay within
    /// `decode_budget`.
    in_flight: HashMap<usize, usize>,
    decode_budget: usize,
    /// Bytes each image needs, as far as its size has been seen, with those of
    /// the file if that has been read.
    sizes: HashMap<usize, usize>,
    /// Files being read or decoded, and images whose levels are being made,
    /// including those queued.
    decoding: HashSet<usize>,
    shrinking: HashSet<usize>,
    /// Those of `decoding` whose size is not known yet.
    reading: HashSet<usize>,
    /// Files found to be decoded on demand only, so not read ahead again.
    on_demand: HashSet<usize>,
    /// Those read but not admitted yet.
    read: Vec<Loaded>,
    shared: Arc<Shared>,
    wake: UnixStream,
}

impl Browser {
    /// Cheap: no threads are started and nothing is decoded. `memory_limit` is
    /// in bytes.
    pub fn new(opened: Opened, memory_limit: usize) -> io::Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let limit = (cores / 4).clamp(1, 4);
        let loader = Loader {
            read: Box::new(decode::read_file),
            probe: Box::new(decode::probe),
            on_demand: Box::new(decode::is_svg),
            // Which renders SVG: `admit` lets only a file waited for through.
            decode: Box::new(decode::decode_opened_bytes),
        };
        Self::build(opened, loader, memory_limit, limit)
    }

    fn build(opened: Opened, loader: Loader, budget: usize, limit: usize) -> io::Result<Self> {
        let (wake, send) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        send.set_nonblocking(true)?;
        let Opened {
            paths,
            bad,
            index,
            image,
            stamp,
            folder,
            notice,
        } = opened;
        let mut cache = Cache::new(budget);
        let mut sizes = HashMap::new();
        let mut stamps = HashMap::new();
        let mut fresh = Vec::new();
        if let Some(image) = image {
            sizes.insert(index, needed((image.width, image.height)));
            if let Some(stamp) = stamp {
                stamps.insert(index, stamp);
                fresh.push(index);
            }
            let value = Value {
                pinned: index,
                wanted: None,
                plan: &[],
            };
            cache.insert(index, image, value);
        }
        // The paths are unique, so the ids are their indices.
        let mut order = Model::new(paths.iter().map(|p| p.as_os_str().to_owned()));
        order.set_cursor(index);
        Ok(Self {
            order,
            revision: 0,
            gap: 0,
            paused: false,
            shown: stamps.clone(),
            stamps,
            fresh,
            paths,
            bad,
            folder,
            notice,
            current: index,
            previous: None,
            outdated: false,
            stale: HashSet::new(),
            vanished: HashSet::new(),
            pending: None,
            forward: true,
            drawn: false,
            plan: Vec::new(),
            cache,
            in_flight: HashMap::new(),
            decode_budget: budget.max(DECODE_BUDGET),
            sizes,
            decoding: HashSet::new(),
            shrinking: HashSet::new(),
            reading: HashSet::new(),
            on_demand: HashSet::new(),
            read: Vec::new(),
            shared: Arc::new(Shared {
                state: Mutex::default(),
                work: Condvar::new(),
                wake: send,
                loader,
                limit,
            }),
            wake,
        })
    }

    /// Readable when `process` has something to do.
    pub fn fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    /// The image to show.
    pub fn image(&self) -> &Arc<Image> {
        let entry = self.cache.get(self.current);
        &entry.expect("the current image is pinned").image
    }

    /// Pre-shrunk copies of `image`, once they have been made.
    pub fn levels(&self) -> Option<&Arc<Vec<Image>>> {
        self.cache.get(self.current)?.levels.as_ref()
    }

    /// The levels of the image to show are being made, or may be once the
    /// navigation that put them off is over.
    pub fn levels_coming(&self) -> bool {
        let Some(entry) = self.cache.get(self.current) else {
            return false;
        };
        let large = levels_bytes(entry.image.pixels.len()) > 0;
        let coming = self.pending.is_some() || self.shrinking.contains(&self.current);
        large && coming && self.levels().is_none()
    }

    /// Path of the image to show.
    pub fn path(&self) -> &Path {
        &self.paths[self.current]
    }

    /// File name of the image to show.
    pub fn name(&self) -> &OsStr {
        let path = self.path();
        path.file_name().unwrap_or(path.as_os_str())
    }

    /// Position of the image to show, from zero.
    pub fn position(&self) -> usize {
        self.position_of(self.current).min(self.count())
    }

    /// Where `id` is, or where the removed current file was.
    fn position_of(&self, id: usize) -> usize {
        self.order.position_of(id as u64).unwrap_or(self.gap)
    }

    fn listed(&self, id: usize) -> bool {
        self.order.name(id as u64).is_some()
    }

    /// Number of files, including broken ones.
    pub fn count(&self) -> usize {
        self.order.len()
    }

    /// The list of files and the gallery's cursor.
    pub fn order(&self) -> &Model {
        &self.order
    }

    /// For the cursor and the marks; `reorder` is for the order itself.
    pub fn order_mut(&mut self) -> &mut Model {
        &mut self.order
    }

    /// Changes to the order, only while the gallery is up. Returns whether
    /// anything did change.
    pub fn reorder(&mut self, change: impl FnOnce(&mut Model) -> Changed) -> bool {
        debug_assert!(self.paused);
        let changed = change(&mut self.order).is_some();
        self.revision += u64::from(changed);
        changed
    }

    /// `reorder` for undoing and redoing, which the viewer has too: there it
    /// goes to a file that came back if that was the one shown, and on from
    /// one that went. Returns `None` if nothing changed, else whether the image
    /// to show did at once.
    pub fn step_history(&mut self, step: impl FnOnce(&mut Model) -> Changed) -> Option<bool> {
        let cursor = self.order.cursor_id();
        step(&mut self.order)?;
        self.revision += 1;
        if let Some(position) = self.order.cursor() {
            self.gap = position;
        }
        if self.paused {
            return Some(false);
        }
        // Positions mean other files now.
        let waiting = self.pending.and_then(|(target, query)| {
            let start = self.order.position_of(target as u64)?;
            let (lo, end) = (0, self.order.len());
            let query = Query {
                start,
                lo,
                end,
                ..query
            };
            Some((target, query))
        });
        let moved = self.order.cursor_id() != cursor || !self.listed(self.current);
        if moved || self.pending.is_some() != waiting.is_some() {
            return Some(self.navigate(Nav::At(self.gap)));
        }
        self.pending = waiting;
        self.schedule();
        Some(false)
    }

    /// The folder, if these are the files of just one.
    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// What the user should be told about opening the files, once.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    /// Changes whenever the list does, or the path of a file in it.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The path of the file with this id of `order`.
    pub fn path_of(&self, id: u64) -> Option<&Path> {
        self.paths.get(id as usize).map(PathBuf::as_path)
    }

    /// The file could not be decoded.
    pub fn is_bad(&self, id: u64) -> bool {
        self.bad.get(id as usize).is_some_and(|&b| b)
    }

    /// Id of the file of the image to show.
    pub fn current(&self) -> u64 {
        self.current as u64
    }

    /// There is something for `image` to return.
    pub fn has_image(&self) -> bool {
        self.cache.get(self.current).is_some()
    }

    /// Every file there has been, for `remove`.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// The images decoded since the last call that are still in memory, with
    /// the keys of their files.
    pub fn take_fresh(&mut self) -> Vec<(u64, Arc<Image>, Stamp)> {
        let fresh = std::mem::take(&mut self.fresh).into_iter();
        fresh
            .filter_map(|id| {
                let image = self.cache.get(id)?.image.clone();
                Some((id as u64, image, *self.stamps.get(&id)?))
            })
            .collect()
    }

    /// The image shown is on screen and nothing is being decoded.
    pub fn is_quiet(&self) -> bool {
        self.drawn
            && self.pending.is_none()
            && self.decoding.is_empty()
            && self.shrinking.is_empty()
    }

    /// Stops all decoding and puts the cursor on the file shown, or waited
    /// for.
    pub fn enter_gallery(&mut self) {
        let selected = self
            .pending
            .take()
            .map_or(self.current, |(target, _)| target);
        self.paused = true;
        self.drop_queued(|_| false);
        if let Some(position) = self.order.position_of(selected as u64) {
            self.order.set_cursor(position);
        }
    }

    /// Goes to the file under the cursor. What has been cut and not pasted is
    /// put back. Returns as `navigate` does.
    pub fn leave_gallery(&mut self) -> bool {
        self.reorder(Model::cancel_cut);
        self.paused = false;
        // Preloading waits for the frame.
        self.drawn = false;
        match self.order.cursor() {
            Some(position) => self.navigate(Nav::At(position)),
            None => false,
        }
    }

    /// Drops the files at these indices of `paths` from the list. If the one
    /// shown is among them, moves to the next one, or else the previous one;
    /// with none left it stays. In the gallery only the list changes. Returns
    /// true if the image to show changed at once.
    ///
    /// The user is deleting these, so the neighbour moved to counts as asked
    /// for, and is rendered even if it is one decoded on demand only.
    pub fn remove(&mut self, gone: &[usize]) -> bool {
        for &id in gone {
            self.order.forget_dropped(id as u64);
        }
        self.take_off(gone, false)
    }

    /// `remove`, for files that are still there: undoing brings them back.
    pub fn drop_files(&mut self, dropped: &[usize]) -> bool {
        self.take_off(dropped, true)
    }

    fn take_off(&mut self, gone: &[usize], undoable: bool) -> bool {
        let was = self.position_of(self.current);
        let wanted: HashSet<u64> = gone.iter().map(|&i| i as u64).collect();
        let ids = self.order.ids().iter().enumerate();
        // In ascending order.
        let (positions, listed): (Vec<usize>, Vec<u64>) =
            ids.filter(|(_, id)| wanted.contains(id)).unzip();
        // Those that are cut have no position.
        let cut = self.order.cut_ids().iter().filter(|id| wanted.contains(id));
        let listed: Vec<u64> = listed.into_iter().chain(cut.copied()).collect();
        if undoable {
            self.order.drop_all(&listed);
        } else {
            for &id in &listed {
                self.bad[id as usize] = true;
            }
            let paths = listed.iter().map(|&id| self.paths[id as usize].as_os_str());
            self.order.remove_all(paths);
        }
        self.revision += u64::from(!listed.is_empty());
        // Where a position is now.
        let shift = |p: usize| p - positions.partition_point(|&r| r < p);
        self.gap = shift(was);
        if let Some((_, query)) = &mut self.pending {
            query.start = shift(query.start);
            query.lo = shift(query.lo);
            query.end = shift(query.end);
        }
        if self.paused {
            return false;
        }
        match self.pending {
            Some((target, query)) if !self.listed(target) => {
                return self.request(Query {
                    unasked: false,
                    ..query
                });
            }
            Some(_) => return false,
            None => {}
        }
        if self.listed(self.current) {
            self.schedule();
            return false;
        }
        let ids = self.order.ids();
        self.forward = ids.iter().skip(self.gap).any(|&i| !self.bad[i as usize]);
        self.request(Query {
            unasked: false,
            start: self.gap.min(ids.len().saturating_sub(1)),
            forward: true,
            lo: 0,
            end: ids.len(),
        })
    }

    /// The image to show is of a removed file and no other is coming: nothing
    /// is left that could be shown.
    pub fn is_gone(&self) -> bool {
        !self.listed(self.current) && self.pending.is_none()
    }

    /// A navigation is waiting for a decode.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Moves from the file being waited for, if any, else from the one shown.
    /// Returns true if the image to show changed at once; otherwise it may do
    /// so in a later `process`.
    pub fn navigate(&mut self, nav: Nav) -> bool {
        let Some(query) = self.query(nav) else {
            return false;
        };
        self.forward = query.forward;
        self.request(query)
    }

    /// `None` if there is nothing further in that direction.
    fn query(&self, nav: Nav) -> Option<Query> {
        let ids = self.order.ids();
        let end = ids.len();
        let last = end.checked_sub(1)?;
        let target = self.pending.map_or(self.current, |(target, _)| target);
        let base = self.position_of(target).min(last);
        let at = |start: usize, forward| Query {
            unasked: false,
            start,
            forward,
            lo: 0,
            end,
        };
        let delta = match nav {
            Nav::Next => 1,
            Nav::Previous => -1,
            Nav::Skip(delta) => delta,
            Nav::At(position) => {
                let start = position.min(last);
                return Some(at(start, start >= base));
            }
            Nav::First => return Some(at(0, true)),
            Nav::Last => return Some(at(last, false)),
        };
        let forward = delta > 0;
        let mut beyond = if forward { base + 1..end } else { 0..base };
        if delta == 0 || !beyond.any(|p| !self.bad[ids[p] as usize]) {
            return None;
        }
        // Falling back may not go past the image shown, nor the wrong way.
        let near = |a: usize, b: usize| if forward { a.min(b) } else { a.max(b) };
        let limit = near(base, self.position_of(self.current));
        let count = delta.unsigned_abs();
        Some(Query {
            start: if forward {
                base.saturating_add(count).min(last)
            } else {
                base.saturating_sub(count)
            },
            forward,
            lo: if forward { limit + 1 } else { 0 },
            end: if forward { end } else { limit },
            unasked: false,
        })
    }

    fn request(&mut self, mut query: Query) -> bool {
        // A removed file cannot be stayed on: any other will do.
        if !self.listed(self.current) {
            (query.lo, query.end) = (0, self.order.len());
        }
        let usable = |i| {
            let passed =
                query.unasked && self.on_demand.contains(&i) && self.cache.get(i).is_none();
            !self.bad[i] && !passed
        };
        // The current one need not have been decoded yet.
        let target = query
            .resolve(self.order.ids(), usable)
            .filter(|&t| t != self.current || !self.has_image());
        let Some(target) = target else {
            // Stay. Preloading stopped when the navigation started.
            if self.pending.take().is_some() {
                self.drop_queued(|_| false);
                self.schedule();
            }
            return self.reload_current();
        };
        if self.cache.get(target).is_some() {
            self.show(target);
            return true;
        }
        self.wait_for(target, query)
    }

    /// Has a file decoded before all others, to be shown then. Returns true if
    /// the image to show changed.
    fn wait_for(&mut self, target: usize, query: Query) -> bool {
        self.pending = Some((target, query));
        // Already read and admitted: it only has to move to the front.
        let admitted = {
            let mut state = self.shared.lock();
            let at = state.ready.iter().position(|job| job.index() == target);
            at.and_then(|at| state.ready.remove(at))
        };
        self.drop_queued(|index| index == target);
        let job = admitted.or_else(|| {
            self.decoding.insert(target).then(|| {
                self.reading.insert(target);
                Job::Read {
                    index: target,
                    path: self.paths[target].clone(),
                }
            })
        });
        if let Some(job) = job {
            self.shared.lock().urgent = Some(job);
            self.start_threads();
        }
        // It may have been read already.
        self.admit_read()
    }

    /// Switches to a cached image.
    fn show(&mut self, index: usize) {
        // A file that was waited for and is still held back is not wanted now.
        if let Some((target, _)) = self.pending
            && let Some(at) = self.read.iter().position(|r| r.index == target)
        {
            self.read.remove(at);
            self.decoding.remove(&target);
        }
        if self.current != index {
            self.previous = Some(self.current);
            if std::mem::take(&mut self.outdated) {
                self.cache.remove(self.current);
            }
        }
        self.current = index;
        self.note_shown();
        if let Some(position) = self.order.position_of(index as u64) {
            self.order.set_cursor(position);
        }
        self.pending = None;
        self.drawn = false;
        // What is admitted stays until the next plan is made.
        self.drop_queued(|_| true);
        self.cache.touch(index);
        self.cache.trim(Value {
            pinned: index,
            wanted: None,
            plan: &self.plan,
        });
    }

    fn note_shown(&mut self) {
        match self.stamps.get(&self.current) {
            Some(&stamp) => self.shown.insert(self.current, stamp),
            None => self.shown.remove(&self.current),
        };
    }

    /// The key of the file's contents when it was last shown, if known.
    pub fn shown_stamp(&self, id: u64) -> Option<Stamp> {
        self.shown.get(&(id as usize)).copied()
    }

    /// The user has been told that the file has changed to this.
    pub fn acknowledge(&mut self, id: u64, stamp: Stamp) {
        self.shown.insert(id as usize, stamp);
    }

    /// Takes finished work. Returns true if the image to show changed. Never
    /// blocks.
    pub fn process(&mut self) -> bool {
        let mut buf = [0; 64];
        while matches!((&self.wake).read(&mut buf), Ok(n) if n > 0) {}
        let done = std::mem::take(&mut self.shared.lock().done);
        let any = !done.is_empty();
        let mut changed = false;
        for done in done {
            match done {
                Done::Read(Loaded { index, .. }) | Done::Decoded { index, .. }
                    if self.stale.contains(&index) =>
                {
                    changed |= self.retry(index);
                }
                Done::Read(read) => {
                    self.reading.remove(&read.index);
                    match read.stamp {
                        Some(stamp) => self.stamps.insert(read.index, stamp),
                        None => self.stamps.remove(&read.index),
                    };
                    self.read.push(read);
                }
                Done::Decoded { index, result } => changed |= self.decoded(index, result),
                Done::Levels {
                    index,
                    image,
                    levels,
                } => self.shrunk(index, &image, levels),
            }
        }
        changed |= self.admit_read();
        // Room may have appeared for what was left out, and there may be
        // levels to make.
        if any {
            self.schedule();
        }
        changed
    }

    /// Admits what has been read, most valuable first. A preload waits while a
    /// more valuable one is still being read, so that it cannot take its room.
    /// Returns true if the image to show changed.
    fn admit_read(&mut self) -> bool {
        let plan = &self.plan;
        let rank = |index| plan.iter().position(|&i| i == index);
        let unread = plan.iter().position(|i| self.reading.contains(i));
        let unread = unread.unwrap_or(usize::MAX);
        let pending = self.pending.is_some();
        let (mut now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.read)
            .into_iter()
            .partition(|r| pending || rank(r.index).is_none_or(|at| at < unread));
        now.sort_by_key(|r| rank(r.index));
        self.read = later;
        let mut now = now.into_iter();
        let mut instead = None;
        for read in now.by_ref() {
            match self.admit(read) {
                Admission::Done => {}
                // Less valuable preloads may not take the room of this one.
                Admission::Held if !pending => break,
                Admission::Held => {}
                Admission::PassedOver(query) => instead = Some(query),
            }
        }
        self.read.extend(now);
        instead.is_some_and(|query| self.request(query))
    }

    /// Lets a file that has been read be decoded, if it is waited for, or is
    /// still worth preloading and there is room. The one waited for is held
    /// back while it would go over the budget on top of other work, and any
    /// while other decodes leave it too little working memory.
    fn admit(&mut self, read: Loaded) -> Admission {
        let Loaded {
            index,
            data,
            probe,
            on_demand,
            stamp,
        } = read;
        let waiting = self.pending.filter(|&(target, _)| target == index);
        let waited = waiting.is_some();
        if on_demand {
            self.on_demand.insert(index);
            let instead = waiting.map(|(_, query)| query).filter(|q| q.unasked);
            if !waited || instead.is_some() {
                self.decoding.remove(&index);
                return instead.map_or(Admission::Done, Admission::PassedOver);
            }
        }
        // Without a size the decoder fails before allocating any pixels, or
        // the format is not probed and only the file counts until it has been
        // decoded. The file stays in memory until then.
        let size = probe.map_or(0, |p| needed((p.width, p.height)));
        let bytes = size.saturating_add(data.len());
        let peak = probe.map_or(0, peak).max(size).saturating_add(data.len());
        self.sizes.insert(index, bytes);
        let wanted = waited || (self.pending.is_none() && self.plan.contains(&index));
        // One decode may always run, however large.
        let taken: usize = self.in_flight.values().sum();
        let held = !self.in_flight.is_empty() && taken.saturating_add(peak) > self.decode_budget;
        let value = Value {
            pinned: self.current,
            wanted: self.pending.map(|(target, _)| target),
            plan: &self.plan,
        };
        if wanted && held {
            self.read.push(Loaded {
                index,
                data,
                probe,
                on_demand,
                stamp,
            });
            return Admission::Held;
        }
        if !wanted || !self.cache.reserve(index, bytes, value) {
            if waited {
                self.read.push(Loaded {
                    index,
                    data,
                    probe,
                    on_demand,
                    stamp,
                });
            } else {
                self.decoding.remove(&index);
            }
            return Admission::Done;
        }
        self.in_flight.insert(index, peak);
        let job = Job::Decode { index, data };
        let mut state = self.shared.lock();
        if waited {
            state.urgent = Some(job);
        } else {
            state.ready.push_back(job);
        }
        drop(state);
        self.start_threads();
        Admission::Done
    }

    /// Whether a decode of `index` has room set aside.
    fn admitted(&self, index: usize) -> bool {
        self.decoding.contains(&index)
            && !self.reading.contains(&index)
            && !self.read.iter().any(|r| r.index == index)
    }

    fn shrunk(&mut self, index: usize, image: &Weak<Image>, levels: Option<Vec<Image>>) {
        self.shrinking.remove(&index);
        // The image may have been evicted and be on its way in again, in which
        // case the reservation may be that decode's.
        if !self.admitted(index) {
            let value = Value {
                pinned: self.current,
                wanted: self.pending.map(|(target, _)| target),
                plan: &self.plan,
            };
            // Or it may be back already, as another image.
            let entry = self.cache.get(index);
            let same = entry.is_some_and(|e| Arc::as_ptr(&e.image) == image.as_ptr());
            if let Some(levels) = levels
                && same
            {
                self.cache.set_levels(index, levels, value);
            }
            self.cache.release(index);
        }
    }

    fn decoded(&mut self, index: usize, result: Result<Arc<Image>, DecodeError>) -> bool {
        self.decoding.remove(&index);
        self.reading.remove(&index);
        self.in_flight.remove(&index);
        self.cache.release(index);
        let waited = self.pending.filter(|&(target, _)| target == index);
        let reloaded = index == self.current && std::mem::take(&mut self.outdated);
        match result {
            Ok(image) => {
                if reloaded {
                    self.cache.remove(index);
                }
                let bytes = needed((image.width, image.height));
                // More than was known if the size was not probed.
                let size = self.sizes.entry(index).or_insert(bytes);
                *size = (*size).max(bytes);
                let value = Value {
                    pinned: self.current,
                    wanted: self.pending.map(|(target, _)| target),
                    plan: &self.plan,
                };
                // Dropped here if there is no room for it any more.
                self.cache.insert(index, image, value);
                if self.fresh.len() == MAX_FRESH {
                    self.fresh.remove(0);
                }
                self.fresh.push(index);
                if waited.is_some() {
                    self.show(index);
                } else if reloaded {
                    self.note_shown();
                }
                waited.is_some() || reloaded
            }
            Err(e) => {
                report(&self.paths[index], &e);
                self.bad[index] = true;
                if reloaded {
                    // The old image stays.
                    self.notice = Some(format!("not reloaded: {e}"));
                    if waited.is_some() {
                        self.pending = None;
                    }
                    self.schedule();
                    return false;
                }
                waited.is_some_and(|(_, query)| {
                    self.request(Query {
                        unasked: true,
                        ..query
                    })
                })
            }
        }
    }

    /// Tells that a frame showing `image` has been committed, which lets the
    /// background work start. May be called for every frame.
    pub fn drawn(&mut self) {
        self.drawn = true;
        // Does nothing while another image is waited for.
        self.schedule();
    }

    /// Forgets the work no thread has taken yet, except what has been read or
    /// admitted and `keep` picks.
    fn drop_queued(&mut self, keep: impl Fn(usize) -> bool) {
        let mut state = self.shared.lock();
        let mut dropped: Vec<Job> = state.urgent.take().into_iter().collect();
        dropped.extend(state.queue.drain(..));
        for job in std::mem::take(&mut state.ready) {
            if keep(job.index()) {
                state.ready.push_back(job);
            } else {
                dropped.push(job);
            }
        }
        drop(state);
        self.read.retain(|r| {
            let keep = keep(r.index);
            if !keep {
                self.decoding.remove(&r.index);
                self.stale.remove(&r.index);
            }
            keep
        });
        for job in dropped {
            let index = job.index();
            match job {
                Job::Read { .. } => {
                    self.stale.remove(&index);
                    self.decoding.remove(&index);
                    self.reading.remove(&index);
                }
                Job::Decode { .. } => {
                    self.stale.remove(&index);
                    self.decoding.remove(&index);
                    self.in_flight.remove(&index);
                    self.cache.release(index);
                }
                Job::Shrink { .. } => {
                    self.shrinking.remove(&index);
                    if !self.admitted(index) {
                        self.cache.release(index);
                    }
                }
            }
        }
    }

    /// Replaces the background work by what is useful around the image shown,
    /// as far as it fits in the budget.
    fn schedule(&mut self) {
        if !self.drawn || self.paused || self.pending.is_some() {
            return;
        }
        let plan = self.make_plan();
        self.drop_queued(|index| plan.contains(&index));
        self.plan = plan;
        let mut queue = VecDeque::new();
        // Bytes the files queued here will ask for, where known.
        let mut wanted_bytes = 0usize;
        for &index in &self.plan {
            if self.decoding.contains(&index) || self.shrinking.contains(&index) {
                continue;
            }
            let value = Value {
                pinned: self.current,
                wanted: None,
                plan: &self.plan,
            };
            if let Some(entry) = self.cache.get(index) {
                if entry.levels.is_some() {
                    continue;
                }
                let image = Arc::downgrade(&entry.image);
                let bytes = levels_bytes(entry.image.pixels.len());
                if self.cache.reserve(index, bytes, value) {
                    self.shrinking.insert(index);
                    queue.push_back(Job::Shrink { index, image });
                }
            } else if !self.on_demand.contains(&index) {
                // A file never seen is read to learn its size.
                if let Some(&bytes) = self.sizes.get(&index) {
                    let total = wanted_bytes.saturating_add(bytes);
                    if !self.cache.fits(index, total, value) {
                        continue;
                    }
                    wanted_bytes = total;
                }
                self.decoding.insert(index);
                self.reading.insert(index);
                let path = self.paths[index].clone();
                queue.push_back(Job::Read { index, path });
            }
        }
        self.shared.lock().queue = queue;
        self.start_threads();
        // Nothing may be left to wait for.
        self.admit_read();
    }

    fn make_plan(&self) -> Vec<usize> {
        let ids = self.order.ids();
        let at = self.position_of(self.current);
        let id = |&i: &u64| i as usize;
        let good = |&i: &usize| !self.bad[i];
        let after = ids.iter().skip(at + 1).map(id).filter(good);
        let before = ids.iter().take(at).rev().map(id).filter(good);
        let (mut ahead, mut behind): (Vec<_>, Vec<_>) = if self.forward {
            (after.take(AHEAD).collect(), before.take(BEHIND).collect())
        } else {
            (before.take(AHEAD).collect(), after.take(BEHIND).collect())
        };
        // The next one, then the way back, then further ahead.
        let rest = ahead.split_off(ahead.len().min(1));
        let mut plan = vec![self.current];
        plan.append(&mut ahead);
        plan.append(&mut behind);
        plan.extend(rest);
        plan
    }

    /// Wakes idle threads and starts more if there is work for them.
    fn start_threads(&mut self) {
        let mut state = self.shared.lock();
        let limit = self.shared.limit;
        let free = limit.saturating_sub(state.background);
        let queued = state.ready.len() + state.queue.len();
        let jobs = usize::from(state.urgent.is_some()) + queued.min(free);
        while jobs > state.threads - state.busy && state.threads < limit + URGENT_THREADS {
            let shared = self.shared.clone();
            let spawned = std::thread::Builder::new()
                .name("rivvc-loader".into())
                .spawn(move || shared.worker());
            if let Err(e) = spawned {
                errln!("rivvc: cannot start a thread: {e}");
                break;
            }
            state.threads += 1;
        }
        // Without any thread, the one being waited for is decoded here.
        let inline = match state.threads {
            0 => state.urgent.take(),
            _ => None,
        };
        drop(state);
        self.shared.work.notify_all();
        if let Some(job) = inline {
            self.shared.run(job);
        }
    }
}

impl Drop for Browser {
    /// Threads finish what they are doing and exit; nobody waits for them.
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.quit = true;
        state.urgent = None;
        state.ready.clear();
        state.queue.clear();
        drop(state);
        self.shared.work.notify_all();
    }
}

#[cfg(test)]
mod tests;
