//! A file name such as `3` or `3-bad` stands for the whole file. One ending in
//! `-svg` is decoded on demand only.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;

/// Pixels of every fake image.
const PIXELS: usize = 10;
const SIZE: usize = PIXELS * 4;

#[derive(Default)]
struct Gate {
    /// Files whose decode blocks until opened.
    closed: Mutex<HashSet<usize>>,
    opened: Condvar,
}

impl Gate {
    fn open(&self, index: usize) {
        self.closed.lock().unwrap().remove(&index);
        self.opened.notify_all();
    }

    fn pass(&self, index: usize) {
        let mut closed = self.closed.lock().unwrap();
        while closed.contains(&index) {
            closed = self.opened.wait(closed).unwrap();
        }
    }
}

struct Fixture {
    browser: Browser,
    gate: Arc<Gate>,
    /// Files in the order their decodes started.
    started: mpsc::Receiver<usize>,
}

fn number(path: &Path) -> usize {
    let name = path.to_str().unwrap();
    name.split('-').next().unwrap().parse().unwrap()
}

/// Pixels of the fake image: `PIXELS`, or `n` for a name ending in `-xn`.
fn pixels(name: &str) -> usize {
    name.split_once("-x").map_or(PIXELS, |(_, n)| {
        n.split('-').next().unwrap().parse().unwrap()
    })
}

/// The peak memory of the fake decode: that of the image, or `n` for a name
/// ending in `-pn`.
fn peak(name: &str) -> u64 {
    name.split_once("-p")
        .map_or(pixels(name) as u64 * 4, |(_, n)| n.parse().unwrap())
}

fn fake(path: &Path) -> Result<Image, DecodeError> {
    let name = path.to_str().unwrap();
    assert!(!name.ends_with("panic"), "as asked");
    if name.ends_with("bad") {
        return Err(DecodeError::UnknownFormat);
    }
    let len = pixels(name);
    Ok(Image {
        width: len as u32,
        height: 1,
        pixels: vec![number(path) as u32; len],
        opaque: true,
    })
}

/// `count` files, of which those in `bad` do not decode.
fn fixture(count: usize, bad: &[usize], budget: usize, limit: usize) -> Fixture {
    let paths = (0..count)
        .map(|i| {
            let suffix = if bad.contains(&i) { "-bad" } else { "" };
            PathBuf::from(format!("{i}{suffix}"))
        })
        .collect();
    fixture_of(paths, budget, limit)
}

fn fixture_of(paths: Vec<PathBuf>, budget: usize, limit: usize) -> Fixture {
    let opened = open_paths(paths, 0, fake_opening).unwrap();
    let gate = Arc::new(Gate::default());
    let (tx, started) = mpsc::channel();
    // The "file" holds its own name.
    fn name(data: &[u8]) -> &Path {
        Path::new(std::str::from_utf8(data).unwrap())
    }
    let decode = {
        let gate = gate.clone();
        Box::new(move |data: &[u8]| {
            let path = name(data);
            tx.send(number(path)).unwrap();
            gate.pass(number(path));
            fake(path)
        })
    };
    let loader = Loader {
        read: Box::new(|path| Ok(path.to_str().unwrap().into())),
        probe: Box::new(|data| {
            let name = name(data).to_str().unwrap();
            let len = pixels(name);
            (!name.ends_with("-unprobed")).then_some(Probe {
                width: len as u32,
                height: 1,
                peak_bytes: peak(name),
            })
        }),
        on_demand: Box::new(|data| name(data).to_str().unwrap().ends_with("-svg")),
        decode,
    };
    let browser = Browser::build(opened, loader, budget, limit).unwrap();
    Fixture {
        browser,
        gate,
        started,
    }
}

impl Fixture {
    fn close(&self, indices: &[usize]) {
        self.gate.closed.lock().unwrap().extend(indices);
    }

    /// Blocks until there are results and takes them.
    fn wait(&mut self) -> bool {
        let mut fd = libc::pollfd {
            fd: self.browser.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut fd, 1, 10_000) };
        assert_eq!(n, 1, "no result arrived");
        self.browser.process()
    }

    /// Takes results until a decode starts, which needs them admitted.
    fn next_started(&mut self) -> usize {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(index) = self.started.recv_timeout(Duration::from_millis(5)) {
                return index;
            }
            assert!(Instant::now() < deadline, "no decode started");
            self.browser.process();
        }
    }

    /// Waits until no work is left.
    fn settle(&mut self) {
        while !self.browser.decoding.is_empty() || !self.browser.shrinking.is_empty() {
            self.wait();
        }
    }

    fn go(&mut self, nav: Nav) -> usize {
        self.browser.navigate(nav);
        while self.browser.is_pending() {
            self.wait();
        }
        let at = self.browser.position();
        assert_eq!(self.browser.image().pixels[0], at as u32);
        at
    }

    fn started(&self) -> Vec<usize> {
        self.started.try_iter().collect()
    }

    fn cached(&self) -> Vec<usize> {
        let all = 0..self.browser.count();
        all.filter(|&i| self.browser.cache.get(i).is_some())
            .collect()
    }
}

const ROOMY: usize = 1000 * SIZE;

#[test]
fn opening_skips_broken_files() {
    let f = fixture(4, &[0, 1], ROOMY, 1);
    assert_eq!(f.browser.position(), 2);
    assert_eq!(f.browser.bad, [true, true, false, false]);
    assert_eq!(f.browser.name(), "2");
    assert!(open_paths(vec!["0-bad".into()], 0, fake_opening).is_none());
    assert!(open_paths(Vec::new(), 0, fake_opening).is_none());
}

