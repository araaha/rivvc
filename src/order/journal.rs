//! The record of a running rename, kept in the directory being renamed.
//!
//! Layout, integers little endian: magic, `u32` count, then per file `u8`
//! phase, `u64` inode and the source, temporary and target names (each a `u16`
//! length and bytes); last a `u64` checksum of all of it.
//!
//! Phase 1: the file is at its temporary name, else at its source name.
//! Phase 2: the file is at its temporary name, else at its target name.
//!
//! A journal may come from anywhere (a downloaded folder), so reading it is
//! strict.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use super::dir::{Dir, step};

pub(super) const NAME: &str = ".rivvc-rename.journal";
const NEW_NAME: &str = ".rivvc-rename.journal.tmp";
const MAGIC: &[u8] = b"rivvc-rename 1\n";
const TEMP_PREFIX: &str = ".rivvc-tmp-";
/// Names starting with this are ours and are never renamed.
const RESERVED: &[u8] = b".rivvc-";
pub(super) const MAX_FILES: usize = 100_000;
const MAX_BYTES: u64 = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Phase {
    One = 1,
    Two = 2,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Entry {
    pub phase: Phase,
    pub ino: u64,
    pub from: OsString,
    pub temp: OsString,
    pub to: OsString,
}

pub(super) struct Journal {
    pub entries: Vec<Entry>,
    /// Inode of the journal file, so that only our own is replaced or removed.
    file: u64,
}

pub(super) enum ReadError {
    Io(io::Error),
    Bad(&'static str),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        ReadError::Io(e)
    }
}

/// Why `name` cannot be renamed or be renamed to.
pub(super) fn bad_name(name: &OsStr) -> Option<&'static str> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." {
        Some("not a file name")
    } else if b.contains(&b'/') || b.contains(&0) {
        Some("contains a slash or NUL")
    } else if b.starts_with(RESERVED) {
        Some("reserved for rivvc")
    } else {
        None
    }
}

/// From the last dot on; a leading dot alone does not start an extension.
pub(super) fn extension(name: &OsStr) -> &[u8] {
    let b = name.as_bytes();
    match b.iter().rposition(|&c| c == b'.') {
        Some(dot) if dot > 0 => &b[dot..],
        _ => b"",
    }
}

pub(super) fn temp_name(nonce: u64, index: usize) -> OsString {
    format!("{TEMP_PREFIX}{nonce:016x}-{index}").into()
}

fn is_temp(name: &OsStr, index: usize) -> bool {
    let Some(rest) = name.as_bytes().strip_prefix(TEMP_PREFIX.as_bytes()) else {
        return false;
    };
    rest.len() > 17
        && rest[..16]
            .iter()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        && rest[16] == b'-'
        && rest[17..] == *index.to_string().as_bytes()
}

/// A number of three or more digits with the extension of `from`.
fn is_target(to: &OsStr, from: &OsStr) -> bool {
    to.as_bytes()
        .strip_suffix(extension(from))
        .is_some_and(|n| n.len() >= 3 && n.iter().all(u8::is_ascii_digit))
}

pub(super) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend((entries.len() as u32).to_le_bytes());
    for e in entries {
        out.push(e.phase as u8);
        out.extend(e.ino.to_le_bytes());
        for name in [&e.from, &e.temp, &e.to] {
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(name.as_bytes());
        }
    }
    out.extend(fnv1a(&out).to_le_bytes());
    out
}

/// Takes `n` bytes off the front.
pub(super) fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = input.split_at_checked(n)?;
    *input = tail;
    Some(head)
}

pub(super) fn take_array<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
    take(input, N)?.try_into().ok()
}

fn decode_entry(input: &mut &[u8]) -> Option<Entry> {
    let phase = match take_array::<1>(input)? {
        [1] => Phase::One,
        [2] => Phase::Two,
        _ => return None,
    };
    let ino = u64::from_le_bytes(take_array(input)?);
    let mut name = || {
        let len = u16::from_le_bytes(take_array(input)?);
        Some(OsString::from_vec(take(input, len.into())?.to_vec()))
    };
    Some(Entry {
        phase,
        ino,
        from: name()?,
        temp: name()?,
        to: name()?,
    })
}

