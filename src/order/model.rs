//! Order model with marks, cut/paste and undo.
//!
//! The model keeps one full order of all files. Cut entries stay at their
//! original places in it until they are pasted; positions taken and returned
//! by the operations count only the entries that are not cut.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;

use crate::files::natural_cmp;

/// Undo steps kept.
const HISTORY: usize = 100;

/// Positions whose cells need redrawing; `None` if nothing shown changed (a
/// change to a pending-cut file shows nowhere). It reaches
/// the longer of the old and new lengths when the length changed.
pub type Changed = Option<Range<usize>>;

struct Entry {
    name: OsString,
    marked: bool,
    cut: bool,
}

#[derive(Default)]
pub struct Model {
    /// Indexed by id; ids are never reused.
    entries: Vec<Option<Entry>>,
    by_name: HashMap<OsString, u64>,
    full: Vec<u64>,
    /// `full` without the cut entries; only maintained while a cut is pending.
    view: Vec<u64>,
    cut: Vec<u64>,
    cursor: usize,
    cursor_id: Option<u64>,
    marks: usize,
    undo: VecDeque<Vec<u64>>,
    redo: Vec<Vec<u64>>,
    natural: Cell<Option<bool>>,
}

impl Model {
    /// Starts with the files in the given order. Repeated names are skipped.
    pub fn new(names: impl IntoIterator<Item = OsString>) -> Self {
        let mut model = Self::default();
        for name in names {
            if !model.by_name.contains_key(&name) {
                let id = model.create(name);
                model.full.push(id);
            }
        }
        model.cursor_id = model.full.first().copied();
        model
    }

    /// The ids in display order, without cut entries.
    pub fn ids(&self) -> &[u64] {
        if self.cut.is_empty() {
            &self.full
        } else {
            &self.view
        }
    }

    pub fn len(&self) -> usize {
        self.ids().len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids().is_empty()
    }

    /// The order including pending-cut entries at their original places. This
    /// is the order to persist.
    pub fn full_order(&self) -> &[u64] {
        &self.full
    }

    /// The pending cut, in paste order.
    pub fn cut_ids(&self) -> &[u64] {
        &self.cut
    }

    pub fn name(&self, id: u64) -> Option<&OsStr> {
        self.entry(id).map(|e| e.name.as_os_str())
    }

    pub fn id_of(&self, name: &OsStr) -> Option<u64> {
        self.by_name.get(name).copied()
    }

    /// Linear in the number of entries.
    pub fn position_of(&self, id: u64) -> Option<usize> {
        self.ids().iter().position(|&i| i == id)
    }

    /// The cursor position; `None` if no entry is shown.
    pub fn cursor(&self) -> Option<usize> {
        self.cursor_id.map(|_| self.cursor)
    }

    pub fn cursor_id(&self) -> Option<u64> {
        self.cursor_id
    }

    pub fn is_marked(&self, id: u64) -> bool {
        self.entry(id).is_some_and(|e| e.marked)
    }

    /// Marked entries, including cut ones.
    pub fn mark_count(&self) -> usize {
        self.marks
    }

    /// Whether the full order is the natural sort of the names.
    pub fn is_natural(&self) -> bool {
        if let Some(natural) = self.natural.get() {
            return natural;
        }
        let natural = self.sorted(&self.full);
        self.natural.set(Some(natural));
        natural
    }

    /// Moves the cursor, clamped to the last entry.
    pub fn set_cursor(&mut self, pos: usize) -> Changed {
        let old = self.cursor()?;
        let new = pos.min(self.len() - 1);
        if new == old {
            return None;
        }
        self.cursor = new;
        self.cursor_id = Some(self.ids()[new]);
        Some(old.min(new)..old.max(new) + 1)
    }

    /// Toggles the mark under the cursor.
    pub fn toggle_mark(&mut self) -> Changed {
        let pos = self.cursor()?;
        let marked = self.is_marked(self.ids()[pos]);
        self.set_mark(pos, !marked)
    }

    /// Sets or clears the mark of the entry at `pos`.
    pub fn set_mark(&mut self, pos: usize, marked: bool) -> Changed {
        let &id = self.ids().get(pos)?;
        let entry = self.entries[id as usize].as_mut()?;
        if entry.marked == marked {
            return None;
        }
        entry.marked = marked;
        if marked {
            self.marks += 1;
        } else {
            self.marks -= 1;
        }
        Some(pos..pos + 1)
    }

    /// Clears all marks, those of cut entries too.
    pub fn clear_marks(&mut self) -> Changed {
        if self.marks == 0 {
            return None;
        }
        let first = self.ids().iter().position(|&i| self.is_marked(i));
        let last = self.ids().iter().rposition(|&i| self.is_marked(i));
        for entry in self.entries.iter_mut().flatten() {
            entry.marked = false;
        }
        self.marks = 0;
        Some(first?..last? + 1)
    }

