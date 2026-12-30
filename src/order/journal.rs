//! The record of a running rename, kept in the directory being renamed.
//!
//! Layout, integers little endian: magic, `u32` count, then per file `u64`
//! inode, `u64` size, `i64` mtime in nanoseconds and the source, temporary and
//! target names (each a `u16` length and bytes), and a `u64` checksum of all of
//! that. Then two slots for the phases, each starting a block of its own: `u64`
//! sequence number, per file `u8` phase, `u64` checksum of both.
//!
//! The intact slot with the higher sequence number counts. A change of phases
//! overwrites the other one in place, so that it needs no new space on a full
//! disk and a torn write leaves the old phases.
//!
//! Phase 1: the file is at its temporary name, else at its source name.
//! Phase 2: the file is at its temporary name, else at its target name.
//!
//! A journal may come from anywhere (a downloaded folder), so reading it is
//! strict.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt};

use super::dir::{Dir, step, step_alloc, step_in_place};

pub(super) const NAME: &str = ".rivvc-rename.journal";
const NEW_NAME: &str = ".rivvc-rename.journal.tmp";
/// Where a journal that may still be of use is put aside.
const BACKUP_NAME: &str = "rivvc-rename.journal.bak";
const MAGIC: &[u8] = b"rivvc-rename 2\n";
const TEMP_PREFIX: &str = ".rivvc-tmp-";
/// Names starting with this are ours and are never renamed.
const RESERVED: &[u8] = b".rivvc-";
pub(super) const MAX_FILES: usize = 100_000;
const MAX_BYTES: u64 = 64 << 20;
/// The slots do not share blocks, so that writing one cannot damage the other.
const BLOCK: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Phase {
    One = 1,
    Two = 2,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Entry {
    pub phase: Phase,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub from: OsString,
    pub temp: OsString,
    pub to: OsString,
}

pub(super) struct Journal {
    pub entries: Vec<Entry>,
    /// The journal file, held open: that keeps its inode number also on FAT,
    /// so that only our own is written or removed.
    file: File,
    /// The slot that counts, its sequence number and its phases.
    slot: usize,
    seq: u64,
    disk: Vec<Phase>,
    /// The other slot was written but perhaps not made durable: which of the
    /// two will be read is unknown.
    unsynced: bool,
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
    } else if b
        .get(..RESERVED.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(RESERVED))
    {
        Some("reserved for rivvc")
    } else if b.starts_with(b".") {
        // Only visible files are listed; a journal must not hide any.
        Some("is hidden")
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

/// The index in a name of the form [`temp_name`] makes.
pub(super) fn temp_index(name: &OsStr) -> Option<&[u8]> {
    let rest = name.as_bytes().strip_prefix(TEMP_PREFIX.as_bytes())?;
    let ours = rest.len() > 17
        && rest[..16]
            .iter()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        && rest[16] == b'-'
        && rest[17..].iter().all(u8::is_ascii_digit);
    ours.then(|| &rest[17..])
}

fn is_temp(name: &OsStr, index: usize) -> bool {
    temp_index(name) == Some(index.to_string().as_bytes())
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

/// Where the two slots start.
fn slot_offsets(head: usize, count: usize) -> [usize; 2] {
    let first = head.next_multiple_of(BLOCK);
    [first, first + (16 + count).next_multiple_of(BLOCK)]
}

fn encode_slot(seq: u64, entries: &[Entry]) -> Vec<u8> {
    let mut out = seq.to_le_bytes().to_vec();
    out.extend(entries.iter().map(|e| e.phase as u8));
    out.extend(fnv1a(&out).to_le_bytes());
    out
}

/// A new journal, in which the first slot counts.
fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend((entries.len() as u32).to_le_bytes());
    for e in entries {
        out.extend(e.ino.to_le_bytes());
        out.extend(e.size.to_le_bytes());
        out.extend(e.mtime_ns.to_le_bytes());
        for name in [&e.from, &e.temp, &e.to] {
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(name.as_bytes());
        }
    }
    out.extend(fnv1a(&out).to_le_bytes());
    let offsets = slot_offsets(out.len(), entries.len());
    for (offset, seq) in offsets.into_iter().zip([1, 0]) {
        out.resize(offset, 0);
        out.extend(encode_slot(seq, entries));
    }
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

/// The entry, its phase still to be read from a slot.
fn decode_entry(input: &mut &[u8]) -> Option<Entry> {
    let ino = u64::from_le_bytes(take_array(input)?);
    let size = u64::from_le_bytes(take_array(input)?);
    let mtime_ns = i64::from_le_bytes(take_array(input)?);
    let mut name = || {
        let len = u16::from_le_bytes(take_array(input)?);
        Some(OsString::from_vec(take(input, len.into())?.to_vec()))
    };
    Some(Entry {
        phase: Phase::One,
        ino,
        size,
        mtime_ns,
        from: name()?,
        temp: name()?,
        to: name()?,
    })
}

/// The sequence number and phases of an intact slot.
fn decode_slot(bytes: &[u8]) -> Option<(u64, Vec<Phase>)> {
    let (body, sum) = bytes.split_last_chunk::<8>()?;
    if u64::from_le_bytes(*sum) != fnv1a(body) {
        return None;
    }
    let (seq, phases) = body.split_first_chunk::<8>()?;
    let phase = |&b: &u8| match b {
        1 => Some(Phase::One),
        2 => Some(Phase::Two),
        _ => None,
    };
    Some((
        u64::from_le_bytes(*seq),
        phases.iter().map(phase).collect::<Option<_>>()?,
    ))
}

/// The entries, and which slot counts with what sequence number.
fn decode(bytes: &[u8]) -> Result<(Vec<Entry>, usize, u64), &'static str> {
    let mut input = bytes
        .strip_prefix(MAGIC)
        .ok_or("not a journal of this version")?;
    let count = take_array(&mut input).ok_or("the journal is truncated")?;
    let count = u32::from_le_bytes(count) as usize;
    if count == 0 || count > MAX_FILES {
        return Err("impossible file count in the journal");
    }
    let mut entries = Vec::new();
    for _ in 0..count {
        entries.push(decode_entry(&mut input).ok_or("malformed journal entry")?);
    }
    let body = &bytes[..bytes.len() - input.len()];
    let sum = take_array(&mut input).ok_or("the journal is truncated")?;
    if u64::from_le_bytes(sum) != fnv1a(body) {
        return Err("the journal is truncated or corrupt");
    }
    let offsets = slot_offsets(body.len() + 8, count);
    if bytes.len() != offsets[1] + 16 + count {
        return Err("the journal is truncated or has trailing data");
    }
    let (slot, seq, phases) = offsets
        .into_iter()
        .enumerate()
        .filter_map(|(slot, at)| {
            let (seq, phases) = decode_slot(&bytes[at..][..16 + count])?;
            Some((slot, seq, phases))
        })
        .max_by_key(|&(_, seq, _)| seq)
        .ok_or("the journal is corrupt")?;
    // Far beyond what updates reach; the next one must not overflow.
    if seq > u64::MAX / 2 {
        return Err("impossible sequence number in the journal");
    }
    for (index, (e, phase)) in entries.iter_mut().zip(phases).enumerate() {
        e.phase = phase;
        if bad_name(&e.from).is_some()
            || bad_name(&e.to).is_some()
            || !is_temp(&e.temp, index)
            || !is_target(&e.to, &e.from)
            || e.from == e.to
        {
            return Err("the journal names files it must not");
        }
    }
    let mut from = HashSet::new();
    let mut to = HashSet::new();
    if !entries
        .iter()
        .all(|e| from.insert(&e.from) && to.insert(&e.to))
    {
        return Err("the journal names a file twice");
    }
    Ok((entries, slot, seq))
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

/// Writes `entries` to a new file and returns its name and the open file.
fn write_new(dir: &Dir, entries: &[Entry]) -> io::Result<(OsString, File)> {
    let name = clean_new(dir)?;
    let bytes = encode(entries);
    if bytes.len() as u64 > MAX_BYTES {
        // It could not be read back.
        return Err(io::Error::other("too many files for one journal"));
    }
    let written = (|| {
        let mut file = dir.create_new(&name)?;
        // In two halves so that tests can stop with a partial file.
        let (head, tail) = bytes.split_at(bytes.len() / 2);
        for half in [head, tail] {
            step_alloc()?;
            file.write_all(half)?;
        }
        step_alloc()?;
        file.sync_all()?;
        Ok(file)
    })();
    match written {
        Ok(file) => Ok((name, file)),
        Err(e) => {
            let _ = dir.unlink(&name);
            Err(e)
        }
    }
}

impl Journal {
    fn new(entries: Vec<Entry>, file: File, slot: usize, seq: u64) -> Journal {
        let disk = entries.iter().map(|e| e.phase).collect();
        Journal {
            entries,
            file,
            slot,
            seq,
            disk,
            unsynced: false,
        }
    }

    /// Puts a new journal in place and makes it durable. On failure there is
    /// none, as far as the filesystem lets us.
    pub fn create(dir: &Dir, entries: Vec<Entry>) -> io::Result<Journal> {
        let (new, file) = write_new(dir, &entries)?;
        if let Err(e) = dir.rename_noreplace(&new, NAME.as_ref()) {
            let _ = dir.unlink(&new);
            return Err(e);
        }
        let journal = Journal::new(entries, file, 0, 1);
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
        let mut file = dir.open_update(NAME.as_ref())?;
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
        let (entries, slot, seq) = decode(&bytes).map_err(ReadError::Bad)?;
        // The process that wrote the slot may have died before syncing it.
        step()?;
        file.sync_all()?;
        Ok(Some(Journal::new(entries, file, slot, seq)))
    }

    /// Whether the journal is known to be gone from its name, or replaced.
    pub fn lost(&self, dir: &Dir) -> bool {
        match (self.file.metadata(), dir.stat(NAME.as_ref())) {
            (Ok(ours), Ok(there)) => there.is_none_or(|s| s.ino != ours.ino()),
            _ => false,
        }
    }

    pub fn check_ours(&self, dir: &Dir) -> io::Result<()> {
        let ino = self.file.metadata()?.ino();
        match dir.stat(NAME.as_ref())? {
            Some(s) if s.ino == ino => Ok(()),
            _ => Err(io::Error::other("the journal was changed by someone else")),
        }
    }

    /// Whether the phases on disk may differ from those of the entries.
    pub fn behind(&self) -> bool {
        self.unsynced
            || !self
                .entries
                .iter()
                .map(|e| e.phase)
                .eq(self.disk.iter().copied())
    }

    /// Takes back changes of phase that certainly did not reach the journal,
    /// so that nothing has been done on the strength of them.
    pub fn forget_unwritten(&mut self) {
        if !self.unsynced {
            for (e, &phase) in self.entries.iter_mut().zip(&self.disk) {
                e.phase = phase;
            }
        }
    }

    /// Makes the phases of the entries durable, if they are not. On failure
    /// the journal still holds the old or the new ones.
    pub fn update(&mut self, dir: &Dir) -> io::Result<()> {
        if !self.behind() {
            return Ok(());
        }
        self.check_ours(dir)?;
        let entries = &self.entries;
        let count = entries.len();
        let head: usize = entries
            .iter()
            .map(|e| 30 + e.from.len() + e.temp.len() + e.to.len())
            .sum();
        let slot = 1 - self.slot;
        let at = slot_offsets(MAGIC.len() + 4 + head + 8, count)[slot];
        let bytes = encode_slot(self.seq + 1, entries);
        // In two halves so that tests can stop with a torn slot.
        let half = bytes.len() / 2;
        for (part, at) in [(&bytes[..half], at), (&bytes[half..], at + half)] {
            step_in_place()?;
            self.file.write_all_at(part, at as u64)?;
        }
        // From here on the new phases may be read back, durable or not.
        self.unsynced = true;
        step_in_place()?;
        self.file.sync_data()?;
        self.unsynced = false;
        self.slot = slot;
        self.seq += 1;
        self.disk = self.entries.iter().map(|e| e.phase).collect();
        Ok(())
    }

    pub fn remove(&self, dir: &Dir) -> io::Result<()> {
        self.check_ours(dir)?;
        dir.unlink(NAME.as_ref())
    }

    /// Renames the journal to a visible backup name, replacing nothing.
    pub fn retire(&self, dir: &Dir) -> io::Result<()> {
        self.check_ours(dir)?;
        for i in 0..100 {
            let mut name = OsString::from(BACKUP_NAME);
            if i > 0 {
                name.push(i.to_string());
            }
            match dir.rename_noreplace(NAME.as_ref(), &name) {
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
                done => return done,
            }
        }
        Err(io::Error::other("the journal's backup names are all taken"))
    }
}

#[cfg(test)]
pub(super) fn encode_for_test(entries: &[Entry]) -> Vec<u8> {
    encode(entries)
}
