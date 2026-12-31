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

use super::dir::{self, Dir, Stat};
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
    /// Failed and could not undo everything. If `journal_kept`, [`recover`]
    /// can try again; else someone else removed or replaced the journal.
    Incomplete {
        cause: Option<io::Error>,
        files: Vec<Stuck>,
        journal_kept: bool,
    },
    /// [`recover`] failed with `cause`, and these files are under temporary
    /// names, where they are hidden.
    Stranded {
        cause: Box<Error>,
        files: Vec<OsString>,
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
            Error::Incomplete {
                cause,
                files,
                journal_kept,
            } => {
                let fate = if *journal_kept { "kept" } else { "is gone" };
                write!(f, "rename left unfinished, {} {fate}", journal::NAME)?;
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
            Error::Stranded { cause, files } => {
                write!(f, "{cause}; hidden:")?;
                for name in files {
                    write!(f, " {name:?}")?;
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
            Error::Stranded { cause, .. } => Some(cause.as_ref()),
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
    /// The files have their original names again; these are the changes of
    /// the rename that was undone.
    RolledBack(Vec<Rename>),
    /// There is no journal, yet these files are under temporary names.
    Stranded(Vec<OsString>),
    /// As `RolledBack`, except for these files: they were deleted, replaced or
    /// renamed by someone else. Nothing is left under a temporary name.
    Missing(Vec<OsString>),
    /// As `RolledBack`, except that `moved` (from the original to the present
    /// name) could not have their names back, which others have taken, and
    /// that `missing` are gone as above. On FAT a name in `moved` may be only
    /// that of a file that looks the same; the journal is then kept as a backup.
    Moved {
        moved: Vec<Rename>,
        missing: Vec<OsString>,
    },
    /// The rename had finished; these are its changes, and the original names
    /// of the files that have since been deleted, replaced or renamed. A file
    /// that is back under its original name is in neither list.
    Completed(Vec<Rename>, Vec<OsString>),
}

impl Recovery {
    /// For the user; `None` if there is nothing to say.
    pub fn message(&self) -> Option<String> {
        let list = |names: &[OsString]| {
            let names: Vec<String> = names.iter().map(|n| format!("{n:?}")).collect();
            names.join(", ")
        };
        let text = match self {
            Self::Clean => return None,
            Self::RolledBack(_) => "an interrupted rename was undone".into(),
            Self::Stranded(names) => {
                format!("left hidden by an interrupted rename: {}", list(names))
            }
            Self::Missing(names) => {
                format!(
                    "an interrupted rename was undone, but not found: {}",
                    list(names)
                )
            }
            Self::Moved { moved, missing } => {
                let mut text = "an interrupted rename was undone, except:".to_owned();
                for r in moved {
                    text += &format!(" {:?} is now {:?};", r.from, r.to);
                }
                if !missing.is_empty() {
                    text += &format!(" not found: {}", list(missing));
                }
                text.trim_end_matches(';').to_owned()
            }
            Self::Completed(_, missing) if missing.is_empty() => {
                "the last rename had finished".into()
            }
            Self::Completed(_, missing) => {
                format!("the last rename had finished; not found: {}", list(missing))
            }
        };
        Some(text)
    }
}

/// A name that only a rename uses, so that there may be something to recover.
pub fn is_trace(name: &OsStr) -> bool {
    name == journal::NAME || journal::temp_index(name).is_some()
}

/// Why renaming in `dir` is riskier than usual, if it is: the drive may go
/// away while files have temporary names.
pub fn caution(dir: &Path) -> Option<&'static str> {
    dir::caution(dir)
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
            // Without a journal and with nothing elsewhere, it is all undone.
            Err(f) if f.all_undone() => Err(if f.missing.is_empty() {
                Error::Io(cause)
            } else {
                Error::Missing {
                    cause,
                    files: f.missing,
                    moved: Vec::new(),
                }
            }),
            Err(f) => Err(Error::Incomplete {
                cause: Some(f.cause.unwrap_or(cause)),
                files: f.files,
                journal_kept: f.journal_kept,
            }),
        },
    }
}