#[test]
fn an_unprobed_image_too_large_to_keep_is_preloaded_once() {
    let large = format!("1-x{}-unprobed", 10 * PIXELS);
    let mut f = fixture_of(vec!["0".into(), large.into()], 3 * SIZE, 1);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started(), [1]);
    assert_eq!(f.cached(), [0]);
}

#[test]
fn nothing_starts_before_the_first_frame() {
    let f = fixture(9, &[], ROOMY, 2);
    assert_eq!(f.browser.shared.lock().threads, 0);
    assert!(f.started().is_empty());
}

#[test]
fn moves_skip_broken_files_and_stop_at_the_ends() {
    let mut f = fixture(30, &[0, 2, 3, 13, 28, 29], ROOMY, 1);
    assert_eq!(f.browser.position(), 1);
    assert_eq!(f.go(Nav::Previous), 1);
    assert_eq!(f.go(Nav::Next), 4);
    assert_eq!(f.go(Nav::Previous), 1);
    assert_eq!(f.go(Nav::Next), 4);
    // 14 is wanted; 13 lies on the way and does not matter.
    assert_eq!(f.go(Nav::Skip(10)), 14);
    assert_eq!(f.go(Nav::Skip(100)), 27);
    assert_eq!(f.go(Nav::Next), 27);
    assert_eq!(f.go(Nav::First), 1);
    assert_eq!(f.go(Nav::Last), 27);
    assert_eq!(f.go(Nav::Skip(-100)), 1);
    assert!(!f.browser.is_pending());
}

#[test]
fn a_skip_onto_a_broken_file_goes_on_or_falls_back() {
    let mut f = fixture(30, &[10, 25, 26, 27, 28, 29], ROOMY, 1);
    assert_eq!(f.go(Nav::Skip(10)), 11);
    assert_eq!(f.go(Nav::Skip(10)), 21);
    assert_eq!(f.go(Nav::Skip(10)), 24);
}

#[test]
fn further_moves_count_from_the_awaited_file() {
    let mut f = fixture(9, &[3], ROOMY, 1);
    f.close(&[1, 2, 3]);
    assert!(!f.browser.navigate(Nav::Next));
    assert!(!f.browser.navigate(Nav::Next));
    assert!(!f.browser.navigate(Nav::Next));
    assert_eq!((f.browser.position(), f.browser.is_pending()), (0, true));
    // 3 is broken and nobody pressed for 4: the nearest good one is 2.
    f.gate.open(3);
    while f.browser.pending.is_some_and(|(t, _)| t == 3) {
        f.wait();
    }
    assert_eq!(f.browser.pending.map(|p| p.0), Some(4));
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 4);
    f.gate.open(1);
    f.gate.open(2);
}

#[test]
fn a_broken_tail_leaves_the_last_good_image() {
    let mut f = fixture(4, &[2, 3], ROOMY, 1);
    assert_eq!(f.go(Nav::Next), 1);
    assert_eq!(f.go(Nav::Next), 1);
    assert_eq!(f.go(Nav::Last), 1);
}

#[test]
fn preloads_follow_the_direction_of_travel() {
    let mut f = fixture(20, &[], ROOMY, 1);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started(), [1, 2, 3, 4]);
    assert!(f.browser.levels().is_some());
    assert!(f.browser.navigate(Nav::Next), "cached, so immediate");
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started(), [5]);
    assert_eq!(f.go(Nav::Skip(10)), 11);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started(), [11, 12, 10, 13, 14, 15]);
    assert_eq!(f.go(Nav::Skip(-3)), 8);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started(), [8, 7, 9, 6]);
}

#[test]
fn preloads_replace_broken_files() {
    let mut f = fixture(9, &[2], ROOMY, 1);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.cached(), [0, 1, 3, 4, 5]);
    assert!(f.browser.bad[2]);
    assert_eq!(f.started(), [1, 2, 3, 4, 5]);
}

#[test]
fn queued_work_is_dropped_and_the_wanted_image_does_not_wait() {
    let mut f = fixture(40, &[], ROOMY, 1);
    f.close(&[1, 30]);
    f.browser.drawn();
    assert_eq!(f.next_started(), 1);
    // Background and one urgent thread are stuck; the next request still runs.
    f.browser.navigate(Nav::Skip(30));
    assert_eq!(f.next_started(), 30);
    assert_eq!(f.go(Nav::Skip(-10)), 20);
    assert_eq!(f.started(), [20], "2 to 4 were never decoded");
    f.gate.open(1);
    f.gate.open(30);
    f.settle();
    assert_eq!(f.browser.position(), 20);
}

#[test]
fn a_running_preload_is_waited_for_not_repeated() {
    let mut f = fixture(9, &[], ROOMY, 1);
    f.close(&[1]);
    f.browser.drawn();
    assert_eq!(f.next_started(), 1);
    assert!(!f.browser.navigate(Nav::Next));
    f.gate.open(1);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 1);
    f.settle();
    // 2 may or may not have been started by now.
    assert!(!f.started().contains(&1));
}

#[test]
fn a_small_budget_limits_the_preloads() {
    // Room for three.
    let mut f = fixture(20, &[], 4 * SIZE - 1, 2);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.cached(), [0, 1, 2]);
    assert_eq!(f.go(Nav::Next), 1);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.cached(), [0, 1, 2]);
    let mut started = f.started();
    started.sort_unstable();
    assert_eq!(started, [1, 2], "nothing decoded only to be thrown away");

    let mut f = fixture(20, &[], SIZE / 2, 2);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.cached(), [0]);
    assert!(f.started().is_empty());
    assert_eq!(f.go(Nav::Next), 1);
    assert_eq!(f.cached(), [1]);
}

#[test]
fn a_panicking_decoder_counts_as_a_broken_file() {
    let paths = vec!["0".into(), "1-panic".into(), "2".into()];
    let mut f = fixture_of(paths, ROOMY, 1);
    assert_eq!(f.go(Nav::Next), 2);
}

