//! Decoded images, least recently used first out, within a byte budget.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use crate::decode::Image;

/// Images with more pixels than this get levels (see `render::shrink_levels`).
const LEVELS_ABOVE: usize = 12_500_000;

/// Bytes to set aside for the levels of an image of `pixels` pixels: they add
/// less than a third.
pub fn levels_bytes(pixels: usize) -> usize {
    if pixels > LEVELS_ABOVE {
        pixels.saturating_mul(size_of::<u32>()) / 3
    } else {
        0
    }
}

pub struct Entry {
    pub image: Arc<Image>,
    /// `None` until they have been made; empty for small images.
    pub levels: Option<Arc<Vec<Image>>>,
    used_at: u64,
}

impl Entry {
    pub fn bytes(&self) -> usize {
        let levels = self.levels.iter().flat_map(|l| l.iter());
        image_bytes(&self.image) + levels.map(image_bytes).sum::<usize>()
    }
}

pub fn image_bytes(image: &Image) -> usize {
    image.pixels.len() * size_of::<u32>()
}

/// How much entries are worth: those at `pinned` (shown) and `wanted` (waited
/// for) are never evicted, those in `plan` are worth more the earlier they
/// appear, and all others less than those, by age.
#[derive(Clone, Copy)]
pub struct Value<'a> {
    pub pinned: usize,
    pub wanted: Option<usize>,
    pub plan: &'a [usize],
}

impl Value<'_> {
    fn keeps(&self, index: usize) -> bool {
        index == self.pinned || Some(index) == self.wanted
    }

    fn rank(&self, index: usize) -> usize {
        let rank = self.plan.iter().position(|&i| i == index);
        rank.unwrap_or(usize::MAX)
    }
}

pub struct Cache {
    budget: usize,
    used: usize,
    clock: u64,
    entries: HashMap<usize, Entry>,
    /// Bytes set aside for decodes and levels under way.
    reserved: HashMap<usize, usize>,
}