/// Finishes or undoes a rename of `dir` that was interrupted. Call it before
/// listing a folder; it may be interrupted itself and called again.
pub fn recover(dir: &Path) -> Result<Recovery, Error> {
    recover_journal(dir).map_err(|cause| match cause {
        Error::BadJournal(_) | Error::Io(_) => match dir::list(dir).map(temporaries) {
            Ok(files) if !files.is_empty() => Error::Stranded {
                cause: Box::new(cause),
                files,
            },
            _ => cause,
        },
        cause => cause,
    })
}

/// The names among `names` that are temporary ones, of any run.
fn temporaries(mut names: Vec<OsString>) -> Vec<OsString> {
    names.retain(|n| journal::temp_index(n).is_some());
    names.sort();
    names
}

fn recover_journal(dir: &Path) -> Result<Recovery, Error> {
    let dir = open(dir)?;
    let mut journal = match Journal::read(&dir) {
        Ok(Some(journal)) => journal,
        Ok(None) => {
            // Litter only: failing to remove it must not fail the caller.
            let _ = journal::clean_new(&dir);
            let hidden = temporaries(dir.names()?);
            return Ok(if hidden.is_empty() {
                Recovery::Clean
            } else {
                Recovery::Stranded(hidden)
            });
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
        let (mut renamed, mut rest) = (Vec::new(), Vec::new());
        for (e, r) in journal.entries.iter().zip(mapping(&journal)) {
            match locate(&dir, e, &claimed)? {
                Place::Away => renamed.push(r),
                _ => rest.push(e),
            }
        }
        // Without inodes, a renamed file may look like the one that had its
        // name.
        let taken: HashSet<Vec<u8>> = renamed
            .iter()
            .filter(|_| dir.unstable_inodes())
            .map(|r| r.to.as_bytes().to_ascii_lowercase())
            .collect();
        // A rollback that lost its journal for a while leaves it in phase 2.
        let (mut back, mut missing) = (false, Vec::new());
        for e in rest {
            if !taken.contains(&e.from.as_bytes().to_ascii_lowercase()) && holds(&dir, &e.from, e)?
            {
                back = true;
            } else {
                missing.push(e.from.clone());
            }
        }
        let undone = back && renamed.is_empty();
        discard(&dir, &journal, !missing.is_empty() || (back && !undone))?;
        let _ = dir.sync();
        match (undone, missing.is_empty()) {
            (true, true) => Recovery::RolledBack(mapping(&journal)),
            (true, false) => Recovery::Missing(missing),
            (false, _) => Recovery::Completed(renamed, missing),
        }
    } else {
        let Undone { missing, moved } = match roll_back(&dir, &mut journal) {
            Ok(undone) => undone,
            Err(f) if f.all_undone() => Undone {
                missing: f.missing,
                moved: Vec::new(),
            },
            Err(f) => {
                return Err(Error::Incomplete {
                    cause: f.cause,
                    files: f.files,
                    journal_kept: f.journal_kept,
                });
            }
        };
        if !moved.is_empty() {
            Recovery::Moved { moved, missing }
        } else if !missing.is_empty() {
            Recovery::Missing(missing)
        } else {
            Recovery::RolledBack(mapping(&journal))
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
    // All files are at their targets: if someone else has removed or replaced
    // the journal by now, that is no reason to undo anything.
    discard(dir, journal, false)?;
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
    move_noting(dir, e, from, to, &mut false)
}

/// [`move_file`], telling in `there` whether something has been left at `to`,
/// which an error alone does not say.
fn move_noting(dir: &Dir, e: &Entry, from: &OsStr, to: &OsStr, there: &mut bool) -> io::Result<()> {
    let changed = || io::Error::other(format!("{from:?} was changed by someone else"));
    if !holds(dir, from, e)? {
        return Err(changed());
    }
    let before = dir.stat(from)?.ok_or_else(changed)?;
    dir.rename_noreplace(from, to)?;
    *there = true;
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
        *there = false;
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

/// What a rollback could not undo and has to be tried again.
struct Failure {
    files: Vec<Stuck>,
    cause: Option<io::Error>,
    journal_kept: bool,
    /// The files found to be gone, if the rollback got that far.
    missing: Vec<OsString>,
}

impl Failure {
    /// The journal is gone but nothing is left to do: every file it could not
    /// account for is missing, not elsewhere.
    fn all_undone(&self) -> bool {
        !self.journal_kept
            && (self.files.iter()).all(|s| s.now.is_none() && self.missing.contains(&s.original))
    }
}

fn failure(dir: &Dir, journal: &Journal, moved: &[Rename], cause: Option<io::Error>) -> Failure {
    Failure {
        files: displaced(dir, journal, moved),
        cause,
        journal_kept: !journal.lost(dir),
        missing: Vec::new(),
    }
}

/// Where the files are that do not have their original names, `moved` being
/// known.
fn displaced(dir: &Dir, journal: &Journal, moved: &[Rename]) -> Vec<Stuck> {
    // Only for the report: on error, go by the names alone.
    let claimed = claimed(dir, &journal.entries).unwrap_or_default();
    let mut out = Vec::new();
    for e in &journal.entries {
        let mut also = None;
        let mut aside = None;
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
                // Something is, or may be, there, though it does not look like
                // the file.
                Ok(Place::Missing) | Err(_) if !matches!(dir.stat(&e.temp), Ok(None)) => {
                    Some(&e.temp)
                }
                Ok(Place::Missing) | Err(_) => {
                    if e.phase == Phase::One {
                        aside = find_aside(dir, journal, e).unwrap_or_default();
                    }
                    aside.as_ref()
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

/// The names [`move_aside`] may give the file of `e`, the preferred first.
fn aside_names(e: &Entry, name_max: usize) -> impl Iterator<Item = OsString> {
    let others = (1..1000).map(move |n| other_name(&e.from, n, name_max));
    std::iter::once(e.to.clone()).chain(others)
}

/// Where an earlier, interrupted recovery has moved aside the phase 1 file of
/// `e`, which is at neither its temporary nor its source name.
fn find_aside(dir: &Dir, journal: &Journal, e: &Entry) -> io::Result<Option<OsString>> {
    if dir.stat(&e.temp)?.is_some() {
        return Ok(None);
    }
    let present: HashSet<OsString> = dir.names()?.into_iter().collect();
    for name in aside_names(e, dir.name_max()) {
        if !present.contains(&name) {
            continue;
        }
        // The time too: an inode number may have been used again.
        let same = |s: Stat| {
            !s.is_dir()
                && s.size == e.size
                && s.mtime_ns == e.mtime_ns
                && (dir.unstable_inodes() || s.ino == e.ino)
        };
        if !dir.stat(&name)?.is_some_and(same) {
            continue;
        }
        // Without inodes it may be another file that has gone back there.
        let mut twin = false;
        if dir.unstable_inodes() {
            for o in &journal.entries {
                twin |= o.from != e.from
                    && o.from.as_bytes().eq_ignore_ascii_case(name.as_bytes())
                    && (o.size, o.mtime_ns) == (e.size, e.mtime_ns)
                    && dir.stat(&o.temp)?.is_none();
            }
        }
        if !twin {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// Takes a file whose original name is taken out of hiding: to its target
/// name, or else to another one, and adds that to `moved`.
fn move_aside(dir: &Dir, e: &Entry, moved: &mut Vec<Rename>) -> io::Result<()> {
    for name in aside_names(e, dir.name_max()) {
        let mut there = false;
        let result = move_noting(dir, e, &e.temp, &name, &mut there);
        if there {
            moved.push(Rename {
                from: e.from.clone(),
                to: name,
            });
        }
        match result {
            Err(err) if !there && err.raw_os_error() == Some(libc::EEXIST) => {}
            done => return done,
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

/// Ends the use of the journal. If files were not found, or only guessed at,
/// where they cannot be told apart for certain, it is kept under another name, which blocks nothing.
/// A journal that someone else has removed or replaced is left at that.
fn discard(dir: &Dir, journal: &Journal, files_unsure: bool) -> io::Result<()> {
    let done = if files_unsure && dir.unstable_inodes() {
        journal.retire(dir)
    } else {
        journal.remove(dir)
    };
    match done {
        Err(e) if !journal.lost(dir) => Err(e),
        _ => Ok(()),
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
/// under a temporary name. If someone else removes or replaces the journal,
/// finishes from memory, and leaves no file hidden that can be given a name.
fn roll_back(dir: &Dir, journal: &mut Journal) -> Result<Undone, Failure> {
    let mut cause = None;
    let mut missing = Vec::new();
    let mut moved = Vec::new();
    // A file was taken to be one moved aside earlier.
    let mut guessed = false;
    // Set by errors after which another try may do better.
    let mut retry = false;
    journal.forget_unwritten();
    let claimed = match claimed(dir, &journal.entries) {
        Ok(claimed) => claimed,
        Err(e) => return Err(failure(dir, journal, &moved, Some(e))),
    };
    // Do not hide files again while it is unknown whether that is recorded.
    if journal.entries.iter().any(|e| e.phase == Phase::Two)
        && let Err(e) = journal.check_ours(dir)
        && !journal.lost(dir)
    {
        return Err(failure(dir, journal, &moved, Some(e)));
    }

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
        if let Err(e) = dir.sync().and_then(|()| journal.update(dir))
            && !journal.lost(dir)
        {
            return Err(failure(dir, journal, &moved, Some(e)));
        }
    }

    let mut blocked = Vec::new();
    for e in journal.entries.iter().filter(|e| e.phase == Phase::One) {
        let back = locate(dir, e, &claimed).and_then(|place| match place {
            Place::Temp => move_file(dir, e, &e.temp, &e.from),
            Place::Away => Ok(()),
            Place::Missing => {
                match find_aside(dir, journal, e)? {
                    Some(to) => {
                        guessed = true;
                        moved.push(Rename {
                            from: e.from.clone(),
                            to,
                        });
                    }
                    None => missing.push(e.from.clone()),
                }
                Ok(())
            }
        });
        match back {
            Ok(()) => {}
            // Also if the name holds what looks like the file, as on FAT a
            // copy does: a spare one does no harm, a hidden one does.
            Err(err) if err.raw_os_error() == Some(libc::EEXIST) => blocked.push((e, err)),
            Err(e) => {
                retry = true;
                cause = Some(e);
            }
        }
    }
    // Only now is every name that another file goes back to taken again.
    for (e, err) in blocked {
        // Without a journal there is no other try.
        if retry && !journal.lost(dir) {
            cause = Some(err);
            continue;
        }
        if let Err(e) = move_aside(dir, e, &mut moved) {
            retry = true;
            cause = Some(e);
        }
    }

    let finished = dir.sync().and_then(|()| {
        // A file that is not found is gone for good only if nothing is left
        // under a temporary name, where it would stay hidden.
        let unsure = !missing.is_empty() || !moved.is_empty();
        if cause.is_some() || (unsure && any_temp(dir, journal)?) {
            return Ok(false);
        }
        discard(dir, journal, !missing.is_empty() || guessed)?;
        let _ = dir.sync();
        Ok(true)
    });
    match finished {
        Ok(true) => Ok(Undone { missing, moved }),
        Ok(false) => Err(Failure {
            missing,
            ..failure(dir, journal, &moved, cause)
        }),
        Err(e) => Err(Failure {
            missing,
            ..failure(dir, journal, &moved, Some(e))
        }),
    }
}

#[cfg(test)]
mod tests;