fn named(names: &[&str]) -> Vec<PathBuf> {
    names.iter().map(PathBuf::from).collect()
}

#[test]
fn large_neighbours_are_not_decoded_only_because_the_shown_one_is_small() {
    // Room for the small current image and one of the large ones.
    let paths = named(&["0", "1-x100", "2-x100", "3-x100", "4"]);
    let mut f = fixture_of(paths, 150 * 4, 2);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started().len(), 2, "one large image and the small one");
    assert_eq!(f.cached().len(), 3);
    f.browser.drawn();
    f.settle();
    assert!(f.started().is_empty(), "nothing tried again in vain");
}

#[test]
fn decodes_under_way_count_and_a_skipped_preload_is_retried() {
    let paths = named(&["0", "1-x100-bad", "2-x100"]);
    let mut f = fixture_of(paths, 150 * 4, 2);
    f.close(&[1]);
    f.browser.drawn();
    assert_eq!(f.next_started(), 1);
    // 2 is read, and refused while 1 holds the room.
    while f.browser.decoding.len() > 1 {
        f.wait();
    }
    assert!(f.started().is_empty());
    // 1 turns out to be broken.
    f.gate.open(1);
    f.settle();
    assert_eq!(f.started(), [2]);
    assert_eq!(f.cached(), [0, 2]);
}

#[test]
fn the_awaited_image_always_proceeds_and_evicts_preloads() {
    let paths = named(&["0", "1", "2", "3-x100", "4-x100"]);
    let mut f = fixture_of(paths, 50 * 4, 1);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.cached(), [0, 1, 2]);
    assert_eq!(f.go(Nav::Last), 4);
    assert_eq!(f.cached(), [4]);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.go(Nav::Previous), 3);
    assert_eq!(f.cached(), [3]);
}

#[test]
fn an_admitted_preload_that_is_asked_for_is_not_read_again() {
    let paths = named(&["0", "1", "2"]);
    let mut f = fixture_of(paths, ROOMY, 1);
    f.close(&[1]);
    f.browser.drawn();
    // Both are read before either is admitted.
    // The third result is the current image's levels.
    while f.browser.shared.lock().done.len() < 3 {
        std::thread::yield_now();
    }
    // 2 is admitted behind the stuck decode of 1.
    f.wait();
    assert_eq!(f.next_started(), 1);
    assert_eq!(f.browser.shared.lock().ready.len(), 1);
    assert_eq!(f.go(Nav::Last), 2);
    assert_eq!(f.started(), [2]);
    f.gate.open(1);
    f.settle();
}

#[test]
fn only_one_decode_over_the_budget_runs_at_a_time() {
    let paths = named(&["0", "1-x200", "2-x200", "3-x200"]);
    let mut f = fixture_of(paths, 150 * 4, 1);
    f.close(&[1]);
    f.browser.navigate(Nav::Next);
    assert_eq!(f.next_started(), 1);
    for _ in 0..2 {
        f.browser.navigate(Nav::Next);
        while !f.browser.reading.is_empty() {
            f.wait();
        }
        assert_eq!(f.browser.read.len(), 1, "held while 1 holds its memory");
        assert!(f.started().is_empty());
    }
    f.gate.open(1);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 3);
    assert_eq!(f.started(), [3], "2 was abandoned before it started");
}

#[test]
fn a_frame_committed_while_waiting_is_remembered() {
    let mut f = fixture(3, &[1, 2], ROOMY, 1);
    f.browser.navigate(Nav::Next);
    f.browser.drawn();
    while f.browser.is_pending() {
        f.wait();
    }
    f.settle();
    assert_eq!(f.browser.position(), 0);
    assert!(f.browser.levels().is_some(), "background work started");
}

#[test]
fn levels_of_an_evicted_image_do_not_go_to_its_successor() {
    let mut f = fixture(2, &[], ROOMY, 1);
    let evicted = Arc::new(fake(Path::new("0")).unwrap());
    let shrunk = Some(vec![(*evicted).clone()]);
    f.browser.shrunk(0, &Arc::downgrade(&evicted), shrunk);
    assert!(f.browser.levels().is_none());
    let current = Arc::downgrade(f.browser.image());
    f.browser.shrunk(0, &current, Some(Vec::new()));
    assert!(f.browser.levels().is_some());
}

#[test]
fn removed_files_leave_the_list() {
    let mut f = fixture(6, &[], ROOMY, 1);
    let shows = |f: &mut Fixture, nav: Option<Nav>| {
        if let Some(nav) = nav {
            f.browser.navigate(nav);
        }
        while f.browser.is_pending() {
            f.wait();
        }
        let file = f.browser.image().pixels[0];
        (file, f.browser.position(), f.browser.count())
    };
    f.browser.remove(&[2]);
    f.browser.remove(&[0, 2]);
    // The one shown went: on to the next.
    assert_eq!(shows(&mut f, None), (1, 0, 4));
    assert_eq!(shows(&mut f, Some(Nav::Skip(2))), (4, 2, 4));
    assert_eq!(shows(&mut f, Some(Nav::At(1))), (3, 1, 4));
    assert_eq!(shows(&mut f, Some(Nav::Last)), (5, 3, 4));
    f.browser.remove(&[5]);
    assert_eq!(shows(&mut f, None), (4, 2, 3));
    assert!(!f.browser.is_gone());
    f.browser.remove(&[1, 3, 4]);
    assert!(f.browser.is_gone());
    assert_eq!(shows(&mut f, Some(Nav::Next)), (4, 0, 0));
    for nav in [Nav::Previous, Nav::First, Nav::Last, Nav::At(3)] {
        assert_eq!(shows(&mut f, Some(nav)), (4, 0, 0));
    }
}

