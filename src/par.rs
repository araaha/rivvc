//! Small persistent thread pool. Spawning scoped threads costs 0.3-0.5 ms per
//! frame on a 16-thread machine, which is too much for the render path.

use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};

type Task = dyn Fn(usize) + Sync;

#[derive(Clone, Copy)]
struct Job {
    task: *const Task,
    count: usize,
}

// SAFETY: the pointee is Sync, and `Pool::run` keeps it alive until every
// worker that copied the job has finished with it.
unsafe impl Send for Job {}

struct State {
    job: Option<Job>,
    epoch: u64,
    active: usize,
}

struct Pool {
    workers: usize,
    owner: Mutex<()>,
    state: Mutex<State>,
    work: Condvar,
    done: Condvar,
    next: AtomicUsize,
    panicked: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            workers: threads - 1,
            owner: Mutex::new(()),
            state: Mutex::new(State {
                job: None,
                epoch: 0,
                active: 0,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            next: AtomicUsize::new(0),
            panicked: AtomicBool::new(false),
        }));
        for _ in 0..pool.workers {
            // If spawning fails the caller simply does more of the work.
            let _ = std::thread::Builder::new()
                .name("rivvc-worker".into())
                .spawn(move || pool.worker());
        }
        pool
    })
}

impl Pool {
    fn drain(&self, job: Job) {
        loop {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            if i >= job.count {
                return;
            }
            // SAFETY: see `unsafe impl Send for Job`.
            unsafe { (*job.task)(i) };
        }
    }

    fn worker(&self) {
        let mut seen = 0;
        loop {
            let job = {
                let mut s = lock(&self.state);
                loop {
                    match s.job {
                        Some(job) if s.epoch != seen => {
                            seen = s.epoch;
                            s.active += 1;
                            break job;
                        }
                        _ => s = self.work.wait(s).unwrap_or_else(|e| e.into_inner()),
                    }
                }
            };
            if catch_unwind(AssertUnwindSafe(|| self.drain(job))).is_err() {
                self.panicked.store(true, Ordering::Relaxed);
            }
            let mut s = lock(&self.state);
            s.active -= 1;
            if s.active == 0 {
                self.done.notify_all();
            }
        }
    }

    fn run<'a>(&self, count: usize, task: &'a (dyn Fn(usize) + Sync + 'a)) {
        // A second concurrent (or nested) caller runs serially instead of waiting.
        let Ok(_owner) = self.owner.try_lock() else {
            (0..count).for_each(task);
            return;
        };
        // SAFETY: only erases the lifetime. `Finish` below does not let this
        // function return or unwind while a worker still holds the pointer.
        let task: *const Task =
            unsafe { std::mem::transmute::<&'a (dyn Fn(usize) + Sync + 'a), &'static Task>(task) };
        let job = Job { task, count };
        {
            let mut s = lock(&self.state);
            self.next.store(0, Ordering::Relaxed);
            s.job = Some(job);
            s.epoch += 1;
        }
        self.work.notify_all();

        struct Finish<'a>(&'a Pool);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                let mut s = lock(&self.0.state);
                s.job = None;
                while s.active > 0 {
                    s = self.0.done.wait(s).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        let finish = Finish(self);
        self.drain(job);
        drop(finish);
        assert!(
            !self.panicked.swap(false, Ordering::Relaxed),
            "worker thread panicked"
        );
    }
}

/// Creates the pool now, so that the first parallel call does not pay for
/// spawning the threads.
pub(crate) fn warm_up() {
    pool();
}

/// Splits `buf` into bands of whole rows of `row_len` elements and calls
/// `f(first_row, band)` for each, in parallel if `parallel` is set.
pub(crate) fn for_rows<T: Send>(
    buf: &mut [T],
    row_len: usize,
    parallel: bool,
    f: impl Fn(Range<usize>, &mut [T]) + Sync,
) {
    let rows = buf.len().checked_div(row_len).unwrap_or(0);
    if rows == 0 {
        return;
    }
    let buf = &mut buf[..rows * row_len];
    if !parallel {
        return f(0..rows, buf);
    }
    let pool = pool();
    // More bands than threads, so that a late-waking worker does not stall us.
    let per_band = rows.div_ceil((pool.workers + 1) * 4).max(1);
    struct Base<T>(*mut T);
    // SAFETY: each task index gets a disjoint part of the buffer.
    unsafe impl<T: Send> Sync for Base<T> {}
    impl<T> Base<T> {
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    let base = Base(buf.as_mut_ptr());
    pool.run(rows.div_ceil(per_band), &|i| {
        let start = i * per_band;
        let end = (start + per_band).min(rows);
        // SAFETY: start..end rows lie inside `buf`, bands do not overlap, and
        // `run` returns before the borrow of `buf` ends.
        let band = unsafe {
            std::slice::from_raw_parts_mut(base.ptr().add(start * row_len), (end - start) * row_len)
        };
        f(start..end, band);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_visited_once() {
        for _ in 0..200 {
            let mut v = vec![0u32; 3 * 1001];
            for_rows(&mut v, 3, true, |rows, band| {
                for (y, row) in rows.zip(band.chunks_mut(3)) {
                    row.iter_mut().for_each(|p| *p += y as u32 + 1);
                }
            });
            assert!(v.iter().enumerate().all(|(i, &p)| p == (i / 3) as u32 + 1));
        }
    }
}