impl Cache {
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            clock: 0,
            entries: HashMap::new(),
            reserved: HashMap::new(),
        }
    }

    /// Sets `bytes` aside for work on `index`, in place of any set aside for it
    /// before, evicting less valuable entries. Returns false if that would not
    /// make enough room. A pinned or wanted image may go over the budget, but
    /// only while nothing else has anything set aside.
    pub fn reserve(&mut self, index: usize, bytes: usize, value: Value<'_>) -> bool {
        self.release(index);
        if value.keeps(index) && !self.reserved.is_empty() {
            let kept = self.entries.iter();
            let kept = kept.filter(|&(&i, _)| i == index || value.keeps(i));
            let used = kept.map(|(_, e)| e.bytes()).sum::<usize>();
            let taken = self.reserved.values().sum::<usize>();
            if used.saturating_add(taken).saturating_add(bytes) > self.budget {
                return false;
            }
        }
        let fits = self.make_room(index, bytes, value);
        if fits {
            self.reserved.insert(index, bytes);
        }
        fits
    }

    /// Returns what was set aside for `index`.
    pub fn release(&mut self, index: usize) {
        self.reserved.remove(&index);
    }

    /// Whether `reserve` would succeed.
    pub fn fits(&self, index: usize, bytes: usize, value: Value<'_>) -> bool {
        value.keeps(index) || self.victims(index, bytes, value).is_some()
    }

    pub fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(&index)
    }

    /// Marks the entry as just used.
    pub fn touch(&mut self, index: usize) {
        self.clock += 1;
        if let Some(entry) = self.entries.get_mut(&index) {
            entry.used_at = self.clock;
        }
    }

    /// Adds an image, evicting less valuable ones. Returns false, leaving the
    /// cache alone, if that would not make enough room. A pinned or wanted
    /// image is always added. Ends any reservation for `index`.
    pub fn insert(&mut self, index: usize, image: Arc<Image>, value: Value<'_>) -> bool {
        self.release(index);
        if self.entries.contains_key(&index) {
            return true;
        }
        if !self.make_room(index, image_bytes(&image), value) {
            return false;
        }
        self.used += image_bytes(&image);
        self.clock += 1;
        let entry = Entry {
            image,
            levels: None,
            used_at: self.clock,
        };
        self.entries.insert(index, entry);
        true
    }

    /// Attaches levels to an entry, if it is still there and they fit, ending
    /// its reservation.
    pub fn set_levels(&mut self, index: usize, levels: Vec<Image>, value: Value<'_>) {
        if self.entries.get(&index).is_none_or(|e| e.levels.is_some()) {
            return;
        }
        self.release(index);
        let bytes = levels.iter().map(image_bytes).sum();
        if !self.make_room(index, bytes, value) {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&index) {
            entry.levels = Some(Arc::new(levels));
            self.used += bytes;
        }
    }

    /// Drops an entry whatever its value, leaving any reservation.
    pub fn remove(&mut self, index: usize) {
        if let Some(entry) = self.entries.remove(&index) {
            self.used -= entry.bytes();
        }
    }

    /// Evicts until within budget, for after the pinned image has changed.
    pub fn trim(&mut self, value: Value<'_>) {
        self.make_room(value.pinned, 0, value);
    }

    fn make_room(&mut self, index: usize, bytes: usize, value: Value<'_>) -> bool {
        match self.victims(index, bytes, value) {
            Some(victims) => {
                for i in victims {
                    if let Some(entry) = self.entries.remove(&i) {
                        self.used -= entry.bytes();
                    }
                }
                true
            }
            None => false,
        }
    }

    /// What to evict so that `bytes` more fit for `index`. `None` if they
    /// cannot, unless `index` is kept, which gets all that can go.
    fn victims(&self, index: usize, bytes: usize, value: Value<'_>) -> Option<Vec<usize>> {
        let reserved = self.reserved.values().sum::<usize>();
        let taken = reserved.saturating_add(bytes);
        let fits = |used: usize| used.saturating_add(taken) <= self.budget;
        if fits(self.used) {
            return Some(Vec::new());
        }
        let kept = value.keeps(index);
        let rank = value.rank(index);
        let mut victims: Vec<_> = self
            .entries
            .iter()
            .filter(|&(&i, _)| i != index && !value.keeps(i))
            .map(|(&i, e)| (Reverse(value.rank(i)), e.used_at, i, e.bytes()))
            .filter(|&(Reverse(r), ..)| kept || r > rank || r == usize::MAX)
            .collect();
        victims.sort_unstable();
        let mut used = self.used;
        let count = victims
            .iter()
            .take_while(|v| {
                let more = !fits(used);
                if more {
                    used -= v.3;
                }
                more
            })
            .count();
        (kept || fits(used)).then(|| victims[..count].iter().map(|v| v.2).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image of `n` pixels, 4 bytes each.
    fn image(n: usize) -> Arc<Image> {
        Arc::new(Image {
            width: n as u32,
            height: 1,
            pixels: vec![0; n],
            opaque: true,
        })
    }

    fn held(c: &Cache) -> Vec<usize> {
        let mut keys: Vec<_> = c.entries.keys().copied().collect();
        keys.sort_unstable();
        let total: usize = c.entries.values().map(Entry::bytes).sum();
        assert_eq!(total, c.used);
        keys
    }

    fn value(pinned: usize, plan: &[usize]) -> Value<'_> {
        Value {
            pinned,
            wanted: None,
            plan,
        }
    }

    #[test]
    fn evicts_the_least_recently_used_by_bytes() {
        let mut c = Cache::new(40);
        for i in 0..3 {
            assert!(c.insert(i, image(3), value(i, &[])));
        }
        c.touch(0);
        assert!(c.insert(3, image(3), value(3, &[])));
        assert_eq!(held(&c), [0, 2, 3]);
        assert!(c.insert(4, image(6), value(4, &[])));
        assert_eq!(held(&c), [3, 4]);
    }

    #[test]
    fn the_pinned_image_stays_even_over_budget() {
        let mut c = Cache::new(40);
        assert!(c.insert(0, image(100), value(0, &[0, 1])));
        assert!(!c.insert(1, image(1), value(0, &[0, 1])));
        assert_eq!(held(&c), [0]);
        assert!(c.insert(1, image(1), value(1, &[])));
        assert_eq!(held(&c), [1]);
    }

    #[test]
    fn a_preload_does_not_evict_better_entries() {
        let plan = [0, 1, 2, 3];
        let mut c = Cache::new(40);
        assert!(c.insert(0, image(5), value(0, &plan)));
        assert!(c.insert(2, image(5), value(0, &plan)));
        // Too large even without image 2, which therefore stays.
        assert!(!c.insert(1, image(6), value(0, &plan)));
        assert!(!c.insert(3, image(1), value(0, &plan)));
        assert_eq!(held(&c), [0, 2]);
        assert!(c.insert(1, image(5), value(0, &plan)));
        assert_eq!(held(&c), [0, 1]);
    }

    #[test]
    fn levels_count_and_trim_follows_the_pin() {
        let mut c = Cache::new(40);
        assert!(c.insert(0, image(4), value(0, &[])));
        assert!(c.insert(1, image(4), value(0, &[])));
        c.set_levels(0, vec![(*image(2)).clone()], value(0, &[]));
        assert_eq!(c.get(0).map(Entry::bytes), Some(24));
        assert_eq!(held(&c), [0, 1]);
        c.set_levels(1, vec![(*image(1)).clone()], value(0, &[]));
        assert!(c.get(1).is_some_and(|e| e.levels.is_none()));
        assert!(c.insert(2, image(100), value(2, &[])));
        c.trim(value(2, &[]));
        assert_eq!(held(&c), [2]);
    }

    #[test]
    fn reservations_count_until_released() {
        let plan = [0, 1, 2];
        let mut c = Cache::new(40);
        assert!(c.insert(0, image(4), value(0, &plan)));
        assert!(c.reserve(1, 20, value(0, &plan)));
        assert!(!c.fits(2, 8, value(0, &plan)));
        assert!(!c.reserve(2, 8, value(0, &plan)));
        assert!(!c.insert(2, image(2), value(0, &plan)));
        // The one waited for may go over the budget, but not on top of others.
        let wanted = Value {
            wanted: Some(2),
            ..value(0, &plan)
        };
        assert!(!c.reserve(2, 100, wanted));
        assert!(c.reserve(2, 4, wanted));
        c.release(1);
        assert!(c.reserve(2, 100, wanted));
        assert_eq!(held(&c), [0]);
        c.release(2);
        assert!(c.reserve(2, 8, value(0, &plan)));
    }

    #[test]
    fn levels_are_set_aside_for_exactly_the_images_that_get_them() {
        for (width, height) in [(5000, 2500), (5000, 2501)] {
            let len = width as usize * height as usize;
            let image = Image {
                width,
                height,
                pixels: vec![0; len],
                opaque: true,
            };
            let levels = crate::render::shrink_levels(&image);
            let bytes: usize = levels.iter().map(image_bytes).sum();
            assert_eq!(bytes == 0, levels_bytes(len) == 0);
            assert!(bytes <= levels_bytes(len));
        }
    }
}