#[test]
fn only_broken_files_left_after_a_removal_is_gone() {
    for pending in [false, true] {
        let mut f = fixture(2, &[1], ROOMY, 1);
        f.browser.drawn();
        if pending {
            f.browser.navigate(Nav::Next);
        }
        f.browser.remove(&[0]);
        while f.browser.is_pending() {
            f.wait();
        }
        f.browser.drawn();
        assert!(f.browser.is_gone(), "pending: {pending}");
    }
}

#[test]
fn a_removed_file_followed_by_broken_ones_gives_way_to_an_earlier_one() {
    // With and without a navigation waiting when the file goes.
    for pending in [false, true] {
        let mut f = fixture(3, &[2], ROOMY, 1);
        assert_eq!(f.go(Nav::Next), 1);
        if pending {
            f.browser.navigate(Nav::Next);
            assert!(f.browser.is_pending());
        }
        f.browser.remove(&[1]);
        while f.browser.is_pending() {
            f.wait();
        }
        assert_eq!(f.browser.image().pixels[0], 0, "pending: {pending}");
    }
}

#[test]
fn no_levels_are_coming_without_an_image() {
    let mut f = fixture(1, &[], 1000, 1000);
    f.browser.remove(&[0]);
    f.browser.cache = Cache::new(1000);
    assert!(!f.browser.levels_coming());
}

#[test]
fn working_memory_does_not_count_against_the_cache() {
    // 1 takes five images' worth of memory to decode, though one to keep.
    let paths = named(&["0", "1-p200", "2"]);
    let mut f = fixture_of(paths, 4 * SIZE, 2);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.cached(), [0, 1, 2]);
    assert_eq!(f.browser.sizes[&1], SIZE + "1-p200".len());
}

#[test]
fn preloads_wait_for_working_memory() {
    let paths = named(&["0", "1-p100", "2-p100", "3-p100"]);
    let mut f = fixture_of(paths, ROOMY, 4);
    f.browser.decode_budget = 250;
    f.close(&[1, 2]);
    f.browser.drawn();
    let mut first = [f.next_started(), f.next_started()];
    first.sort_unstable();
    assert_eq!(first, [1, 2]);
    while !f.browser.reading.is_empty() {
        f.wait();
    }
    assert_eq!(f.browser.read.len(), 1, "3 is held back");
    assert!(f.started().is_empty());
    f.gate.open(1);
    f.gate.open(2);
    f.settle();
    assert_eq!(f.cached(), [0, 1, 2, 3]);
}

#[test]
fn a_decode_over_the_working_memory_runs_alone() {
    let paths = named(&["0", "1-p1000", "2", "3"]);
    let mut f = fixture_of(paths, ROOMY, 4);
    f.browser.decode_budget = 250;
    f.close(&[1]);
    f.browser.drawn();
    assert_eq!(f.next_started(), 1);
    while !f.browser.reading.is_empty() {
        f.wait();
    }
    assert_eq!(f.browser.read.len(), 2);
    assert!(f.started().is_empty());
    f.gate.open(1);
    f.settle();
    assert_eq!(f.cached(), [0, 1, 2, 3]);
}

#[test]
fn the_awaited_image_gets_working_memory_when_the_running_decode_ends() {
    let paths = named(&["0", "1-p200", "2", "3", "4", "5", "6-p200"]);
    let mut f = fixture_of(paths, ROOMY, 1);
    f.browser.decode_budget = 250;
    f.close(&[1]);
    f.browser.drawn();
    assert_eq!(f.next_started(), 1);
    f.browser.navigate(Nav::Last);
    while !f.browser.reading.is_empty() {
        f.wait();
    }
    assert!(f.started().is_empty());
    f.gate.open(1);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 6);
    f.settle();
    assert!(f.browser.in_flight.is_empty());
}

#[test]
fn files_decoded_on_demand_are_not_preloaded_nor_read_again() {
    let paths = named(&["0", "1-svg", "2", "3-svg", "4"]);
    let mut f = fixture_of(paths, 1 << 20, 2);
    let reads = Arc::new(Mutex::new(Vec::new()));
    let log = reads.clone();
    let shared = Arc::get_mut(&mut f.browser.shared).unwrap();
    shared.loader.read = Box::new(move |path| {
        log.lock().unwrap().push(number(path));
        Ok(path.to_str().unwrap().into())
    });
    for _ in 0..3 {
        f.browser.drawn();
        f.settle();
    }
    assert_eq!(f.cached(), [0, 2, 4]);
    let mut started = f.started();
    started.sort_unstable();
    assert_eq!(started, [2, 4]);
    let mut read = reads.lock().unwrap().clone();
    read.sort_unstable();
    assert_eq!(read, [1, 2, 3, 4]);
    assert!(!f.browser.bad.iter().any(|&bad| bad));
    // Asked for, it is decoded.
    assert_eq!(f.go(Nav::Next), 1);
    assert_eq!(f.started(), [1]);
    f.browser.drawn();
    f.settle();
    assert_eq!(f.started(), [] as [usize; 0]);
}

#[test]
fn a_preload_being_read_that_turns_out_on_demand_is_shown_when_asked_for() {
    let mut f = fixture_of(named(&["0", "1-svg", "2"]), 1 << 20, 1);
    let gate = Arc::new(Gate::default());
    gate.closed.lock().unwrap().insert(1);
    let (tx, reading) = mpsc::channel();
    let shared = Arc::get_mut(&mut f.browser.shared).unwrap();
    let held = gate.clone();
    shared.loader.read = Box::new(move |path| {
        tx.send(number(path)).unwrap();
        held.pass(number(path));
        Ok(path.to_str().unwrap().into())
    });
    f.browser.drawn();
    assert_eq!(reading.recv_timeout(Duration::from_secs(10)), Ok(1));
    assert!(!f.browser.navigate(Nav::Next));
    gate.open(1);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 1);
    assert_eq!(f.started(), [1]);
}