    // The moves below act on the marked entries, or on the one under the cursor
    // if none is marked. Marked entries are first gathered into one block at
    // the cursor. All of them do nothing while a cut is pending.

    pub fn nudge_left(&mut self, count: usize) -> Changed {
        self.shift(|at, _| at.saturating_sub(count))
    }

    pub fn nudge_right(&mut self, count: usize) -> Changed {
        self.shift(|at, _| at.saturating_add(count))
    }

    /// Moves up by `rows` rows of `columns` entries, as an insertion.
    pub fn nudge_up(&mut self, rows: usize, columns: usize) -> Changed {
        self.nudge_left(rows.saturating_mul(columns))
    }

    pub fn nudge_down(&mut self, rows: usize, columns: usize) -> Changed {
        self.nudge_right(rows.saturating_mul(columns))
    }

    /// Moves so that the first moved entry ends up at `pos`, clamped.
    pub fn move_to(&mut self, pos: usize) -> Changed {
        self.shift(|_, _| pos)
    }

    pub fn move_to_start(&mut self) -> Changed {
        self.move_to(0)
    }

    pub fn move_to_end(&mut self) -> Changed {
        self.shift(|_, end| end)
    }

    /// Drops the dragged entry at the insertion point `at` (0..=len). A marked
    /// entry takes all marked entries with it.
    pub fn drag(&mut self, id: u64, at: usize) -> Changed {
        if !self.cut.is_empty() || !self.full.contains(&id) {
            return None;
        }
        let marked = self.is_marked(id);
        let at = at.min(self.full.len());
        let (block, rest): (Vec<u64>, Vec<u64>) = self
            .full
            .iter()
            .partition(|&&i| if marked { self.is_marked(i) } else { i == id });
        let before = self.full[..at]
            .iter()
            .filter(|&&i| if marked { !self.is_marked(i) } else { i != id })
            .count();
        self.reorder(splice(rest, &block, before))
    }

    /// `to` maps the block's position among the other entries, and their
    /// number, to the destination.
    fn shift(&mut self, to: impl FnOnce(usize, usize) -> usize) -> Changed {
        if !self.cut.is_empty() {
            return None;
        }
        let cursor_id = self.cursor_id?;
        let marked = self.marks > 0;
        let moving = |i: u64| {
            if marked {
                self.is_marked(i)
            } else {
                i == cursor_id
            }
        };
        let (block, rest): (Vec<u64>, Vec<u64>) = self.full.iter().partition(|&&i| moving(i));
        let at = self.full[..self.cursor]
            .iter()
            .filter(|&&i| !moving(i))
            .count();
        let to = to(at, rest.len());
        self.reorder(splice(rest, &block, to))
    }

    /// Cuts the marked entries, or the one under the cursor if none is marked.
    /// A further cut appends to the pending one.
    pub fn cut(&mut self) -> Changed {
        let cursor_id = self.cursor_id?;
        let mut taken: Vec<u64> = self.ids().to_vec();
        taken.retain(|&i| self.is_marked(i));
        if taken.is_empty() {
            taken.push(cursor_id);
        }
        self.edit(|model| {
            for &id in &taken {
                if let Some(entry) = &mut model.entries[id as usize] {
                    entry.cut = true;
                }
            }
            model.cut.extend_from_slice(&taken);
            Vec::new()
        })
    }

    pub fn paste_before(&mut self) -> Changed {
        self.paste(0)
    }

    pub fn paste_after(&mut self) -> Changed {
        self.paste(1)
    }

    fn paste(&mut self, after: usize) -> Changed {
        if self.cut.is_empty() {
            return None;
        }
        let at = self.cursor().map_or(0, |c| c + after);
        self.edit(|model| {
            let new = splice(model.view.clone(), &model.cut, at);
            model.uncut();
            model.reorder_silently(new);
            Vec::new()
        })
    }

    /// Puts the cut entries back where they were. Call this too when leaving
    /// the gallery without pasting.
    pub fn cancel_cut(&mut self) -> Changed {
        if self.cut.is_empty() {
            return None;
        }
        self.edit(|model| {
            model.cursor_id = model.cursor_id.or(model.cut.first().copied());
            model.uncut();
            Vec::new()
        })
    }

    fn uncut(&mut self) {
        for id in std::mem::take(&mut self.cut) {
            if let Some(entry) = &mut self.entries[id as usize] {
                entry.cut = false;
            }
        }
        self.view.clear();
    }

