//! `RIVVC_TRACE=1` prints CLOCK_MONOTONIC timestamps to stderr.

use std::sync::atomic::{AtomicU64, Ordering};

/// Time of `init` in nanoseconds, or zero if tracing is off.
static START: AtomicU64 = AtomicU64::new(0);

macro_rules! trace {
    ($($arg:tt)*) => {
        if $crate::trace::enabled() {
            $crate::trace::print(format_args!($($arg)*));
        }
    };
}
pub(crate) use trace;

pub fn init() {
    if std::env::var_os("RIVVC_TRACE").is_some_and(|v| v == "1") {
        START.store(now(), Ordering::Relaxed);
    }
}

pub fn enabled() -> bool {
    START.load(Ordering::Relaxed) != 0
}

/// CLOCK_MONOTONIC in nanoseconds.
pub fn now() -> u64 {
    // `Instant` reads the same clock but does not expose its value.
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid place for the result.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

pub fn print(what: std::fmt::Arguments<'_>) {
    let t = now();
    let since = t.saturating_sub(START.load(Ordering::Relaxed));
    rivvc::errln!(
        "trace {}.{:06} +{:8.3} ms  {what}",
        t / 1_000_000_000,
        t % 1_000_000_000 / 1000,
        since as f64 / 1e6,
    );
}