#[test]
fn a_preload_queued_or_read_that_is_on_demand_is_shown_when_asked_for() {
    // Still queued: the one thread is busy with 1.
    let mut f = fixture_of(named(&["0", "1", "2-svg"]), 1 << 20, 1);
    f.close(&[1]);
    f.browser.drawn();
    f.next_started();
    f.browser.navigate(Nav::Last);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 2);
    f.gate.open(1);

    // Read, its result not yet taken.
    let mut f = fixture_of(named(&["0", "1-svg"]), 1 << 20, 1);
    f.browser.drawn();
    while f.browser.shared.lock().done.is_empty() {
        std::thread::yield_now();
    }
    assert!(!f.browser.navigate(Nav::Next));
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.position(), 1);
    assert_eq!(f.started(), [1]);
}

#[test]
fn an_evicted_on_demand_image_is_decoded_only_when_asked_for_again() {
    // Room for one image besides the one shown.
    let paths = named(&["0", "1-svg", "2", "3", "4", "5", "6", "7"]);
    let mut f = fixture_of(paths, 2 * SIZE, 1);
    assert_eq!(f.go(Nav::Next), 1);
    assert_eq!(f.go(Nav::Last), 7);
    assert_eq!(f.go(Nav::At(2)), 2);
    assert!(!f.cached().contains(&1));
    f.started();
    f.browser.drawn();
    f.settle();
    assert!(!f.started().contains(&1));
    assert_eq!(f.go(Nav::Previous), 1);
    assert_eq!(f.started(), [1]);
}

#[test]
fn removing_the_shown_file_shows_an_on_demand_one() {
    let mut f = fixture_of(named(&["0", "1-svg", "2"]), 1 << 20, 1);
    f.browser.drawn();
    f.settle();
    assert!(!f.browser.remove(&[0]));
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.path(), Path::new("1-svg"));
}

/// `fake`, refusing what is decoded on demand only unless asked for.
fn fake_opening(path: &Path, asked: bool) -> Result<Image, DecodeError> {
    if !asked && path.to_str().unwrap().ends_with("-svg") {
        return Err(DecodeError::OnDemand(decode::Format::Svg));
    }
    fake(path)
}

#[test]
fn a_broken_start_file_does_not_open_an_on_demand_one() {
    let opened = open_paths(named(&["0-bad", "1-svg", "2"]), 0, fake_opening).unwrap();
    assert_eq!((opened.index, opened.bad), (2, vec![true, false, false]));
    // Neither does going round to the start of the folder.
    assert!(open_paths(named(&["0-svg", "1-bad"]), 1, fake_opening).is_none());
    // The start itself is what was asked for.
    let opened = open_paths(named(&["0", "1-svg"]), 1, fake_opening).unwrap();
    assert_eq!(opened.index, 1);
}

#[test]
fn going_on_from_a_broken_file_does_not_render_an_on_demand_one() {
    // Whether or not the on-demand file has been seen before.
    for seen in [false, true] {
        let mut f = fixture_of(named(&["0", "1-bad", "2-svg", "3"]), ROOMY, 1);
        if seen {
            f.browser.on_demand.insert(2);
        }
        assert_eq!(f.go(Nav::Next), 3);
        assert_eq!(f.started(), [1, 3]);
        assert!(!f.browser.bad[2]);
        assert_eq!(f.go(Nav::Previous), 2);
        assert_eq!(f.started(), [2]);
    }
}

#[test]
fn an_on_demand_file_behind_a_broken_one_takes_another_move() {
    for nav in [Nav::Next, Nav::Last, Nav::At(2)] {
        let mut f = fixture_of(named(&["0", "1-svg", "2-bad"]), ROOMY, 1);
        if nav == Nav::Next {
            f = fixture_of(named(&["0", "1-bad", "2-svg"]), ROOMY, 1);
        }
        assert_eq!(f.go(nav), 0, "{nav:?}");
        assert!(!f.started().iter().any(|&i| i != 1 && i != 2));
        let svg = if nav == Nav::Next { 2 } else { 1 };
        assert!(!f.browser.bad[svg] && f.cached() == [0], "{nav:?}");
        assert_eq!(f.go(nav), svg, "{nav:?}");
    }
}

#[test]
fn going_on_shows_an_on_demand_image_that_is_still_cached() {
    let mut f = fixture_of(named(&["0", "1-svg", "2-bad"]), ROOMY, 1);
    assert_eq!(f.go(Nav::Next), 1);
    assert_eq!(f.go(Nav::Previous), 0);
    f.started();
    assert_eq!(f.go(Nav::Last), 1);
    assert_eq!(f.started(), [2]);
}

