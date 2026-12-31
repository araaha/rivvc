//! Fonts for the characters that the chosen one lacks.
//!
//! Nothing here allocates a descriptor, starts a thread or loads fontconfig
//! until a character is missing. The thread only runs fontconfig; faces are
//! opened by whoever draws, each with its own FreeType library. It is never
//! joined, so a slow scan of the fonts holds up neither drawing nor exiting.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use super::fontconfig::{FontId, Sorted};
use super::freetype::{Api, Face, Glyph};

/// Past this many characters, what is known is forgotten at the next redraw.
pub(super) const MAX_CHARS: usize = 8192;
/// Characters that only further fonts would cover stay boxes.
const MAX_FACES: usize = 16;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum State {
    Pending,
    /// One more than the index into the open faces.
    Found(u8),
    Missing,
}

struct Open {
    id: FontId,
    face: Face,
    /// The size the face is set to, or zero.
    current: u32,
}

impl Open {
    fn set_px(&mut self, px: u32) -> bool {
        if self.current != px {
            self.current = if self.face.set_size(px).is_ok() {
                px
            } else {
                0
            };
        }
        self.current == px
    }
}

type Found = Vec<(char, Option<FontId>)>;

struct Worker {
    requests: Sender<Vec<char>>,
    results: Receiver<Found>,
    /// An eventfd, shared so that the thread never writes to a reused number.
    ready: Arc<OwnedFd>,
}

#[derive(Default)]
pub(super) struct Fallbacks {
    pub(super) chars: HashMap<char, State>,
    faces: Vec<Open>,
    /// Fonts that FreeType could not open.
    broken: HashSet<FontId>,
    /// Characters not yet sent to the thread.
    wanted: Vec<char>,
    worker: Option<Worker>,
    changed: bool,
}

impl Fallbacks {
    /// The face that draws `c`, if a fallback does.
    pub fn slot(&self, c: char) -> Option<u8> {
        match self.chars.get(&c) {
            Some(&State::Found(slot)) => Some(slot),
            _ => None,
        }
    }

    /// Notes that the chosen font lacks `c`. True if an open fallback has it,
    /// which can then be used at once.
    pub fn want(&mut self, c: char) -> bool {
        if let Some(&state) = self.chars.get(&c) {
            return matches!(state, State::Found(_));
        }
        if self.chars.len() >= MAX_CHARS {
            return false;
        }
        let open = self.open_slot(c);
        self.chars
            .insert(c, open.map_or(State::Pending, State::Found));
        if open.is_none() {
            self.wanted.push(c);
        }
        open.is_some()
    }

    /// For a character that a fallback maps but cannot render.
    pub fn give_up(&mut self, c: char) {
        self.chars.insert(c, State::Missing);
    }

    fn open_slot(&self, c: char) -> Option<u8> {
        let i = self.faces.iter().position(|f| f.face.has(c))?;
        Some(i as u8 + 1)
    }

    /// Asks the thread for what has been noted, starting it the first time.
    pub fn send(&mut self) {
        if self.wanted.is_empty() {
            return;
        }
        if self.worker.is_none() {
            self.worker = start();
        }
        let batch = std::mem::take(&mut self.wanted);
        if let Some(worker) = &self.worker
            && worker.requests.send(batch.clone()).is_ok()
        {
            return;
        }
        for c in batch {
            self.chars.insert(c, State::Missing);
        }
    }

    pub fn fd(&self) -> Option<RawFd> {
        self.worker.as_ref().map(|w| w.ready.as_raw_fd())
    }

    /// Empties the eventfd. Comes before [`Fallbacks::receive`], so that no
    /// result is left without a wakeup.
    pub fn acknowledge(&self) {
        if let Some(worker) = &self.worker {
            let mut count = 0u64;
            // SAFETY: `count` is writable and eight bytes long. The descriptor
            // does not block; having nothing to read is fine.
            unsafe { libc::read(worker.ready.as_raw_fd(), (&raw mut count).cast(), 8) };
        }
    }

    /// Takes in finished lookups without blocking. True if some character got a
    /// font.
    pub fn receive(&mut self) -> bool {
        if self.chars.len() >= MAX_CHARS {
            self.chars.clear();
            self.wanted.clear();
        }
        let mut any = false;
        while let Some(found) = self.worker.as_ref().and_then(|w| w.results.try_recv().ok()) {
            for (c, id) in found {
                let slot = id
                    .and_then(|id| self.open(id, c))
                    .or_else(|| self.open_slot(c));
                any |= slot.is_some();
                self.chars
                    .insert(c, slot.map_or(State::Missing, State::Found));
            }
        }
        self.changed |= any;
        any
    }

    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// The slot of the font `id`, opening it if need be, if it really has `c`.
    pub(super) fn open(&mut self, id: FontId, c: char) -> Option<u8> {
        let i = match self.faces.iter().position(|f| f.id == id) {
            Some(i) => i,
            None => {
                // FreeType would wait forever for the other end of a FIFO.
                if self.faces.len() >= MAX_FACES || self.broken.contains(&id) || !id.0.is_file() {
                    return None;
                }
                let Ok(face) = Face::open(Api::get().ok()?, &id.0, id.1) else {
                    self.broken.insert(id);
                    return None;
                };
                self.faces.push(Open {
                    id,
                    face,
                    current: 0,
                });
                self.faces.len() - 1
            }
        };
        self.faces[i].face.has(c).then_some(i as u8 + 1)
    }

    pub fn render(&mut self, slot: u8, c: char, px: u32) -> Option<Glyph> {
        let open = self.faces.get_mut(usize::from(slot).checked_sub(1)?)?;
        let glyph = open.set_px(px).then(|| open.face.render(c)).flatten()?;
        Some(Glyph {
            face: slot,
            ..glyph
        })
    }

    pub fn kerning(&mut self, slot: u8, left: u32, right: u32, px: u32) -> i32 {
        let open = self.faces.get_mut(usize::from(slot).wrapping_sub(1));
        open.and_then(|open| open.set_px(px).then(|| open.face.kerning(left, right)))
            .unwrap_or(0)
    }
}

fn start() -> Option<Worker> {
    // SAFETY: no pointers are passed.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return None;
    }
    // SAFETY: the descriptor is new and owned by nothing else.
    let ready = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
    let signal = File::from(ready.try_clone().ok()?);
    let (requests, incoming) = mpsc::channel();
    let (outgoing, results) = mpsc::channel();
    thread::Builder::new()
        .name("rivvc-fallback".into())
        .spawn(move || serve(&incoming, &outgoing, signal))
        .ok()?;
    Some(Worker {
        requests,
        results,
        ready,
    })
}

/// Answers requests until the renderer is dropped.
fn serve(requests: &Receiver<Vec<char>>, results: &Sender<Found>, mut ready: File) {
    let mut fonts = None;
    while let Ok(mut batch) = requests.recv() {
        batch.extend(requests.try_iter().flatten());
        let found = match fonts.get_or_insert_with(Sorted::load) {
            Some(fonts) => fonts.find(&batch),
            None => batch.into_iter().map(|c| (c, None)).collect(),
        };
        if results.send(found).is_err() {
            break;
        }
        // Fails only if the count is about to overflow, and is readable then.
        let _ = ready.write(&1u64.to_ne_bytes());
    }
}
