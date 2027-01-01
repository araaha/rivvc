//! What happens to the files while they are browsed: they come and go, get
//! other names, and get other contents.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{Browser, Nav, Query};
use crate::files;
use crate::order::rename::Rename;
use crate::watch::Changes;

/// What applying changes did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// The image to show is another one.
    pub image: bool,
    /// Files were added, removed or renamed.
    pub list: bool,
    /// Ids of the files whose contents changed.
    pub modified: Vec<u64>,
}

impl Browser {
    /// The folder to watch: the one browsed, or the one all files are in.
    pub fn watched(&self) -> Option<PathBuf> {
        if let Some(folder) = &self.folder {
            return Some(folder.clone());
        }
        let mut dirs = self.paths.iter().map(|p| files::folder_of(p));
        let first = dirs.next()?;
        dirs.all(|d| d == first).then(|| first.to_path_buf())
    }

    /// The file names that are not news if they are found in that folder,
    /// including those of files the user dropped from the list.
    pub fn known_names(&self) -> Vec<OsString> {
        let names = self.paths.iter().filter_map(|p| p.file_name());
        let known = names.filter(|&n| !self.vanished.contains(n));
        known.map(OsStr::to_os_string).collect()
    }

    /// Takes in what happened to the files of the `watched` folder. New ones
    /// are listed only if the folder is what is browsed.
    pub fn apply(&mut self, changes: &Changes) -> Applied {
        let mut applied = Applied::default();
        let ids: HashMap<OsString, usize> = (self.order.full_order().iter())
            .filter_map(|&id| {
                let name = self.paths[id as usize].file_name()?;
                Some((name.to_os_string(), id as usize))
            })
            .collect();
        let id = |name: &OsString| ids.get(name).copied();

        let mut renamed = Vec::new();
        let mut added: Vec<&OsString> = changes.added.iter().collect();
        for (old, new) in &changes.renamed {
            match id(old) {
                Some(id) => renamed.push((id, new)),
                // Taken off the list when a command moved it away, but it is
                // still in the folder.
                None if self.vanished.contains(old) => added.push(new),
                // Dropped by the user.
                None => {}
            }
        }
        let back = changes.modified.iter();
        added.extend(back.filter(|&n| id(n).is_none() && self.vanished.contains(n)));

        let moved: HashSet<usize> = renamed.iter().map(|r| r.0).collect();
        // Those another file took the name of are gone too.
        let replaced = renamed.iter().filter_map(|(_, new)| id(new));
        let gone: Vec<usize> = (changes.removed.iter().filter_map(id))
            .chain(replaced)
            .filter(|id| !moved.contains(id))
            .collect();
        let overwritten = self.apply_to_dropped(changes, &added, |name| {
            id(name).is_some_and(|id| !moved.contains(&id) && !gone.contains(&id))
        });
        for name in (changes.removed.iter())
            .chain(changes.renamed.iter().map(|(old, _)| old))
            .chain(added.iter().copied())
        {
            self.vanished.remove(name);
        }
        applied.list = !gone.is_empty() || !renamed.is_empty();
        applied.image = !gone.is_empty() && self.remove(&gone);

        self.rename_ids(&renamed);
        let present = |name: &OsString| {
            id(name).is_some_and(|id| self.listed(id) && !moved.contains(&id))
                || renamed.iter().any(|r| r.1 == name)
        };
        let new: Vec<PathBuf> = match &self.folder {
            Some(folder) => (added.into_iter().filter(|n| !present(n)))
                .map(|name| self.path_in(folder, name))
                .collect(),
            None => Vec::new(),
        };
        applied.list |= !new.is_empty();
        self.add(new);

        let mut now: HashMap<&OsStr, usize> = HashMap::new();
        if !changes.modified.is_empty() || !overwritten.is_empty() {
            let dropped = self.order.dropped().map(|(id, _)| id);
            for id in dropped.chain(self.order.full_order().iter().copied()) {
                if let Some(name) = self.paths[id as usize].file_name() {
                    now.insert(name, id as usize);
                }
            }
        }
        let modified = changes.modified.iter().chain(&overwritten);
        let modified: Vec<usize> = modified
            .filter_map(|n| now.get(n.as_os_str()).copied())
            .collect();
        for &id in &modified {
            self.invalidate(id);
        }
        applied.modified = modified.into_iter().map(|id| id as u64).collect();

        if applied.list {
            // Positions mean other files now.
            let end = self.count();
            if let Some((target, query)) = self.pending
                && let Some(start) = self.order.position_of(target as u64)
            {
                let query = Query {
                    start,
                    lo: 0,
                    end,
                    ..query
                };
                self.pending = Some((target, query));
            }
        }
        if !self.paused && self.is_gone() && self.count() > 0 {
            applied.image |= self.request(Query {
                start: self.gap.min(self.count() - 1),
                forward: true,
                lo: 0,
                end: self.count(),
                unasked: false,
            });
        }
        applied.image |= self.reload_current();
        self.schedule();
        applied
    }