#[test]
fn opened_and_navigated_svg_files_are_rendered() {
    let dir = std::env::temp_dir().join(format!("rivvc-browse-svg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let svg = |width: u32| {
        format!("<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='2'/>")
    };
    let paths = [dir.join("a.svg"), dir.join("b.svg")];
    std::fs::write(&paths[0], svg(3)).unwrap();
    std::fs::write(&paths[1], svg(5)).unwrap();
    let unavailable = matches!(
        decode::decode_opened_file(&paths[0]),
        Err(DecodeError::Unavailable(..))
    );
    if !unavailable {
        let args = paths.clone().map(OsString::from);
        let opened = open(&args, false, true).unwrap();
        let mut browser = Browser::new(opened, 1 << 20).unwrap();
        assert_eq!((browser.position(), browser.image().width), (0, 3));
        browser.navigate(Nav::Next);
        let start = Instant::now();
        while browser.is_pending() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
            browser.process();
        }
        assert_eq!((browser.position(), browser.image().width), (1, 5));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[allow(dead_code, clippy::duplicate_mod)]
#[path = "../decode/tests/system_fixtures.rs"]
mod fixtures;

/// A grey 3x1 PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x03\0\0\0\x01\x08\x02\0\0\0\x94\x82\x83\xe3\0\0\0\x0dIDAT\x78\x9c\x63\x50\x70\x68\x80\x20\0\x0c\x0a\x02\xa1\x13\x46\x04\x72\0\0\0\0IEND\xae\x42\x60\x82";

/// Rushes about two folders of mixed, partly broken files with the real
/// decoders: it always settles, reads a bounded number of times, and renders no
/// SVG that was not gone to.
#[test]
fn rushing_through_mixed_folders_renders_only_what_is_gone_to() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    if [fixtures::AVIF_QUAD, fixtures::JXL_QUAD, fixtures::SVG_QUAD]
        .iter()
        .any(|d| {
            matches!(
                decode::decode_opened_bytes(d),
                Err(DecodeError::Unavailable(..))
            )
        })
    {
        eprintln!("skipped: a decoder library is missing");
        return;
    }
    let dir = std::env::temp_dir().join(format!("rivvc-browse-mixed-{}", std::process::id()));
    let folders = [dir.join("a"), dir.join("b")];
    let mut paths = Vec::new();
    // The width of the SVG at each position that holds one.
    let mut svgs = HashMap::new();
    for folder in &folders {
        std::fs::create_dir_all(folder).unwrap();
        for i in 0..24 {
            let at = paths.len();
            let (ext, data) = match i % 8 {
                0 => ("png", PNG.to_vec()),
                1 => {
                    let width = 100 + at;
                    svgs.insert(width.to_string(), at);
                    let svg = format!(
                        "<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='2'/>"
                    );
                    ("svg", svg.into_bytes())
                }
                2 => ("avif", fixtures::AVIF_QUAD.to_vec()),
                3 => ("jxl", fixtures::JXL_QUAD.to_vec()),
                4 => (
                    "avif",
                    fixtures::AVIF_QUAD[..fixtures::AVIF_QUAD.len() / 2].to_vec(),
                ),
                5 => ("jxl", b"\xff\x0a garbage".to_vec()),
                6 => ("png", PNG[..20].to_vec()),
                _ => ("svg", {
                    let width = 100 + at;
                    svgs.insert(width.to_string(), at);
                    format!("<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='3'/>")
                        .into_bytes()
                }),
            };
            let path = folder.join(format!("{i:02}.{ext}"));
            std::fs::write(&path, data).unwrap();
            paths.push(path);
        }
    }
    let count = paths.len();

    for (budget, limit) in [(1, 1), (600, 2), (4 << 10, 4), (64 << 20, 4)] {
        let reads = Arc::new(AtomicUsize::new(0));
        let rendered = Arc::new(Mutex::new(Vec::new()));
        let loader = Loader {
            read: {
                let reads = reads.clone();
                Box::new(move |path| {
                    reads.fetch_add(1, Ordering::Relaxed);
                    decode::read_file(path)
                })
            },
            probe: Box::new(decode::probe),
            on_demand: Box::new(decode::is_svg),
            decode: {
                let rendered = rendered.clone();
                Box::new(move |data| {
                    if decode::is_svg(data) {
                        let text = std::str::from_utf8(data).unwrap();
                        let width = text.split("width='").nth(1).unwrap();
                        let width = width.split('\'').next().unwrap();
                        rendered.lock().unwrap().push(width.to_owned());
                    }
                    decode::decode_opened_bytes(data)
                })
            },
        };
        let opened = open_paths(paths.clone(), 0, open_file).unwrap();
        let mut browser = Browser::build(opened, loader, budget, limit).unwrap();
        let mut gone_to = HashSet::new();
        let note = |b: &Browser, gone_to: &mut HashSet<usize>| {
            gone_to.insert(b.current);
            gone_to.extend(b.pending.map(|(target, _)| target));
        };
        let settle = |b: &mut Browser, gone_to: &mut HashSet<usize>| {
            let start = Instant::now();
            while b.is_pending() || !b.decoding.is_empty() || !b.shrinking.is_empty() {
                assert!(start.elapsed() < Duration::from_secs(10), "stuck");
                std::thread::sleep(Duration::from_micros(200));
                b.process();
                note(b, gone_to);
            }
        };

        let mut x = 0x9e37_79b9_u32;
        let mut random = |n: u32| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x % n
        };
        const MOVES: usize = 600;
        for step in 0..MOVES {
            let nav = match random(10) {
                0..4 => Nav::Next,
                4..6 => Nav::Previous,
                6 => Nav::Skip(random(17) as isize - 8),
                7 => Nav::At(random(count as u32) as usize),
                8 => Nav::First,
                _ => Nav::Last,
            };
            browser.navigate(nav);
            note(&browser, &mut gone_to);
            if random(3) == 0 {
                browser.drawn();
            }
            if random(4) == 0 {
                std::thread::sleep(Duration::from_micros(u64::from(random(500))));
                browser.process();
                note(&browser, &mut gone_to);
            }
            if step % 100 == 99 {
                settle(&mut browser, &mut gone_to);
            }
        }
        browser.drawn();
        settle(&mut browser, &mut gone_to);

        // With nothing to do, further frames neither go on reading nor grow.
        let quiet = reads.load(Ordering::Relaxed);
        for _ in 0..50 {
            browser.drawn();
            settle(&mut browser, &mut gone_to);
        }
        let more = reads.load(Ordering::Relaxed) - quiet;
        assert_eq!(more, 0, "{budget}");
        assert!(quiet <= MOVES * (AHEAD + BEHIND + 1), "{budget}: {quiet}");

        for width in rendered.lock().unwrap().iter() {
            let at = svgs[width];
            assert!(gone_to.contains(&at), "{budget}: SVG {at} rendered unasked");
        }
        // One step at a time with all the preloading each step allows: an SVG
        // is rendered only on arriving at it, never ahead or behind.
        for nav in [Nav::First, Nav::Last].into_iter().flat_map(|end| {
            let step = if end == Nav::First {
                Nav::Next
            } else {
                Nav::Previous
            };
            std::iter::once(end).chain(std::iter::repeat_n(step, count))
        }) {
            let before = rendered.lock().unwrap().len();
            browser.navigate(nav);
            settle(&mut browser, &mut gone_to);
            browser.drawn();
            settle(&mut browser, &mut gone_to);
            for width in &rendered.lock().unwrap()[before..] {
                assert_eq!(svgs[width], browser.current, "{budget}: rendered ahead");
            }
        }
        // And one that is gone to is rendered.
        browser.navigate(Nav::At(1));
        settle(&mut browser, &mut gone_to);
        assert_eq!(browser.image().width, 101);
        println!(
            "budget {budget}: {quiet} reads, {more} when idle, {} renders",
            rendered.lock().unwrap().len()
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

fn changes(
    added: &[&str],
    removed: &[&str],
    renamed: &[(&str, &str)],
    modified: &[&str],
) -> crate::watch::Changes {
    let names = |names: &[&str]| names.iter().map(OsString::from).collect();
    crate::watch::Changes {
        added: names(added),
        removed: names(removed),
        renamed: renamed.iter().map(|(a, b)| (a.into(), b.into())).collect(),
        modified: names(modified),
        ..Default::default()
    }
}

fn listed(browser: &Browser) -> Vec<&str> {
    let ids = browser.order().ids().iter();
    ids.map(|&id| browser.path_of(id).unwrap().to_str().unwrap())
        .collect()
}

/// Files 0 to `count` of a folder that is being browsed.
fn browsed(count: usize) -> Fixture {
    let mut f = fixture(count, &[], ROOMY, 1);
    f.browser.folder = Some(PathBuf::from("."));
    f.browser.drawn();
    f.settle();
    f
}

#[test]
fn files_come_go_and_get_other_names_at_once() {
    let mut f = browsed(5);
    let changes = changes(
        &["9", "10"],
        &["1"],
        &[("2", "3"), ("3", "2"), ("4", "7")],
        &[],
    );
    let applied = f.browser.apply(&changes);
    assert!(applied.list && !applied.image && applied.modified.is_empty());
    // Still in natural order, where each id goes on meaning its file.
    assert_eq!(listed(&f.browser), ["0", "2", "3", "7", "9", "10"]);
    assert_eq!(f.browser.path_of(2), Some(Path::new("3")));
    assert_eq!(f.browser.name(), "0");
    f.settle();
    f.browser.navigate(Nav::Last);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(
        (f.browser.name(), f.browser.image().pixels[0]),
        ("10".as_ref(), 10)
    );
    // Being told again changes nothing but what is really new.
    let again = self::changes(&["9"], &["1"], &[], &[]);
    assert_eq!(f.browser.apply(&again), Applied::default());
}

#[test]
fn the_shown_file_going_shows_the_next_and_the_last_going_waits_for_new_ones() {
    let mut f = browsed(2);
    let applied = f.browser.apply(&changes(&[], &["0"], &[], &[]));
    assert!(applied.image && f.browser.name() == "1");
    f.browser.apply(&changes(&[], &["1"], &[], &[]));
    assert!(f.browser.is_gone());
    f.browser.apply(&changes(&["5"], &[], &[], &[]));
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(
        (f.browser.name(), f.browser.is_gone()),
        ("5".as_ref(), false)
    );
}

#[test]
fn a_file_renamed_over_the_shown_one_takes_its_place() {
    let mut f = browsed(3);
    f.browser.apply(&changes(&[], &[], &[("2", "0")], &[]));
    f.settle();
    assert_eq!(listed(&f.browser).len(), 2);
    assert!(!f.browser.is_gone() && f.browser.has_image());
}

#[test]
fn a_changed_image_stays_until_the_new_one_is_there() {
    let mut f = browsed(3);
    let old = f.browser.image().clone();
    f.started();
    f.close(&[0]);
    let applied = f.browser.apply(&changes(&[], &[], &[], &["0", "1"]));
    assert_eq!((applied.image, applied.list), (false, false));
    assert_eq!(applied.modified, [0, 1]);
    assert_eq!(f.next_started(), 0);
    assert!(Arc::ptr_eq(&old, f.browser.image()) && f.browser.is_pending());
    f.gate.open(0);
    assert!((0..5).any(|_| f.wait()));
    assert!(!Arc::ptr_eq(&old, f.browser.image()));
    f.browser.drawn();
    assert_eq!(f.next_started(), 1);
}

#[test]
fn a_file_changing_while_it_is_decoded_is_decoded_again() {
    let mut f = browsed(9);
    f.started();
    f.close(&[8]);
    f.browser.navigate(Nav::Last);
    assert_eq!(f.next_started(), 8);
    f.browser.apply(&changes(&[], &[], &[], &["8"]));
    f.gate.open(8);
    assert_eq!(f.next_started(), 8);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.name(), "8");
    assert!(f.browser.stale.is_empty());
}

#[test]
fn leaving_a_changed_image_before_it_is_reloaded_forgets_the_old_one() {
    let mut f = browsed(3);
    f.close(&[0]);
    f.browser.apply(&changes(&[], &[], &[], &["0"]));
    assert!(f.browser.navigate(Nav::Next));
    assert!(f.browser.cache.get(0).is_none() && !f.browser.outdated);
    f.gate.open(0);
    assert!(!f.browser.is_pending());
    assert_eq!(f.go(Nav::Previous), 0);
}

#[test]
fn an_image_that_cannot_be_reloaded_stays() {
    let mut f = browsed(2);
    let old = f.browser.image().clone();
    // The fake decoder goes by the name.
    f.browser.paths[0] = "0-bad".into();
    f.browser.reload(0);
    while f.browser.is_pending() {
        f.wait();
    }
    assert!(Arc::ptr_eq(&old, f.browser.image()));
    assert!(f.browser.take_notice().is_some() && f.browser.is_bad(0));
}

#[test]
fn dropped_files_stay_away_but_those_a_command_renamed_come_back() {
    let mut f = browsed(5);
    f.browser.remove(&[1]);
    f.browser.vanish(&[2]);
    assert!(f.browser.known_names().contains(&"1".into()));
    f.browser
        .apply(&changes(&[], &[], &[("1", "6"), ("2", "7")], &["1"]));
    assert_eq!(listed(&f.browser), ["0", "3", "4", "7"]);
}

#[test]
fn only_a_browsed_folder_gets_new_files() {
    let mut f = fixture(2, &[], ROOMY, 1);
    assert_eq!(f.browser.watched(), Some(".".into()));
    f.browser.apply(&changes(&["5"], &[], &[("1", "4")], &[]));
    assert_eq!(listed(&f.browser), ["0", "4"]);
    let two = fixture_of(vec!["1".into()], ROOMY, 1);
    assert!(two.browser.watched().is_some());
}

#[test]
fn alternate_goes_back_and_forth() {
    let mut f = browsed(6);
    assert!(!f.browser.alternate());
    f.go(Nav::At(4));
    f.browser.alternate();
    assert_eq!(f.browser.position(), 0);
    f.browser.alternate();
    assert_eq!(f.browser.position(), 4);
}

#[test]
fn changes_in_the_gallery_reach_the_viewer_when_it_is_back() {
    let mut f = browsed(4);
    f.browser.enter_gallery();
    f.browser.reorder(Model::cut);
    f.browser.apply(&changes(&["7"], &["0"], &[], &["2"]));
    assert!(f.browser.order().cut_ids().is_empty());
    assert_eq!(listed(&f.browser), ["1", "2", "3", "7"]);
    f.browser.leave_gallery();
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!(f.browser.name(), "1");
}

/// Undoes, or redoes, and waits for the image.
fn step(f: &mut Fixture, change: fn(&mut Model) -> Changed) -> bool {
    let changed = f.browser.step_history(change).is_some();
    while f.browser.is_pending() {
        f.wait();
    }
    changed
}

#[test]
fn a_file_dropped_in_the_viewer_is_shown_again_by_undo() {
    let mut f = browsed(4);
    f.go(Nav::At(1));
    f.browser.drop_files(&[1]);
    while f.browser.is_pending() {
        f.wait();
    }
    assert_eq!((f.browser.name(), f.browser.count()), (OsStr::new("2"), 3));
    assert!(step(&mut f, Model::undo));
    assert_eq!(
        (f.browser.name(), f.browser.position()),
        (OsStr::new("1"), 1)
    );
    assert!(step(&mut f, Model::redo));
    assert_eq!(
        (f.browser.name(), f.browser.position()),
        (OsStr::new("2"), 1)
    );
    // Another one than that shown: the image stays.
    assert!(step(&mut f, Model::undo));
    f.go(Nav::At(3));
    f.browser.drop_files(&[0]);
    assert_eq!(f.browser.position(), 2);
    assert!(step(&mut f, Model::undo));
    assert_eq!(
        (f.browser.name(), f.browser.position()),
        (OsStr::new("3"), 3)
    );
    assert!(!step(&mut f, Model::undo));
}

#[test]
fn undo_brings_files_back_when_none_was_left_or_the_next_one_was_loading() {
    let mut f = browsed(2);
    f.browser.drop_files(&[0, 1]);
    assert!(f.browser.is_gone());
    assert!(step(&mut f, Model::undo));
    assert!(!f.browser.is_gone());
    assert_eq!((f.browser.name(), f.browser.count()), (OsStr::new("0"), 2));

    let mut f = fixture(3, &[], ROOMY, 1);
    f.browser.drop_files(&[0]);
    assert!(f.browser.is_pending());
    assert!(step(&mut f, Model::undo));
    assert_eq!(
        (f.browser.name(), f.browser.position()),
        (OsStr::new("0"), 0)
    );
}

#[test]
fn undo_of_a_drop_follows_what_happened_on_disk() {
    let mut f = browsed(7);
    f.browser.drop_files(&[1, 2, 3, 4]);
    let applied = f
        .browser
        .apply(&changes(&[], &["1"], &[("2", "8"), ("3", "5")], &["4"]));
    // What was moved over a listed file is what that shows now.
    assert!(applied.modified.contains(&5));
    assert_eq!(listed(&f.browser), ["0", "5", "6"]);
    assert!(step(&mut f, Model::undo));
    assert_eq!(listed(&f.browser), ["0", "8", "4", "5", "6"]);
    assert_eq!(f.browser.path_of(2), Some(Path::new("8")));

    // Deleted, and another file of that name made since; and one that a
    // command moved away after it had been dropped.
    let mut f = browsed(4);
    f.browser.drop_files(&[1, 2]);
    f.browser.apply(&changes(&[], &["1"], &[], &[]));
    f.browser.apply(&changes(&["1"], &[], &[], &[]));
    f.browser.vanish(&[2]);
    assert_eq!(listed(&f.browser), ["0", "1", "3"]);
    assert!(!step(&mut f, Model::undo));
    assert_eq!(listed(&f.browser), ["0", "1", "3"]);
}
