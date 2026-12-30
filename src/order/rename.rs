//! Renames files to match the order.
//!
//! Files move in two phases, first all to temporary names and then all to
//! their numbers, so that names can be swapped. A journal in the directory
//! says where each file is, so that [`recover`] can undo an interrupted
//! rename. Nothing is ever replaced, and symlinks are renamed, not followed.
//!
//! A file is known by its inode, or on FAT and exFAT, where that does not
//! last, by its size and modification time.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use super::dir::{Dir, Stat};
use super::journal::{self, Entry, Journal, Phase, ReadError};

/// One file that gets or got another name.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Rename {
    pub from: OsString,
    pub to: OsString,
}

/// A file that could not be put back.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Stuck {
    pub original: OsString,
    /// The name it has now; `None` if it is at none of the expected ones.
    pub now: Option<OsString>,
}

#[derive(Debug)]
pub enum Error {
    /// This name cannot be renamed; nothing was moved.
    Invalid {
        name: OsString,
        reason: &'static str,
    },
    /// Another process is renaming here.
    Busy,
    /// An interrupted rename has to be recovered first.
    Pending,
    /// The journal cannot be trusted; nothing was moved.
    BadJournal(&'static str),
    /// A filesystem error. After [`rename`] every file has the name it had
    /// before; after [`recover`], call it again.
    Io(io::Error),
    /// [`rename`] failed and undid what it could: these files are no longer
    /// there under any name of the rename. No journal is left.
    Missing {
        cause: io::Error,
        files: Vec<OsString>,
    },
    /// Failed and could not undo everything. The journal stays, so that
    /// [`recover`] can try again.
    Incomplete {
        cause: Option<io::Error>,
        files: Vec<Stuck>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Invalid { name, reason } => write!(f, "{name:?}: {reason}"),
            Error::Busy => write!(f, "another rename is running in this folder"),
            Error::Pending => write!(f, "an interrupted rename has to be recovered first"),
            Error::BadJournal(why) => write!(f, "{}: {why}", journal::NAME),
            Error::Io(e) => write!(f, "rename failed: {e}"),
            Error::Missing { cause, files } => {
                write!(f, "rename failed: {cause}")?;
                for name in files {
                    write!(f, "; {name:?} was not found")?;
                }
                Ok(())
            }
            Error::Incomplete { cause, files } => {
                write!(f, "rename left unfinished, {} kept", journal::NAME)?;
                if let Some(e) = cause {
                    write!(f, " ({e})")?;
                }
                for s in files {
                    match &s.now {
                        Some(now) => write!(f, "; {:?} is now {now:?}", s.original)?,
                        None => write!(f, "; {:?} was not found", s.original)?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e)
            | Error::Missing { cause: e, .. }
            | Error::Incomplete { cause: Some(e), .. } => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// What [`recover`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    /// There was no interrupted rename.
    Clean,
    /// The files have their original names again.
    RolledBack,
    /// As `RolledBack`, except for these files: they were deleted, replaced or
    /// renamed by someone else. Nothing is left under a temporary name.
    Missing(Vec<OsString>),
    /// The rename had finished; these are its changes.
    Completed(Vec<Rename>),
}

/// The changes [`rename`] would make, after all its checks.
pub fn plan(dir: &Path, names: &[OsString]) -> Result<Vec<Rename>, Error> {
    let dir = open(dir)?;
    let planned = validate(&dir, names)?;
    Ok(planned.into_iter().map(|(r, _)| r).collect())
}

/// Renames `names`, files of `dir` in the wanted order, to `001.ext`,
/// `002.ext` and so on. Returns the names that changed.
pub fn rename(dir: &Path, names: &[OsString]) -> Result<Vec<Rename>, Error> {
    let dir = open(dir)?;
    let planned = validate(&dir, names)?;
    if planned.is_empty() {
        return Ok(Vec::new());
    }
    let nonce = nonce();
    let mut entries = Vec::with_capacity(planned.len());
    for (index, (r, stat)) in planned.into_iter().enumerate() {
        let temp = journal::temp_name(nonce, index);
        if dir.stat(&temp)?.is_some() {
            return Err(invalid(&temp, "temporary name already exists"));
        }
        entries.push(Entry {
            phase: Phase::One,
            ino: stat.ino,
            size: stat.size,
            mtime_ns: stat.mtime_ns,
            from: r.from,
            temp,
            to: r.to,
        });
    }
    let mut journal = Journal::create(&dir, entries)?;
    match forward(&dir, &mut journal) {
        Ok(()) => Ok(mapping(&journal)),
        Err(cause) => match roll_back(&dir, &mut journal) {
            Ok(files) if files.is_empty() => Err(Error::Io(cause)),
            Ok(files) => Err(Error::Missing { cause, files }),
            Err((files, second)) => Err(Error::Incomplete {
                cause: Some(second.unwrap_or(cause)),
                files,
            }),
        },
    }
}

/// Finishes or undoes a rename of `dir` that was interrupted. Call it before
/// listing a folder; it may be interrupted itself and called again.
pub fn recover(dir: &Path) -> Result<Recovery, Error> {
    let dir = open(dir)?;
    let mut journal = match Journal::read(&dir) {
        Ok(Some(journal)) => journal,
        Ok(None) => {
            // Litter only: failing to remove it must not fail the caller.
            let _ = journal::clean_new(&dir);
            return Ok(Recovery::Clean);
        }
        Err(ReadError::Io(e)) => return Err(e.into()),
        Err(ReadError::Bad(why)) => return Err(Error::BadJournal(why)),
    };
    // What we act on must not be lost again by a power cut.
    dir.sync()?;
    let claimed = claimed(&dir, &journal.entries)?;
    let mut done = true;
    for e in &journal.entries {
        done = done && e.phase == Phase::Two && locate(&dir, e, &claimed)? == Place::Away;
    }
    let result = if done {
        journal.remove(&dir)?;
        let _ = dir.sync();
        Recovery::Completed(mapping(&journal))
    } else {
        let missing = roll_back(&dir, &mut journal)
            .map_err(|(files, cause)| Error::Incomplete { cause, files })?;
        if missing.is_empty() {
            Recovery::RolledBack
        } else {
            Recovery::Missing(missing)
        }
    };
    let _ = journal::clean_new(&dir);
    Ok(result)
}

fn open(path: &Path) -> Result<Dir, Error> {
    let dir = Dir::open(path)?;
    if !dir.lock()? {
        return Err(Error::Busy);
    }
    Ok(dir)
}

fn invalid(name: &OsStr, reason: &'static str) -> Error {
    Error::Invalid {
        name: name.to_os_string(),
        reason,
    }
}

/// The changes with what identifies each source, or why they cannot be made.
fn validate(dir: &Dir, names: &[OsString]) -> Result<Vec<(Rename, Stat)>, Error> {
    if dir.stat(journal::NAME.as_ref())?.is_some() {
        return Err(Error::Pending);
    }
    if names.len() > journal::MAX_FILES {
        return Err(invalid(&names[0], "too many files"));
    }
    let mut seen = HashSet::new();
    for name in names {
        if let Some(reason) = journal::bad_name(name) {
            return Err(invalid(name, reason));
        }
        if !seen.insert(name) {
            return Err(invalid(name, "listed twice"));
        }
    }
    let width = names.len().to_string().len().max(3);
    let name_max = dir.name_max();
    let mut planned = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let mut to = format!("{:0width$}", i + 1).into_bytes();
        to.extend_from_slice(journal::extension(name));
        if to.len() > name_max {
            return Err(invalid(name, "the new name would be too long"));
        }
        let Some(stat) = dir.stat(name)? else {
            return Err(invalid(name, "no such file"));
        };
        if stat.is_dir() {
            return Err(invalid(name, "is a directory"));
        }
        if name.as_bytes() != to {
            let rename = Rename {
                from: name.clone(),
                to: OsString::from_vec(to),
            };
            planned.push((rename, stat));
        }
    }
    let moving: HashSet<&OsStr> = planned.iter().map(|(r, _)| r.from.as_os_str()).collect();
    for (r, _) in &planned {
        if !moving.contains(r.to.as_os_str()) && dir.stat(&r.to)?.is_some() {
            return Err(invalid(&r.to, "already exists and would be overwritten"));
        }
    }
    Ok(planned)
}

/// Makes temporary names differ between runs.
fn nonce() -> u64 {
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    time ^ u64::from(std::process::id()).rotate_left(48)
}

fn mapping(journal: &Journal) -> Vec<Rename> {
    let rename = |e: &Entry| Rename {
        from: e.from.clone(),
        to: e.to.clone(),
    };
    journal.entries.iter().map(rename).collect()
}

fn forward(dir: &Dir, journal: &mut Journal) -> io::Result<()> {
    for e in &journal.entries {
        move_file(dir, e, &e.from, &e.temp)?;
    }
    dir.sync()?;
    for e in &mut journal.entries {
        e.phase = Phase::Two;
    }
    journal.update(dir)?;
    for e in &journal.entries {
        move_file(dir, e, &e.temp, &e.to)?;
    }
    dir.sync()?;
    journal.remove(dir)?;
    // Too late to undo: the journal is gone.
    let _ = dir.sync();
    Ok(())
}

/// Whether `stat` is of the file of `e`.
fn is_file_of(dir: &Dir, stat: Stat, e: &Entry) -> bool {
    !stat.is_dir()
        && if dir.unstable_inodes() {
            stat.size == e.size && stat.mtime_ns == e.mtime_ns
        } else {
            stat.ino == e.ino
        }
}

/// Moves the file of `e`, and no other, to a free name.
fn move_file(dir: &Dir, e: &Entry, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let is_it =
        |name| -> io::Result<bool> { Ok(dir.stat(name)?.is_some_and(|s| is_file_of(dir, s, e))) };
    let changed = || io::Error::other(format!("{from:?} was changed by someone else"));
    if !is_it(from)? {
        return Err(changed());
    }
    dir.rename_noreplace(from, to)?;
    if !is_it(to)? {
        // Replaced just before the rename: give it its name back.
        dir.rename_noreplace(to, from)?;
        return Err(changed());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Temp,
    /// The source name in phase 1, the target name in phase 2.
    Away,
    Missing,
}

/// Names, lowercased as FAT ignores case, where a phase 1 file that has left
/// its temporary name may be. Without inodes, a phase 2 file cannot be told
/// from it there. Empty where inodes can be trusted.
fn claimed(dir: &Dir, entries: &[Entry]) -> io::Result<HashSet<Vec<u8>>> {
    let mut out = HashSet::new();
    if dir.unstable_inodes() {
        for e in entries.iter().filter(|e| e.phase == Phase::One) {
            if dir.stat(&e.temp)?.is_none() {
                out.insert(e.from.as_bytes().to_ascii_lowercase());
            }
        }
    }
    Ok(out)
}

fn locate(dir: &Dir, e: &Entry, claimed: &HashSet<Vec<u8>>) -> io::Result<Place> {
    let is_it =
        |name| -> io::Result<bool> { Ok(dir.stat(name)?.is_some_and(|s| is_file_of(dir, s, e))) };
    if is_it(&e.temp)? {
        return Ok(Place::Temp);
    }
    let away = match e.phase {
        Phase::One => &e.from,
        Phase::Two if claimed.contains(&e.to.as_bytes().to_ascii_lowercase()) => {
            return Ok(Place::Missing);
        }
        Phase::Two => &e.to,
    };
    Ok(if is_it(away)? {
        Place::Away
    } else {
        Place::Missing
    })
}

type Failure = (Vec<Stuck>, Option<io::Error>);

/// Where the files are that do not have their original names.
fn displaced(dir: &Dir, journal: &Journal) -> Vec<Stuck> {
    // Only for the report: on error, go by the names alone.
    let claimed = claimed(dir, &journal.entries).unwrap_or_default();
    let mut out = Vec::new();
    for e in &journal.entries {
        let now = match locate(dir, e, &claimed) {
            Ok(Place::Away) if e.phase == Phase::One => continue,
            Ok(Place::Away) => Some(&e.to),
            Ok(Place::Temp) => Some(&e.temp),
            Ok(Place::Missing) | Err(_) => None,
        };
        out.push(Stuck {
            original: e.from.clone(),
            now: now.cloned(),
        });
    }
    out
}

/// Whether anything has one of the temporary names of the journal.
fn any_temp(dir: &Dir, journal: &Journal) -> io::Result<bool> {
    for e in &journal.entries {
        if dir.stat(&e.temp)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Gives every file it can its original name back and removes the journal if
/// that is all of them, or all that still exist: it returns the original names
/// of those that are gone.
fn roll_back(dir: &Dir, journal: &mut Journal) -> Result<Vec<OsString>, Failure> {
    let mut cause = None;
    let mut missing = Vec::new();
    journal.forget_unwritten();
    let claimed = match claimed(dir, &journal.entries) {
        Ok(claimed) => claimed,
        Err(e) => return Err((displaced(dir, journal), Some(e))),
    };

    // Phase 2 files leave their targets first: a target may be the source of
    // another file.
    for i in 0..journal.entries.len() {
        let e = &journal.entries[i];
        if e.phase != Phase::Two {
            continue;
        }
        let back = locate(dir, e, &claimed).and_then(|place| match place {
            Place::Temp => Ok(true),
            Place::Away => move_file(dir, e, &e.to, &e.temp).map(|()| true),
            Place::Missing => Ok(false),
        });
        match back {
            Ok(true) => journal.entries[i].phase = Phase::One,
            Ok(false) => missing.push(e.from.clone()),
            Err(e) => cause = Some(e),
        }
    }
    if journal.behind() {
        // Phase 1 must be on disk before anything goes back to its source.
        if let Err(e) = dir.sync().and_then(|()| journal.update(dir)) {
            return Err((displaced(dir, journal), Some(e)));
        }
    }

    for e in journal.entries.iter().filter(|e| e.phase == Phase::One) {
        let back = locate(dir, e, &claimed).and_then(|place| match place {
            Place::Temp => move_file(dir, e, &e.temp, &e.from).map(|()| true),
            Place::Away => Ok(true),
            Place::Missing => Ok(false),
        });
        match back {
            Ok(true) => {}
            Ok(false) => missing.push(e.from.clone()),
            Err(e) => cause = Some(e),
        }
    }

    let finished = dir.sync().and_then(|()| {
        // A file that is not found is gone for good only if nothing is left
        // under a temporary name, where it would stay hidden.
        if cause.is_some() || (!missing.is_empty() && any_temp(dir, journal)?) {
            return Ok(false);
        }
        journal.remove(dir)?;
        let _ = dir.sync();
        Ok(true)
    });
    match finished {
        Ok(true) => Ok(missing),
        Ok(false) => Err((displaced(dir, journal), cause)),
        Err(e) => Err((displaced(dir, journal), Some(e))),
    }
}

#[cfg(test)]
mod tests;