    /// Has the files dropped by the user follow what happened on disk, so that
    /// undoing brings back what is there. `stays` tells whether a listed file
    /// keeps its name. Returns the names of listed files that a dropped one was
    /// moved over: that one is gone, and they have its contents.
    fn apply_to_dropped(
        &mut self,
        changes: &Changes,
        added: &[&OsString],
        stays: impl Fn(&OsString) -> bool,
    ) -> Vec<OsString> {
        let dropped: HashMap<OsString, u64> = (self.order.dropped())
            .filter_map(|(id, _)| {
                let name = self.paths[id as usize].file_name()?;
                Some((name.to_os_string(), id))
            })
            .collect();
        let mut overwritten = Vec::new();
        if dropped.is_empty() {
            return overwritten;
        }
        // Any file now of that name is another one, unless it was moved there.
        let taken = changes.renamed.iter().map(|(_, new)| new);
        let taken = taken.chain(added.iter().copied()).chain(&changes.removed);
        let from: HashSet<&OsString> = changes.renamed.iter().map(|(old, _)| old).collect();
        for name in taken.filter(|name| !from.contains(name)) {
            if let Some(&id) = dropped.get(name) {
                self.order.forget_dropped(id);
            }
        }
        for (old, new) in &changes.renamed {
            let Some(&id) = dropped.get(old) else {
                continue;
            };
            if stays(new) {
                self.order.forget_dropped(id);
                overwritten.push(new.clone());
            } else {
                self.rename_dropped(id, new);
            }
        }
        overwritten
    }

    fn rename_dropped(&mut self, id: u64, name: &OsStr) {
        let index = id as usize;
        self.paths[index] = self.paths[index].with_file_name(name);
        let path = self.paths[index].clone().into_os_string();
        self.order.rename_dropped(id, path);
        self.bad[index] = false;
        self.outdate_work(index);
    }

    /// The path of `name` in the folder, spelled as those of the other files.
    fn path_in(&self, folder: &Path, name: &OsStr) -> PathBuf {
        let bare = |p: &PathBuf| p.parent().is_some_and(|d| d.as_os_str().is_empty());
        if self.paths.first().is_some_and(bare) {
            PathBuf::from(name)
        } else {
            folder.join(name)
        }
    }

    /// Files of the one folder there is have been given other names, all at
    /// once.
    pub fn renamed(&mut self, renames: &[Rename]) {
        let to: HashMap<&OsStr, &OsString> = (renames.iter())
            .map(|r| (r.from.as_os_str(), &r.to))
            .collect();
        let renamed: Vec<(usize, &OsString)> = (self.order.full_order().iter())
            .filter_map(|&id| {
                let name = self.paths[id as usize].file_name()?;
                Some((id as usize, *to.get(name)?))
            })
            .collect();
        self.rename_ids(&renamed);
    }

    fn rename_ids(&mut self, renamed: &[(usize, &OsString)]) {
        if renamed.is_empty() {
            return;
        }
        let mut changes = Vec::with_capacity(renamed.len());
        for &(id, name) in renamed {
            let new = self.paths[id].with_file_name(name);
            let old = std::mem::replace(&mut self.paths[id], new.clone());
            changes.push((old.into_os_string(), new.into_os_string()));
            // It may just have been looked for under the old name.
            self.bad[id] = false;
            self.outdate_work(id);
        }
        self.order.apply_renames(&changes);
        self.revision += 1;
    }

    /// Lists files that are not listed yet.
    fn add(&mut self, new: Vec<PathBuf>) {
        if new.is_empty() {
            return;
        }
        // The model numbers them in this order.
        let names = new.iter().map(|p| p.as_os_str().to_owned()).collect();
        self.order.add_all(names);
        self.bad.resize(self.bad.len() + new.len(), false);
        self.paths.extend(new);
        self.revision += 1;
    }

    /// `remove`, for files a command made disappear. Should they turn up under
    /// another name, they are listed again.
    pub fn vanish(&mut self, gone: &[usize]) -> bool {
        for &id in gone {
            if self.listed(id) {
                let name = self.paths[id].file_name();
                self.vanished.extend(name.map(OsStr::to_os_string));
            }
        }
        self.remove(gone)
    }

    /// Loads the file anew, as if it had changed. The image shown stays until
    /// then. Returns true if it changed at once.
    pub fn reload(&mut self, id: u64) -> bool {
        self.invalidate(id as usize);
        let changed = self.reload_current();
        self.schedule();
        changed
    }

    /// Forgets all that came from the old contents of a file.
    fn invalidate(&mut self, id: usize) {
        self.bad[id] = false;
        self.sizes.remove(&id);
        self.stamps.remove(&id);
        self.on_demand.remove(&id);
        self.fresh.retain(|&i| i != id);
        self.outdate_work(id);
        if id != self.current {
            self.cache.remove(id);
        } else if self.has_image() {
            // It stays on screen until there is another.
            self.outdated = true;
        }
    }

    /// The result of any read or decode of the file under way is not to be
    /// used.
    fn outdate_work(&mut self, id: usize) {
        if self.decoding.contains(&id) {
            self.stale.insert(id);
        }
    }

    /// Work on a file that has changed since has ended: does it again if it is
    /// waited for. Returns true if the image to show changed.
    pub(super) fn retry(&mut self, index: usize) -> bool {
        self.stale.remove(&index);
        self.decoding.remove(&index);
        self.reading.remove(&index);
        self.in_flight.remove(&index);
        self.cache.release(index);
        match self.pending {
            Some((target, query)) if target == index => self.wait_for(target, query),
            _ => false,
        }
    }

    /// Decodes the file of the image shown again if that is out of date,
    /// unless another one is waited for.
    pub(super) fn reload_current(&mut self) -> bool {
        if !self.outdated || self.paused || self.pending.is_some() || !self.listed(self.current) {
            return false;
        }
        let at = self.position_of(self.current);
        let query = Query {
            start: at,
            forward: self.forward,
            lo: at,
            end: at + 1,
            unasked: false,
        };
        self.wait_for(self.current, query)
    }

    /// Goes back to the image shown before this one.
    pub fn alternate(&mut self) -> bool {
        let previous = self.previous.filter(|&id| self.listed(id));
        match previous.and_then(|id| self.order.position_of(id as u64)) {
            Some(at) => self.navigate(Nav::At(at)),
            None => false,
        }
    }
}
