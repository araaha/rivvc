//! Renames files to match the order.
//!
//! Files move in two phases, first all to temporary names and then all to
//! their numbers, so that names can be swapped. A journal in the directory
//! says where each file is, so that [`recover`] can undo an interrupted
//! rename. Nothing is ever replaced, and symlinks are renamed, not followed.
//!
//! A file is known by its inode, or on FAT and exFAT, where that does not
//! last, by its size and modification time; under its temporary name, which
//! nothing else uses, by its size alone.

use std::collections::{HashMap, HashSet};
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
    /// The name it has now, or the temporary name if something there may be
    /// it; `None` if nothing is at the expected ones.
    pub now: Option<OsString>,
    /// On FAT, another name that looks like the same file, as a power cut can
    /// leave behind.
    pub also: Option<OsString>,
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
    /// [`rename`] failed and undid what it could: `files` are no longer there
    /// under any name of the rename, and `moved` (from the original to the
    /// present name) could not have theirs back as someone else took them.
    /// Nothing is left to recover.
    Missing {
        cause: io::Error,
        files: Vec<OsString>,
        moved: Vec<Rename>,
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
            Error::Missing {
                cause,
                files,
                moved,
            } => {
                write!(f, "rename failed: {cause}")?;
                for r in moved {
                    write!(f, "; {:?} is now {:?}", r.from, r.to)?;
                }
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
                    if let Some(also) = &s.also {
                        write!(f, " and {also:?} looks the same")?;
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
    /// As `RolledBack`, except that `moved` (from the original to the present
    /// name) could not have their names back, which others have taken, and
    /// that `missing` are gone as above.
    Moved {
        moved: Vec<Rename>,
        missing: Vec<OsString>,
    },
    /// The rename had finished; these are its changes, and the original names
    /// of the files that have since been deleted, replaced or renamed.
    Completed(Vec<Rename>, Vec<OsString>),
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
            Ok(u) if u.missing.is_empty() && u.moved.is_empty() => Err(Error::Io(cause)),
            Ok(u) => Err(Error::Missing {
                cause,
                files: u.missing,
                moved: u.moved,
            }),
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
    if dir.unstable_inodes() {
        shift_mtimes(&dir, &mut journal.entries)?;
    }
    // All in phase 2 and nothing hidden: the rename had finished, and whatever
    // is not at its target has been changed since.
    let done = journal.entries.iter().all(|e| e.phase == Phase::Two) && !any_temp(&dir, &journal)?;
    let result = if done {
        let claimed = claimed(&dir, &journal.entries)?;
        let (mut renamed, mut missing) = (Vec::new(), Vec::new());
        for (e, r) in journal.entries.iter().zip(mapping(&journal)) {
            match locate(&dir, e, &claimed)? {
                Place::Away => renamed.push(r),
                _ => missing.push(r.from),
            }
        }
        discard(&dir, &journal, !missing.is_empty())?;
        let _ = dir.sync();
        Recovery::Completed(renamed, missing)
    } else {
        let Undone { missing, moved } = roll_back(&dir, &mut journal)
            .map_err(|(files, cause)| Error::Incomplete { cause, files })?;
        if !moved.is_empty() {
            Recovery::Moved { moved, missing }
        } else if !missing.is_empty() {
            Recovery::Missing(missing)
        } else {
            Recovery::RolledBack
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

/// Whether `name` holds the file of `e`.
fn holds(dir: &Dir, name: &OsStr, e: &Entry) -> io::Result<bool> {
    let is_it = |s: Stat| {
        !s.is_dir()
            && if !dir.unstable_inodes() {
                s.ino == e.ino
            } else if name == e.temp {
                s.size == e.size || s.ino == e.ino
            } else {
                s.size == e.size && s.mtime_ns == e.mtime_ns
            }
    };
    Ok(dir.stat(name)?.is_some_and(is_it))
}

/// Moves the file of `e`, and no other, to a free name.
fn move_file(dir: &Dir, e: &Entry, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let changed = || io::Error::other(format!("{from:?} was changed by someone else"));
    if !holds(dir, from, e)? {
        return Err(changed());
    }
    let before = dir.stat(from)?.ok_or_else(changed)?;
    dir.rename_noreplace(from, to)?;
    let same = |s: Stat| {
        if dir.unstable_inodes() {
            s.size == before.size && s.mtime_ns == before.mtime_ns
        } else {
            s.ino == before.ino
        }
    };
    if !dir.stat(to)?.is_some_and(same) {
        // Replaced just before the rename: give it its name back.
        dir.rename_noreplace(to, from)?;
        return Err(changed());
    }
    Ok(())
}

/// FAT stores local time, so another time zone or daylight saving at the next
/// mount shifts every modification time alike. Finds that shift, a multiple of
/// a quarter hour, and applies it to the entries, in memory only.
fn shift_mtimes(dir: &Dir, entries: &mut [Entry]) -> io::Result<()> {
    const QUARTER: i64 = 15 * 60 * 1_000_000_000;
    const MOST: u64 = 26 * 4 * QUARTER as u64;
    // Per shift, how many files show it under temporary names and under any.
    let mut votes: HashMap<i64, (usize, usize)> = HashMap::new();
    for e in entries.iter() {
        let mut found: HashMap<i64, bool> = HashMap::new();
        for name in [&e.temp, &e.from, &e.to] {
            let Some(s) = dir.stat(name)? else { continue };
            let shift = s.mtime_ns.wrapping_sub(e.mtime_ns);
            if !s.is_dir()
                && s.size == e.size
                && shift % QUARTER == 0
                && shift.unsigned_abs() <= MOST
            {
                *found.entry(shift).or_default() |= name == &e.temp;
            }
        }
        for (shift, at_temp) in found {
            let v = votes.entry(shift).or_default();
            v.0 += usize::from(at_temp);
            v.1 += 1;
        }
    }
    let best = votes.into_iter().max_by_key(|&(shift, v)| {
        (
            v,
            shift == 0,
            std::cmp::Reverse(shift.unsigned_abs()),
            shift,
        )
    });
    if let Some((shift, _)) = best {
        for e in entries {
            e.mtime_ns = e.mtime_ns.wrapping_add(shift);
        }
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
    if holds(dir, &e.temp, e)? {
        return Ok(Place::Temp);
    }
    let away = match e.phase {
        Phase::One => &e.from,
        Phase::Two if claimed.contains(&e.to.as_bytes().to_ascii_lowercase()) => {
            return Ok(Place::Missing);
        }
        Phase::Two => &e.to,
    };
    Ok(if holds(dir, away, e)? {
        Place::Away
    } else {
        Place::Missing
    })
}

type Failure = (Vec<Stuck>, Option<io::Error>);

/// Where the files are that do not have their original names, `moved` being
/// known.
fn displaced(dir: &Dir, journal: &Journal, moved: &[Rename]) -> Vec<Stuck> {
    // Only for the report: on error, go by the names alone.
    let claimed = claimed(dir, &journal.entries).unwrap_or_default();
    let mut out = Vec::new();
    for e in &journal.entries {
        let mut also = None;
        let now = if let Some(r) = moved.iter().find(|r| r.from == e.from) {
            Some(&r.to)
        } else {
            match locate(dir, e, &claimed) {
                Ok(Place::Away) if e.phase == Phase::One => continue,
                Ok(Place::Away) => Some(&e.to),
                Ok(Place::Temp) => {
                    if dir.unstable_inodes() {
                        also = [&e.from, &e.to]
                            .into_iter()
                            .find(|name| holds(dir, name, e).unwrap_or(false));
                    }
                    Some(&e.temp)
                }
                // Something is there, though it does not look like the file.
                Ok(Place::Missing) | Err(_) => {
                    matches!(dir.stat(&e.temp), Ok(Some(_))).then_some(&e.temp)
                }
            }
        };
        out.push(Stuck {
            original: e.from.clone(),
            now: now.cloned(),
            also: also.cloned(),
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

/// The `n`th other visible name for the file that was `from`.
fn other_name(from: &OsStr, n: u32, name_max: usize) -> OsString {
    let mut ext = journal::extension(from);
    let stem = &from.as_bytes()[..from.len() - ext.len()];
    let stem = &stem[stem.iter().position(|&c| c != b'.').unwrap_or(stem.len())..];
    let number = format!("-{n}");
    if number.len() + ext.len() > name_max {
        ext = b"";
    }
    let mut len = stem.len().min(name_max - number.len() - ext.len());
    // Do not cut a UTF-8 character apart, which FAT would refuse.
    while len > 0 && len < stem.len() && stem[len] & 0xc0 == 0x80 {
        len -= 1;
    }
    OsString::from_vec([&stem[..len], number.as_bytes(), ext].concat())
}

/// Takes a file whose original name is taken out of hiding: to its target
/// name, or else to another one. Returns the name.
fn move_aside(dir: &Dir, e: &Entry) -> io::Result<OsString> {
    let name_max = dir.name_max();
    let others = (1..1000).map(|n| other_name(&e.from, n, name_max));
    for name in std::iter::once(e.to.clone()).chain(others) {
        match move_file(dir, e, &e.temp, &name) {
            Ok(()) => return Ok(name),
            Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

/// Ends the use of the journal. If files were not found where they cannot be
/// told apart for certain, it is kept under another name, which blocks nothing.
fn discard(dir: &Dir, journal: &Journal, lost: bool) -> io::Result<()> {
    if lost && dir.unstable_inodes() {
        journal.retire(dir)
    } else {
        journal.remove(dir)
    }
}

/// What a rollback could not undo but need not be tried again.
struct Undone {
    /// Original names of the files that are gone.
    missing: Vec<OsString>,
    /// Files that are under other names than their original ones.
    moved: Vec<Rename>,
}

/// Gives every file it can its original name back, or another visible one if
/// that is taken, and removes the journal if nothing that still exists is left
/// under a temporary name.
fn roll_back(dir: &Dir, journal: &mut Journal) -> Result<Undone, Failure> {
    let mut cause = None;
    let mut missing = Vec::new();
    let mut moved = Vec::new();
    // Set by errors after which another try may do better.
    let mut retry = false;
    journal.forget_unwritten();
    let claimed = match claimed(dir, &journal.entries) {
        Ok(claimed) => claimed,
        Err(e) => return Err((displaced(dir, journal, &moved), Some(e))),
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
            Err(e) => {
                retry |= e.raw_os_error() != Some(libc::EEXIST);
                cause = Some(e);
            }
        }
    }
    if journal.behind() {
        // Phase 1 must be on disk before anything goes back to its source.
        if let Err(e) = dir.sync().and_then(|()| journal.update(dir)) {
            return Err((displaced(dir, journal, &moved), Some(e)));
        }
    }

    let mut blocked = Vec::new();
    for e in journal.entries.iter().filter(|e| e.phase == Phase::One) {
        let back = locate(dir, e, &claimed).and_then(|place| match place {
            Place::Temp => move_file(dir, e, &e.temp, &e.from).map(|()| true),
            Place::Away => Ok(true),
            Place::Missing => Ok(false),
        });
        match back {
            Ok(true) => {}
            Ok(false) => missing.push(e.from.clone()),
            Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {
                // Without inodes the file may be under both names: leave that.
                if dir.unstable_inodes() && holds(dir, &e.from, e).unwrap_or(true) {
                    cause = Some(err);
                } else {
                    blocked.push((e, err));
                }
            }
            Err(e) => {
                retry = true;
                cause = Some(e);
            }
        }
    }
    // Only now is every name that another file goes back to taken again.
    for (e, err) in blocked {
        if retry {
            cause = Some(err);
            continue;
        }
        match move_aside(dir, e) {
            Ok(to) => moved.push(Rename {
                from: e.from.clone(),
                to,
            }),
            Err(e) => {
                retry = true;
                cause = Some(e);
            }
        }
    }

    let finished = dir.sync().and_then(|()| {
        // A file that is not found is gone for good only if nothing is left
        // under a temporary name, where it would stay hidden.
        if cause.is_some() || (!missing.is_empty() && any_temp(dir, journal)?) {
            return Ok(false);
        }
        discard(dir, journal, !missing.is_empty())?;
        let _ = dir.sync();
        Ok(true)
    });
    match finished {
        Ok(true) => Ok(Undone { missing, moved }),
        Ok(false) => Err((displaced(dir, journal, &moved), cause)),
        Err(e) => Err((displaced(dir, journal, &moved), Some(e))),
    }
}

#[cfg(test)]
mod tests;