fn decode(bytes: &[u8]) -> Result<Vec<Entry>, &'static str> {
    let (body, sum) = bytes
        .split_last_chunk::<8>()
        .ok_or("the journal is truncated")?;
    let mut input = body
        .strip_prefix(MAGIC)
        .ok_or("not a journal of this version")?;
    if u64::from_le_bytes(*sum) != fnv1a(body) {
        return Err("the journal is truncated or corrupt");
    }
    let count = take_array(&mut input).ok_or("the journal is truncated")?;
    let count = u32::from_le_bytes(count) as usize;
    if count == 0 || count > MAX_FILES {
        return Err("impossible file count in the journal");
    }
    let mut entries = Vec::new();
    for index in 0..count {
        let e = decode_entry(&mut input).ok_or("malformed journal entry")?;
        if bad_name(&e.from).is_some()
            || bad_name(&e.to).is_some()
            || !is_temp(&e.temp, index)
            || !is_target(&e.to, &e.from)
            || e.from == e.to
        {
            return Err("the journal names files it must not");
        }
        entries.push(e);
    }
    if !input.is_empty() {
        return Err("trailing data in the journal");
    }
    let mut from = HashSet::new();
    let mut to = HashSet::new();
    if !entries
        .iter()
        .all(|e| from.insert(&e.from) && to.insert(&e.to))
    {
        return Err("the journal names a file twice");
    }
    Ok(entries)
}

/// Removes half-written journals of earlier runs and returns a free name for a
/// new one. Anything that does not look like our own is left alone.
pub(super) fn clean_new(dir: &Dir) -> io::Result<OsString> {
    let mut free = None;
    for i in 0..10 {
        let mut name = OsString::from(NEW_NAME);
        if i > 0 {
            name.push(i.to_string());
        }
        let ours = match dir.stat(&name)? {
            None => true,
            Some(s) if s.is_file() => {
                let mut head = Vec::new();
                dir.open_read(&name)?
                    .take(MAGIC.len() as u64)
                    .read_to_end(&mut head)?;
                let ours = MAGIC.starts_with(&head);
                if ours {
                    dir.unlink(&name)?;
                }
                ours
            }
            Some(_) => false,
        };
        if ours && free.is_none() {
            free = Some(name);
        }
    }
    free.ok_or_else(|| io::Error::other("the journal's temporary names are all taken"))
}

/// Writes `entries` to a new file and returns its name and inode.
fn write_new(dir: &Dir, entries: &[Entry]) -> io::Result<(OsString, u64)> {
    let name = clean_new(dir)?;
    let bytes = encode(entries);
    let written = (|| {
        let mut file = dir.create_new(&name)?;
        // In two halves so that tests can stop with a partial file.
        let (head, tail) = bytes.split_at(bytes.len() / 2);
        for half in [head, tail] {
            step()?;
            file.write_all(half)?;
        }
        step()?;
        file.sync_all()?;
        let stat = dir.stat(&name)?;
        stat.map(|s| s.ino)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    })();
    match written {
        Ok(ino) => Ok((name, ino)),
        Err(e) => {
            let _ = dir.unlink(&name);
            Err(e)
        }
    }
}

impl Journal {
    /// Puts a new journal in place and makes it durable. On failure there is
    /// none, as far as the filesystem lets us.
    pub fn create(dir: &Dir, entries: Vec<Entry>) -> io::Result<Journal> {
        let (new, file) = write_new(dir, &entries)?;
        if let Err(e) = dir.rename_noreplace(&new, NAME.as_ref()) {
            let _ = dir.unlink(&new);
            return Err(e);
        }
        let journal = Journal { entries, file };
        if let Err(e) = dir.sync() {
            let _ = journal.remove(dir);
            return Err(e);
        }
        Ok(journal)
    }

    pub fn read(dir: &Dir) -> Result<Option<Journal>, ReadError> {
        let Some(stat) = dir.stat(NAME.as_ref())? else {
            return Ok(None);
        };
        if !stat.is_file() {
            return Err(ReadError::Bad("the journal is not a regular file"));
        }
        let mut file = dir.open_read(NAME.as_ref())?;
        step()?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(ReadError::Bad("the journal is not a regular file"));
        }
        let mut bytes = Vec::new();
        step()?;
        Read::by_ref(&mut file)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(ReadError::Bad("the journal is too large"));
        }
        let entries = decode(&bytes).map_err(ReadError::Bad)?;
        Ok(Some(Journal {
            entries,
            file: stat.ino,
        }))
    }

    fn check_ours(&self, dir: &Dir) -> io::Result<()> {
        match dir.stat(NAME.as_ref())? {
            Some(s) if s.ino == self.file => Ok(()),
            _ => Err(io::Error::other("the journal was changed by someone else")),
        }
    }

    /// Atomically replaces the journal with the current entries.
    pub fn rewrite(&mut self, dir: &Dir) -> io::Result<()> {
        let (new, file) = write_new(dir, &self.entries)?;
        let renamed = self
            .check_ours(dir)
            .and_then(|()| dir.rename_replace(&new, NAME.as_ref()));
        if let Err(e) = renamed {
            let _ = dir.unlink(&new);
            return Err(e);
        }
        self.file = file;
        dir.sync()
    }

    pub fn remove(&self, dir: &Dir) -> io::Result<()> {
        self.check_ours(dir)?;
        dir.unlink(NAME.as_ref())
    }
}

#[cfg(test)]
pub(super) fn encode_for_test(entries: &[Entry]) -> Vec<u8> {
    encode(entries)
}
