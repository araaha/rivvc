//! Order model with marks, cut/paste and undo.
//!
//! The model keeps one full order of all files. Cut entries stay at their
//! original places in it until they are pasted; positions taken and returned
//! by the operations count only the entries that are not cut.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;

use crate::files::natural_cmp;

/// Undo steps kept, each with the files that were in the list.
const HISTORY: usize = 100;

/// Positions whose cells need redrawing; `None` if nothing shown changed (a
/// change to a pending-cut file shows nowhere). It reaches
/// the longer of the old and new lengths when the length changed.
pub type Changed = Option<Range<usize>>;

struct Entry {
    name: OsString,
    marked: bool,
    cut: bool,
    /// It was marked when it was cut.
    was_marked: bool,
}

/// A selection in progress, from `anchor` to the cursor.
struct Visual {
    anchor: usize,
    /// What was marked when it began.
    before: HashSet<u64>,
}

/// What undoing goes back to.
struct Snapshot {
    /// With the dropped entries at their places.
    order: Vec<u64>,
    /// The entries dropped then.
    dropped: HashSet<u64>,
    cursor: Option<u64>,
}

#[derive(Default)]
pub struct Model {
    /// Indexed by id; ids are never reused.
    entries: Vec<Option<Entry>>,
    /// The entries the user took off the list, which undoing can bring back.
    /// To all else they are gone.
    dropped: HashMap<u64, Entry>,
    /// The order with the dropped entries at their places, as of the last
    /// change; only maintained while there are any.
    whole: Vec<u64>,
    /// `whole` was in natural order.
    whole_natural: bool,
    by_name: HashMap<OsString, u64>,
    full: Vec<u64>,
    /// `full` without the cut entries; only maintained while a cut is pending.
    view: Vec<u64>,
    cut: Vec<u64>,
    cursor: usize,
    cursor_id: Option<u64>,
    marks: usize,
    /// Counts the changes to which entries are marked.
    marks_revision: u64,
    /// The entry marking a range starts at.
    anchor: Option<u64>,
    visual: Option<Visual>,
    undo: VecDeque<Snapshot>,
    redo: Vec<Snapshot>,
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

    /// The order including pending-cut entries at their original places.
    pub fn full_order(&self) -> &[u64] {
        &self.full
    }

    /// The order to persist: the full one, and in it the dropped entries, which
    /// are still in the folder. Each follows the entry it came after.
    pub fn whole_order(&self) -> Vec<u64> {
        if self.dropped.is_empty() {
            return self.full.clone();
        }
        let mut after: HashMap<Option<u64>, Vec<u64>> = HashMap::new();
        let mut previous = None;
        for &id in &self.whole {
            if self.entry(id).is_some() {
                previous = Some(id);
            } else if let Some(entry) = self.dropped.get(&id)
                // Else another file has taken its name.
                && !self.by_name.contains_key(&entry.name)
            {
                after.entry(previous).or_default().push(id);
            }
        }
        let mut out = after.remove(&None).unwrap_or_default();
        for &id in &self.full {
            out.push(id);
            out.extend(after.remove(&Some(id)).into_iter().flatten());
        }
        if self.whole_natural && self.is_natural() {
            // Files may have been added or renamed.
            out.sort_by(|&a, &b| self.compare(a, b));
        }
        out
    }

