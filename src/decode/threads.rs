//! How many threads the libraries with pools of their own may use.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Decodes running now that have a share of the cores.
static BUDGET: Budget = Budget(AtomicUsize::new(0));

struct Budget(AtomicUsize);

/// A decode's part of the cores, returned on drop.
pub(super) struct Share<'a> {
    budget: &'a Budget,
    pub(super) threads: usize,
}

pub(super) fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// The cores divided by the decodes running, this one included, so that one
/// alone gets them all. Those already running keep what they have.
pub(super) fn share() -> Share<'static> {
    BUDGET.share(cores())
}

impl Budget {
    fn share(&self, cores: usize) -> Share<'_> {
        let active = self.0.fetch_add(1, Ordering::Relaxed) + 1;
        Share {
            budget: self,
            threads: (cores / active).max(1),
        }
    }
}

impl Drop for Share<'_> {
    fn drop(&mut self) {
        self.budget.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_decodes_share_the_cores() {
        let budget = Budget(AtomicUsize::new(0));
        let shares: Vec<_> = (0..6).map(|_| budget.share(16)).collect();
        let threads: Vec<_> = shares.iter().map(|s| s.threads).collect();
        assert_eq!(threads, [16, 8, 5, 4, 3, 2]);
        drop(shares);
        assert_eq!(budget.share(16).threads, 16);
        let _busy = budget.share(1);
        assert_eq!(budget.share(1).threads, 1);
    }
}