    /// Reverts the last reordering, or cancels the pending cut.
    pub fn undo(&mut self) -> Changed {
        if !self.cut.is_empty() {
            return self.cancel_cut();
        }
        while let Some(snapshot) = self.undo.pop_back() {
            let new = self.restore(&snapshot);
            // External changes can leave a step with nothing to do.
            if new != self.full {
                return self.edit(|model| {
                    model.redo.push(std::mem::replace(&mut model.full, new));
                    model.natural.set(None);
                    Vec::new()
                });
            }
        }
        None
    }

    pub fn redo(&mut self) -> Changed {
        if !self.cut.is_empty() {
            return None;
        }
        while let Some(snapshot) = self.redo.pop() {
            let new = self.restore(&snapshot);
            if new != self.full {
                return self.edit(|model| {
                    model
                        .undo
                        .push_back(std::mem::replace(&mut model.full, new));
                    model.natural.set(None);
                    Vec::new()
                });
            }
        }
        None
    }

    /// The order of `snapshot`, adjusted to the files that exist now: removed
    /// ones are dropped, and added ones go to their natural places if the rest
    /// is in natural order, else after their current predecessors.
    fn restore(&self, snapshot: &[u64]) -> Vec<u64> {
        let mut known = vec![false; self.entries.len()];
        let mut base = Vec::with_capacity(self.full.len());
        for &id in snapshot {
            if self.entry(id).is_some() {
                known[id as usize] = true;
                base.push(id);
            }
        }
        if base.len() == self.full.len() {
            return base;
        }
        let mut out = Vec::with_capacity(self.full.len());
        if self.sorted(&base) {
            let mut added = self.full.clone();
            added.retain(|&i| !known[i as usize]);
            added.sort_by(|&a, &b| self.compare(a, b));
            let mut added = added.into_iter().peekable();
            for id in base {
                while let Some(new) = added.next_if(|&n| self.compare(n, id) == Ordering::Less) {
                    out.push(new);
                }
                out.push(id);
            }
            out.extend(added);
        } else {
            let mut after: HashMap<Option<u64>, Vec<u64>> = HashMap::new();
            let mut previous = None;
            for &id in &self.full {
                if known[id as usize] {
                    previous = Some(id);
                } else {
                    after.entry(previous).or_default().push(id);
                }
            }
            out.extend(after.remove(&None).into_iter().flatten());
            for id in base {
                out.push(id);
                out.extend(after.remove(&Some(id)).into_iter().flatten());
            }
        }
        out
    }

    /// A file appeared.
    pub fn add(&mut self, name: OsString) -> Changed {
        if self.by_name.contains_key(&name) {
            return None;
        }
        self.edit(|model| {
            model.insert(name);
            Vec::new()
        })
    }

    /// A file disappeared.
    pub fn remove(&mut self, name: &OsStr) -> Changed {
        let id = self.id_of(name)?;
        self.edit(|model| {
            model.by_name.remove(name);
            model.destroy(id);
            model.drop_destroyed();
            Vec::new()
        })
    }

    /// A file was renamed, possibly over another one.
    pub fn rename(&mut self, old: &OsStr, new: &OsStr) -> Changed {
        self.apply_renames(&[(old.to_os_string(), new.to_os_string())])
    }

    /// Renames that happened at once, so that names may be swapped.
    pub fn apply_renames(&mut self, renames: &[(OsString, OsString)]) -> Changed {
        self.edit(|model| {
            let mut moved = Vec::new();
            let mut added = Vec::new();
            for (old, new) in renames {
                if old == new && model.by_name.contains_key(old) {
                    continue;
                }
                match model.by_name.remove(old) {
                    Some(id) => moved.push((id, new)),
                    None => added.push(new),
                }
            }
            let mut touched = Vec::new();
            let mut destroyed = false;
            for (id, new) in moved {
                if let Some(entry) = &mut model.entries[id as usize] {
                    entry.name.clone_from(new);
                }
                if let Some(replaced) = model.by_name.insert(new.clone(), id) {
                    if model.cursor_id == Some(replaced) {
                        model.cursor_id = Some(id);
                    }
                    model.destroy(replaced);
                    destroyed = true;
                }
                touched.push(id);
            }
            if destroyed {
                model.drop_destroyed();
            }
            model.natural.set(None);
            for name in added {
                if !model.by_name.contains_key(name) {
                    model.insert(name.clone());
                }
            }
            touched
        })
    }

    fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries.get(usize::try_from(id).ok()?)?.as_ref()
    }

    fn create(&mut self, name: OsString) -> u64 {
        let id = self.entries.len() as u64;
        self.by_name.insert(name.clone(), id);
        self.entries.push(Some(Entry {
            name,
            marked: false,
            cut: false,
        }));
        id
    }

    fn insert(&mut self, name: OsString) {
        let natural = self.is_natural();
        let at = if natural {
            self.full.partition_point(|&i| {
                self.name(i)
                    .is_some_and(|n| natural_cmp(n.as_bytes(), name.as_bytes()) == Ordering::Less)
            })
        } else {
            self.full.len()
        };
        let id = self.create(name);
        self.full.insert(at, id);
    }

    /// Forgets an entry; `drop_destroyed` must follow. Its name is left to the
    /// caller.
    fn destroy(&mut self, id: u64) {
        if let Some(entry) = self.entries[id as usize].take() {
            self.marks -= usize::from(entry.marked);
        }
    }

    fn drop_destroyed(&mut self) {
        let entries = &self.entries;
        let alive = |i: &u64| entries[*i as usize].is_some();
        self.full.retain(alive);
        self.cut.retain(alive);
        // Removal keeps a sorted order sorted, but may sort an unsorted one.
        if self.natural.get() != Some(true) {
            self.natural.set(None);
        }
    }

    fn compare(&self, a: u64, b: u64) -> Ordering {
        let name = |i| self.name(i).map_or(&[][..], OsStr::as_bytes);
        natural_cmp(name(a), name(b))
    }

    fn sorted(&self, ids: &[u64]) -> bool {
        ids.windows(2)
            .all(|w| self.compare(w[0], w[1]) != Ordering::Greater)
    }

    /// Makes `new` the order, as one undo step.
    fn reorder(&mut self, new: Vec<u64>) -> Changed {
        if new == self.full {
            return None;
        }
        self.edit(|model| {
            model.reorder_silently(new);
            Vec::new()
        })
    }

    fn reorder_silently(&mut self, new: Vec<u64>) {
        if new == self.full {
            return;
        }
        if self.undo.len() == HISTORY {
            self.undo.pop_front();
        }
        self.undo.push_back(std::mem::replace(&mut self.full, new));
        self.redo.clear();
        self.natural.set(None);
    }

    /// Runs a change to the order or the cut, keeps the cursor on its entry and
    /// works out what to redraw. `change` returns the ids to redraw even if
    /// they stay in place.
    fn edit(&mut self, change: impl FnOnce(&mut Self) -> Vec<u64>) -> Changed {
        let old = self.ids().to_vec();
        let old_cursor = (self.cursor(), self.cursor_id);
        let touched = change(self);
        if !self.cut.is_empty() {
            let entries = &self.entries;
            self.view.clone_from(&self.full);
            self.view
                .retain(|&i| entries[i as usize].as_ref().is_some_and(|e| !e.cut));
        }
        self.settle_cursor(&old);

        let new = self.ids();
        let longest = old.len().max(new.len());
        let differs = |i: &usize| old.get(*i) != new.get(*i);
        let mut range = (0..longest).find(differs).map(|first| {
            let last = (first..longest).rfind(differs).unwrap_or(first);
            first..last + 1
        });
        let mut include = |pos: usize| {
            let r = range.get_or_insert(pos..pos + 1);
            r.start = r.start.min(pos);
            r.end = r.end.max(pos + 1);
        };
        if !touched.is_empty() {
            let mut wanted = vec![false; self.entries.len()];
            for id in touched {
                wanted[id as usize] = true;
            }
            for (pos, &id) in new.iter().enumerate() {
                if wanted[id as usize] {
                    include(pos);
                }
            }
        }
        if old_cursor != (self.cursor(), self.cursor_id) {
            for pos in [old_cursor.0, self.cursor()].into_iter().flatten() {
                include(pos);
            }
        }
        range
    }

    /// Finds the cursor's entry again. If it is gone, takes the nearest one
    /// that followed it in `old`, else the nearest one before.
    fn settle_cursor(&mut self, old: &[u64]) {
        let shown = |i: u64| self.entry(i).is_some_and(|e| !e.cut);
        let id = self.cursor_id.filter(|&i| shown(i)).or_else(|| {
            let (before, after) = old.split_at(self.cursor.min(old.len()));
            after
                .iter()
                .chain(before.iter().rev())
                .copied()
                .find(|&i| shown(i))
                .or_else(|| self.ids().first().copied())
        });
        self.cursor = id.and_then(|i| self.position_of(i)).unwrap_or(0);
        self.cursor_id = id;
    }
}

/// `rest` with `block` inserted at `at`, clamped.
fn splice(mut rest: Vec<u64>, block: &[u64], at: usize) -> Vec<u64> {
    let at = at.min(rest.len());
    rest.splice(at..at, block.iter().copied());
    rest
}

#[cfg(test)]
mod tests;