    /// Makes `whole` the order the dropped entries have their places in.
    fn set_whole(&mut self, whole: Vec<u64>) {
        self.whole_natural = self.sorted(&whole);
        self.whole = whole;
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

    /// Marked entries. Cut ones never are.
    pub fn mark_count(&self) -> usize {
        self.marks
    }

    /// Changes whenever another set of entries is marked.
    pub fn marks_revision(&self) -> u64 {
        self.marks_revision
    }

    /// The position of the `count`th marked entry after `pos`, or before it,
    /// or of the last one there is. Nothing wraps around.
    pub fn marked_beyond(&self, pos: usize, forward: bool, count: usize) -> Option<usize> {
        let ids = self.ids();
        let marked = |&p: &usize| self.is_marked(ids[p]);
        let last = count.checked_sub(1)?;
        if forward {
            let found = (pos.saturating_add(1)..ids.len()).filter(marked);
            found.take(last.saturating_add(1)).last()
        } else {
            let found = (0..pos.min(ids.len())).rev().filter(marked);
            found.take(last.saturating_add(1)).last()
        }
    }

    pub fn is_visual(&self) -> bool {
        self.visual.is_some()
    }

    /// Starts marking everything from `pos` to wherever the cursor goes. Any
    /// change to the list ends this, keeping the marks.
    pub fn start_visual(&mut self, pos: usize) {
        if pos >= self.len() {
            return;
        }
        self.visual = None;
        self.set_cursor(pos);
        let before = self.ids().iter().copied();
        let before = before.filter(|&i| self.is_marked(i)).collect();
        self.visual = Some(Visual {
            anchor: pos,
            before,
        });
        self.set_mark(pos, true);
    }

    /// Without `keep`, the marks are again those from before the selection.
    pub fn end_visual(&mut self, keep: bool) {
        let Some(visual) = self.visual.take() else {
            return;
        };
        if keep {
            return;
        }
        for pos in 0..self.len() {
            let marked = visual.before.contains(&self.ids()[pos]);
            self.set_mark(pos, marked);
        }
    }

    /// Makes `pos` where `mark_range` starts.
    pub fn set_anchor(&mut self, pos: usize) {
        self.anchor = self.ids().get(pos).copied();
    }

    /// Marks everything from the anchor to `pos`, which becomes the anchor.
    /// Returns false without an anchor.
    pub fn mark_range(&mut self, pos: usize) -> bool {
        let Some(from) = self.anchor.and_then(|id| self.position_of(id)) else {
            return false;
        };
        if pos >= self.len() {
            return false;
        }
        for p in from.min(pos)..=from.max(pos) {
            self.set_mark(p, true);
        }
        self.set_anchor(pos);
        true
    }

    pub fn invert_marks(&mut self) {
        for pos in 0..self.len() {
            let marked = self.is_marked(self.ids()[pos]);
            self.set_mark(pos, !marked);
        }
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
        // Only between the two can the selection differ.
        if let Some(visual) = self.visual.take() {
            let selected = visual.anchor.min(new)..=visual.anchor.max(new);
            for p in old.min(new)..=old.max(new) {
                let on = selected.contains(&p) || visual.before.contains(&self.ids()[p]);
                self.set_mark(p, on);
            }
            self.visual = Some(visual);
        }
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
        self.marks_revision += 1;
        if marked {
            self.marks += 1;
        } else {
            self.marks -= 1;
        }
        Some(pos..pos + 1)
    }

    /// Clears all marks. Entries that are cut stay so when put back.
    pub fn clear_marks(&mut self) -> Changed {
        for &id in &self.cut {
            if let Some(entry) = &mut self.entries[id as usize] {
                entry.was_marked = false;
            }
        }
        for entry in self.dropped.values_mut() {
            entry.marked = false;
        }
        if self.marks == 0 {
            return None;
        }
        let first = self.ids().iter().position(|&i| self.is_marked(i));
        let last = self.ids().iter().rposition(|&i| self.is_marked(i));
        for entry in self.entries.iter_mut().flatten() {
            entry.marked = false;
        }
        self.marks = 0;
        self.marks_revision += 1;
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

    /// Exchanges the two marked entries, which stay marked. Does nothing unless
    /// exactly two are, or while a cut is pending.
    pub fn swap(&mut self) -> Changed {
        if !self.cut.is_empty() || self.marks != 2 {
            return None;
        }
        let marked = |&i: &u64| self.is_marked(i);
        let a = self.full.iter().position(marked)?;
        let b = self.full.iter().rposition(marked)?;
        let mut new = self.full.clone();
        new.swap(a, b);
        self.reorder(new)
    }

    /// Goes back to the natural order of the names, as one undo step.
    pub fn sort(&mut self) -> Changed {
        if !self.cut.is_empty() {
            return None;
        }
        let mut new = self.full.clone();
        new.sort_by(|&a, &b| self.compare(a, b));
        if new == self.full {
            return None;
        }
        self.edit(|model| {
            model.reorder_silently(new);
            let mut whole = model.whole_order();
            whole.sort_by(|&a, &b| model.compare(a, b));
            model.set_whole(whole);
            Vec::new()
        })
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
    /// A further cut appends to the pending one. What is cut is not marked any
    /// more, so that marks are always on entries that are shown.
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
                    entry.was_marked = std::mem::take(&mut entry.marked);
                }
            }
            model.marks_revision += u64::from(model.marks > 0);
            // It took all of them.
            model.marks = 0;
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
            model.uncut(false);
            model.reorder_silently(new);
            Vec::new()
        })
    }

    /// Puts the cut entries back where they were, marked as before. Call this too when leaving
    /// the gallery without pasting.
    pub fn cancel_cut(&mut self) -> Changed {
        if self.cut.is_empty() {
            return None;
        }
        self.edit(|model| {
            model.cursor_id = model.cursor_id.or(model.cut.first().copied());
            model.uncut(true);
            Vec::new()
        })
    }

    fn uncut(&mut self, mark: bool) {
        for id in std::mem::take(&mut self.cut) {
            if let Some(entry) = &mut self.entries[id as usize] {
                entry.cut = false;
                if std::mem::take(&mut entry.was_marked) && mark {
                    entry.marked = true;
                    self.marks += 1;
                    self.marks_revision += 1;
                }
            }
        }
        self.view.clear();
    }

    /// Reverts the last reordering or dropping, or cancels the pending cut.
    pub fn undo(&mut self) -> Changed {
        if !self.cut.is_empty() {
            return self.cancel_cut();
        }
        while let Some(snapshot) = self.undo.pop_back() {
            let new = self.restore(&snapshot);
            // External changes can leave a step with nothing to do.
            if new != self.full {
                let now = self.snapshot();
                self.redo.push(now);
                return self.go_to(&snapshot, new);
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
                let now = self.snapshot();
                self.undo.push_back(now);
                return self.go_to(&snapshot, new);
            }
        }
        None
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            order: self.whole_order(),
            dropped: self.dropped.keys().copied().collect(),
            cursor: self.cursor_id,
        }
    }

    /// Makes `new` the order, which is that of `snapshot` as `restore` returned
    /// it. The cursor returns to a file that comes back if it was on it.
    fn go_to(&mut self, snapshot: &Snapshot, new: Vec<u64>) -> Changed {
        self.edit(|model| {
            model.set_whole(snapshot.order.clone());
            for &id in &new {
                if let Some(entry) = model.dropped.remove(&id) {
                    model.marks += usize::from(entry.marked);
                    model.marks_revision += u64::from(entry.marked);
                    model.by_name.insert(entry.name.clone(), id);
                    model.entries[id as usize] = Some(entry);
                    if snapshot.cursor == Some(id) {
                        model.cursor_id = Some(id);
                    }
                }
            }
            let old = std::mem::replace(&mut model.full, new);
            for id in old {
                if snapshot.dropped.contains(&id) {
                    model.set_aside(id);
                }
            }
            model.natural.set(None);
            Vec::new()
        })
    }

    /// Takes the entries with these ids off the list, as one undo step. Those
    /// that are cut are left.
    pub fn drop_all(&mut self, ids: &[u64]) -> Changed {
        let shown = |id: &u64| self.entry(*id).is_some_and(|e| !e.cut);
        let ids: Vec<u64> = ids.iter().copied().filter(shown).collect();
        if ids.is_empty() {
            return None;
        }
        self.edit(|model| {
            model.remember();
            model.set_whole(model.whole_order());
            for id in ids {
                model.set_aside(id);
            }
            model.drop_destroyed();
            Vec::new()
        })
    }

    /// Moves an entry to the dropped ones; it must leave `full` too.
    fn set_aside(&mut self, id: u64) {
        if let Some(entry) = self.entries[id as usize].take() {
            self.by_name.remove(&entry.name);
            self.marks -= usize::from(entry.marked);
            self.marks_revision += u64::from(entry.marked);
            self.dropped.insert(id, entry);
        }
    }

    /// The entries taken off with `drop_all`, in no order.
    pub fn dropped(&self) -> impl Iterator<Item = (u64, &OsStr)> {
        self.dropped.iter().map(|(&id, e)| (id, &*e.name))
    }

    /// The file of a dropped entry has disappeared: it cannot come back.
    pub fn forget_dropped(&mut self, id: u64) {
        self.dropped.remove(&id);
    }

    /// The file of a dropped entry was renamed.
    pub fn rename_dropped(&mut self, id: u64, name: OsString) {
        if let Some(entry) = self.dropped.get_mut(&id) {
            entry.name = name;
        }
    }

    /// The order of `snapshot`, adjusted to the files that exist now: removed
    /// ones are left out, and added ones go to their natural places if the rest
    /// is in natural order, else after their current predecessors.
    fn restore(&self, snapshot: &Snapshot) -> Vec<u64> {
        let mut known = vec![false; self.entries.len()];
        let mut base = Vec::with_capacity(self.full.len());
        let listed = |id: &&u64| !snapshot.dropped.contains(id);
        for &id in snapshot.order.iter().filter(listed) {
            // Another file may have taken the name of a dropped one.
            let dropped = self.dropped.get(&id);
            if self.entry(id).is_some()
                || dropped.is_some_and(|e| !self.by_name.contains_key(&e.name))
            {
                known[id as usize] = true;
                base.push(id);
            }
        }
        let is_new = |i: &u64| !known[*i as usize] && !snapshot.dropped.contains(i);
        if !self.full.iter().any(is_new) {
            return base;
        }
        let mut out = Vec::with_capacity(self.full.len());
        if self.sorted(&base) {
            let mut added = self.full.clone();
            added.retain(is_new);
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
                } else if is_new(&id) {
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

    /// Files appeared. The names must be new; their ids follow on the last
    /// one, in this order.
    pub fn add_all(&mut self, names: Vec<OsString>) -> Changed {
        if names.is_empty() {
            return None;
        }
        self.edit(|model| {
            for name in names {
                debug_assert!(!model.by_name.contains_key(&name));
                model.insert(name);
            }
            Vec::new()
        })
    }

    /// A file disappeared.
    pub fn remove(&mut self, name: &OsStr) -> Changed {
        self.remove_all([name])
    }

    /// Files disappeared.
    pub fn remove_all<'a>(&mut self, names: impl IntoIterator<Item = &'a OsStr>) -> Changed {
        let names: Vec<_> = names
            .into_iter()
            .filter(|&n| self.by_name.contains_key(n))
            .collect();
        if names.is_empty() {
            return None;
        }
        self.edit(|model| {
            for name in names {
                if let Some(id) = model.by_name.remove(name) {
                    model.destroy(id);
                }
            }
            model.drop_destroyed();
            Vec::new()
        })
    }

    /// A file was renamed, possibly over another one.
    pub fn rename(&mut self, old: &OsStr, new: &OsStr) -> Changed {
        self.apply_renames(&[(old.to_os_string(), new.to_os_string())])
    }

    /// Renames that happened at once, so that names may be swapped. A
    /// natural order stays one; in another, each file keeps its place.
    pub fn apply_renames(&mut self, renames: &[(OsString, OsString)]) -> Changed {
        self.edit(|model| {
            let natural = model.is_natural();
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
            if natural {
                let mut full = std::mem::take(&mut model.full);
                full.sort_by(|&a, &b| model.compare(a, b));
                model.full = full;
            }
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
            was_marked: false,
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
            self.marks_revision += u64::from(entry.marked);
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
        let entry = |i| self.entry(i).or_else(|| self.dropped.get(&i));
        let name = |i| entry(i).map_or(&[][..], |e| e.name.as_bytes());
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
        self.remember();
        self.full = new;
        self.natural.set(None);
    }

    /// Makes what there is now an undo step.
    fn remember(&mut self) {
        if self.undo.len() == HISTORY {
            self.undo.pop_front();
        }
        let now = self.snapshot();
        self.undo.push_back(now);
        self.redo.clear();
    }

    /// Runs a change to the order or the cut, keeps the cursor on its entry and
    /// works out what to redraw. `change` returns the ids to redraw even if
    /// they stay in place.
    fn edit(&mut self, change: impl FnOnce(&mut Self) -> Vec<u64>) -> Changed {
        // Positions are about to mean other entries.
        self.visual = None;
        let old = self.ids().to_vec();
        let old_cursor = (self.cursor(), self.cursor_id);
        let touched = change(self);
        if self.dropped.is_empty() {
            self.whole = Vec::new();
        } else {
            self.set_whole(self.whole_order());
        }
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
