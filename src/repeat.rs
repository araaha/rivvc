//! Client-side key repeat as described by `wl_keyboard.repeat_info`. The
//! caller supplies the time.

use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Repeat {
    /// Time between repeats; `None` if repeating is off.
    interval: Option<Duration>,
    delay: Duration,
    /// The repeating key and when it is next due.
    held: Option<(u32, Instant)>,
}

impl Repeat {
    /// Off until `set_info` is called.
    pub fn new() -> Self {
        Self::default()
    }

    /// `rate` in repeats per second (zero disables), `delay` in milliseconds
    /// before the first one. Stops a repeat in progress.
    pub fn set_info(&mut self, rate: i32, delay: i32) {
        self.interval = u32::try_from(rate)
            .ok()
            .filter(|&r| r > 0)
            .map(|r| (Duration::from_secs(1) / r).max(Duration::from_millis(1)));
        self.delay = Duration::from_millis(delay.max(0) as u64);
        self.held = None;
    }

    /// Starts repeating `key`, in place of any other.
    pub fn press(&mut self, key: u32, now: Instant) {
        self.held = self.interval.map(|_| (key, now + self.delay));
    }

    /// Stops if `key` is the one repeating.
    pub fn release(&mut self, key: u32) {
        if self.held.is_some_and(|(k, _)| k == key) {
            self.held = None;
        }
    }

    /// Stops, as when the keyboard focus is lost.
    pub fn cancel(&mut self) {
        self.held = None;
    }

    /// When `tick` will next return a key.
    pub fn deadline(&self) -> Option<Instant> {
        self.held.map(|(_, at)| at)
    }

    /// Timeout for `poll`: milliseconds until the deadline, rounded up, or -1
    /// if there is none.
    pub fn poll_timeout(&self, now: Instant) -> i32 {
        self.deadline().map_or(-1, |at| {
            let left = at.saturating_duration_since(now);
            i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
        })
    }

    /// The key to act on if a repeat is due. The next one is a full interval
    /// after `now`, so neither a late call nor a key the caller ignores (because
    /// it is not ready for it) is ever made up for.
    pub fn tick(&mut self, now: Instant) -> Option<u32> {
        let interval = self.interval?;
        let (key, at) = self.held.as_mut()?;
        if now < *at {
            return None;
        }
        *at = now + interval;
        Some(*key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn started() -> (Repeat, Instant) {
        let mut r = Repeat::new();
        r.set_info(10, 300);
        let t = Instant::now();
        r.press(1, t);
        (r, t)
    }

    #[test]
    fn waits_for_the_delay_then_repeats_at_the_rate() {
        let (mut r, t) = started();
        assert_eq!(r.deadline(), Some(t + ms(300)));
        assert_eq!(r.poll_timeout(t), 300);
        assert_eq!(r.poll_timeout(t + Duration::from_micros(299_500)), 1);
        assert_eq!(r.tick(t + ms(299)), None);
        assert_eq!(r.tick(t + ms(300)), Some(1));
        assert_eq!(r.tick(t + ms(399)), None);
        assert_eq!(r.tick(t + ms(400)), Some(1));
    }

    #[test]
    fn late_or_ignored_ticks_are_not_made_up() {
        let (mut r, t) = started();
        assert_eq!(r.tick(t + ms(2000)), Some(1));
        assert_eq!(r.tick(t + ms(2000)), None);
        assert_eq!(r.deadline(), Some(t + ms(2100)));
        assert_eq!(r.poll_timeout(t + ms(3000)), 0);
    }

    #[test]
    fn release_cancel_and_takeover() {
        let (mut r, t) = started();
        r.press(2, t + ms(100));
        r.release(1);
        assert_eq!(r.tick(t + ms(400)), Some(2));
        r.release(2);
        assert_eq!((r.deadline(), r.poll_timeout(t)), (None, -1));
        r.press(3, t);
        r.cancel();
        assert_eq!(r.tick(t + ms(1000)), None);
    }

    #[test]
    fn rate_zero_disables() {
        let (mut r, t) = started();
        r.set_info(0, 300);
        assert_eq!(r.deadline(), None);
        r.press(1, t);
        assert_eq!(r.tick(t + ms(1000)), None);
    }
}
