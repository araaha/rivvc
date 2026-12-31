//! The window: protocol state, drawing and the event loop.

mod exec;
mod gallery;
mod live;
mod marks;
mod order;
mod seat;
mod status;
mod watching;

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Instant;

use rivvc::action::{Action, Mode};
use rivvc::bar::Position;
use rivvc::browse::{Browser, Opened};
use rivvc::config::Config;
use rivvc::keymap::Engine;
use rivvc::order::rename::{self, Rename};
use rivvc::order::saved::Saver;
use rivvc::render::{self, Backdrop, CpuRenderer, Renderer};
use rivvc::repeat::Repeat;
use rivvc::text::{self, TextRenderer};
use rivvc::view::{Placement, View};
use rivvc::watch::Watcher;

use crate::trace::{self, trace};
use crate::wl::conn::{Conn, Event};
use crate::wl::shm::Mapping;
use crate::wl::wire::{Args, Header, Malformed};
use crate::wl::{DISPLAY, Interface, event, request};
use crate::xkb;

/// Logical window size when the compositor leaves it to us.
const DEFAULT_SIZE: (u32, u32) = (960, 640);
/// Largest buffer side in pixels.
const MAX_SIDE: u32 = 16384;
const MAX_SCALE: u32 = 16;
/// Buffers of the current size; if all are held we wait for a release.
const MAX_BUFFERS: usize = 3;
const MAX_KEYMAP_SIZE: u32 = 16 << 20;
const WL_SHM_FORMAT_XRGB8888: u32 = 1;
const DECORATION_SERVER_SIDE: u32 = 2;
const STATE_MAXIMIZED: u32 = 1;
const STATE_FULLSCREEN: u32 = 2;

/// Longest file name put into the title, in characters.
const MAX_TITLE: usize = 200;

/// `None` if nothing could be decoded; the thread has said why.
pub type Decoder = JoinHandle<Option<Opened>>;

#[derive(Debug)]
pub enum Error {
    /// The connection is gone.
    Disconnected,
    /// `wl_display.error`.
    Protocol {
        interface: &'static str,
        object: u32,
        code: u32,
        message: String,
    },
    Io(&'static str, io::Error),
    Other(String),
    /// Already reported by the decoding thread.
    NoImage,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnected => f.write_str("the compositor closed the connection"),
            Self::Protocol {
                interface,
                object,
                code,
                message,
            } => write!(
                f,
                "Wayland protocol error: object {interface}@{object}, code {code}: {message}"
            ),
            Self::Io(what, e) => write!(f, "{what}: {e}"),
            Self::Other(message) => f.write_str(message),
            Self::NoImage => f.write_str("no image could be decoded"),
        }
    }
}

impl From<Malformed> for Error {
    fn from(e: Malformed) -> Self {
        Self::Other(e.to_string())
    }
}

struct Object {
    interface: Interface,
    /// Destroyed by us; events still in flight are ignored.
    dead: bool,
}

/// Object ids. An id is reused only after `wl_display.delete_id`.
struct Objects {
    slots: Vec<Option<Object>>,
    free: Vec<u32>,
}

impl Objects {
    fn new() -> Self {
        let display = Object {
            interface: Interface::Display,
            dead: false,
        };
        Self {
            slots: vec![None, Some(display)],
            free: Vec::new(),
        }
    }

    fn create(&mut self, interface: Interface) -> u32 {
        let object = Some(Object {
            interface,
            dead: false,
        });
        if let Some(id) = self.free.pop() {
            self.slots[id as usize] = object;
            id
        } else {
            self.slots.push(object);
            self.slots.len() as u32 - 1
        }
    }

    fn get(&self, id: u32) -> Option<&Object> {
        self.slots.get(id as usize)?.as_ref()
    }

    fn destroy(&mut self, id: u32) {
        if let Some(Some(object)) = self.slots.get_mut(id as usize) {
            object.dead = true;
        }
    }

    fn delete(&mut self, id: u32) {
        if let Some(slot) = self.slots.get_mut(id as usize)
            && id != DISPLAY
            && slot.take().is_some()
        {
            self.free.push(id);
        }
    }
}

/// An id and the version it was bound with.
#[derive(Clone, Copy)]
struct Global {
    name: u32,
    id: u32,
    version: u32,
}

#[derive(Default)]
struct Globals {
    compositor: Option<Global>,
    shm: Option<Global>,
    wm_base: Option<Global>,
    seat: Option<Global>,
    decoration: Option<Global>,
    viewporter: Option<Global>,
    fractional: Option<Global>,
    cursor_shape: Option<Global>,
}

struct Output {
    global: Global,
    scale: u32,
    /// The surface is on it.
    entered: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size {
    logical: (u32, u32),
    buffer: (u32, u32),
}

/// Of the squares behind transparent images, in logical pixels.
const CHECKER_SIDE: u32 = 8;

/// What the image area of a buffer holds.
#[derive(Clone, Copy, PartialEq)]
struct Picture {
    size: Size,
    /// `App::image_serial` at the time.
    image: u64,
    /// `App::live_frame` at the time.
    frame: u64,
    placement: Placement,
    /// Height of the bar, and where the image area starts, in buffer pixels.
    bar: u32,
    top: u32,
    /// Sampled without filtering until the levels are there.
    rough: bool,
    checkerboard: bool,
    /// No file is left to show: there is no image, only a notice.
    empty: bool,
}

/// What the latest committed frame shows.
#[derive(Clone, PartialEq)]
struct Shown {
    picture: Picture,
    /// `None` without a bar.
    bar: Option<status::BarState>,
    /// What a command would act on; see `App::sight_id`.
    sight: u64,
    /// That can be seen: its thumbnail has been drawn, or never will be.
    seen: bool,
    /// The cells, if it is the gallery.
    grid: Option<Rc<gallery::Frame>>,
    /// Makes a change to the marks a new frame, even one that looks the same.
    listing: exec::Listing,
}

/// Part of a buffer that differs from what the compositor has.
#[derive(Clone, Copy)]
struct Damage {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Damage {
    const ALL: Self = Self::rows(0, i32::MAX);

    const fn rows(y: i32, height: i32) -> Self {
        Self {
            x: 0,
            y,
            width: i32::MAX,
            height,
        }
    }
}

struct Buffer {
    id: u32,
    size: (u32, u32),
    map: Mapping,
    /// What has been rendered into it, apart from the bar.
    holds: Option<Picture>,
    /// The same for the gallery.
    grid: Option<Rc<gallery::Frame>>,
    /// Held by the compositor until `wl_buffer.release`.
    busy: bool,
}

/// What another thread has finished.
enum Async {
    Ran(exec::Ran),
    Font(Result<Box<TextRenderer>, text::Error>),
    /// The order could not be saved.
    NotSaved(io::Error),
    /// What renaming would do, and the question to ask, with its number.
    Planned(u64, Result<(String, order::Plan), String>),
    Renamed(Result<Vec<Rename>, rename::Error>),
    /// Follows the folder, with its number.
    Watching(u64, io::Result<Watcher>),
}

/// Hands results to the event loop and wakes it.
struct Sender {
    results: mpsc::Sender<Async>,
    wake: UnixStream,
}

impl Sender {
    fn send(mut self, result: Async) {
        // Both fail only when we are exiting; a full socket is readable.
        let _ = self.results.send(result);
        let _ = self.wake.write(&[0]);
    }
}

struct App {
    conn: Conn,
    objects: Objects,
    registry: u32,
    /// Ends the first round trip; `None` once it has, as the id gets reused.
    registry_done: Option<u32>,
    globals: Globals,
    outputs: Vec<Output>,

    surface: u32,
    xdg_surface: u32,
    toplevel: u32,
    viewport: Option<u32>,
    keyboard: Option<u32>,
    pointer: Option<seat::Pointer>,

    /// Latest `xdg_toplevel.configure`, applied by `xdg_surface.configure`.
    pending_size: (u32, u32),
    /// The latest one said maximized or fullscreen.
    pending_fixed: bool,
    bounds: (u32, u32),
    /// Logical size of the window, once configured.
    window: Option<(u32, u32)>,
    /// The last one that was neither maximized nor fullscreen.
    floating: Option<(u32, u32)>,
    /// The latest `xdg_toplevel.configure` said fullscreen.
    fullscreen: bool,
    /// What was last asked for, until a configure agrees.
    fullscreen_asked: Option<bool>,
    ack: Option<u32>,
    preferred_fraction: Option<u32>,
    preferred_scale: Option<u32>,
    buffer_scale: u32,

    buffers: Vec<Buffer>,
    frame: Option<u32>,
    shown: Option<Shown>,
    sight: exec::Sight,
    /// The marks the latest committed frame tells all of.
    told: Option<exec::Listing>,
    /// Files a command is running on.
    running: HashSet<PathBuf>,

    keymap: Option<(OwnedFd, u32)>,
    xkb: Option<xkb::Keyboard>,
    modifiers: xkb::Modifiers,
    repeat: Repeat,
    /// What the key being repeated does.
    repeating: Option<Action>,
    /// Its bindings, colours and limits.
    config: Config,
    engine: Engine,

    browser: Option<Browser>,
    view: View,
    /// Counts the images shown, to tell them apart.
    image_serial: u64,
    /// The file and size of the latest one.
    image_of: Option<(u64, (u32, u32))>,
    renderer: CpuRenderer,
    quit: bool,

    results: (mpsc::Sender<Async>, mpsc::Receiver<Async>),
    /// Readable when there are results; the end written to.
    wake: (UnixStream, UnixStream),

    /// The bar's font, once loaded.
    text: Option<Box<TextRenderer>>,
    font_asked: bool,
    /// The font was asked for and has not arrived.
    font_pending: bool,
    /// Counts the times text began to look different.
    text_serial: u64,
    /// Shown in the bar until the time.
    message: Option<(String, Instant)>,
    info: status::FileInfo,
    gallery: gallery::Gallery,

    /// Started by the first change to the order.
    saver: Option<Saver>,
    renaming: order::Renaming,
    /// Counts the plans asked for, to know the latest.
    planned: u64,
    /// Quit once the files have been renamed.
    quit_after: bool,

    watching: watching::Watching,
    slide: Option<watching::Slide>,

    live: Option<live::Live>,
    /// The `image_serial` it was started for.
    live_for: u64,
    /// Counts the pictures it has given.
    live_frame: u64,
}

/// Opens the window and runs until it is closed. `decoded` reaches the end of
/// the stream once `decoder` has finished.
pub fn run(conn: Conn, config: Config, decoder: Decoder, decoded: UnixStream) -> Result<(), Error> {
    let mut objects = Objects::new();
    let registry = objects.create(Interface::Registry);
    let registry_done = objects.create(Interface::Callback);
    let wake = UnixStream::pair()
        .and_then(|(read, write)| {
            read.set_nonblocking(true)?;
            write.set_nonblocking(true)?;
            Ok((read, write))
        })
        .map_err(|e| Error::Io("cannot create a socket pair", e))?;
    let gallery = gallery::Gallery::new(&config);
    let mut app = App {
        conn,
        objects,
        registry,
        registry_done: Some(registry_done),
        globals: Globals::default(),
        outputs: Vec::new(),
        surface: 0,
        xdg_surface: 0,
        toplevel: 0,
        viewport: None,
        keyboard: None,
        pointer: None,
        pending_size: (0, 0),
        pending_fixed: false,
        bounds: (0, 0),
        window: None,
        floating: None,
        fullscreen: false,
        fullscreen_asked: None,
        ack: None,
        preferred_fraction: None,
        preferred_scale: None,
        buffer_scale: 1,
        buffers: Vec::new(),
        frame: None,
        shown: None,
        sight: exec::Sight::default(),
        told: None,
        running: HashSet::new(),
        keymap: None,
        xkb: None,
        modifiers: xkb::Modifiers::default(),
        repeat: Repeat::new(),
        repeating: None,
        config,
        engine: Engine::new(),
        browser: None,
        view: View::new(1, 1, 1, 1),
        image_serial: 0,
        image_of: None,
        renderer: CpuRenderer,
        quit: false,
        results: mpsc::channel(),
        wake,
        text: None,
        font_asked: false,
        font_pending: false,
        text_serial: 0,
        message: None,
        info: status::FileInfo::default(),
        gallery,
        saver: None,
        renaming: order::Renaming::default(),
        planned: 0,
        quit_after: false,
        watching: watching::Watching::default(),
        slide: None,
        live: None,
        live_for: 0,
        live_frame: 0,
    };
    if app.config.exec_disabled {
        app.notify("key bindings could not all be read: exec is off".into());
    }
    let mode = seat::view_mode(app.config.scale);
    app.view.set_zoom_policy(mode, app.config.viewer.keep_zoom);
    // With a cached path this is done long before the window is configured.
    if app.config.bar.visible {
        app.load_font();
    }
    app.conn
        .request(DISPLAY, request::DISPLAY_GET_REGISTRY)
        .uint(registry);
    app.conn
        .request(DISPLAY, request::DISPLAY_SYNC)
        .uint(registry_done);

    let result = app.event_loop(decoder, decoded);
    app.finish();
    result
}

impl App {
    fn event_loop(&mut self, decoder: Decoder, decoded: UnixStream) -> Result<(), Error> {
        let mut decoder = Some((decoder, decoded));
        let mut warmed = false;
        let mut open = true;
        loop {
            // Everything already received is handled before drawing, so that
            // queued configures collapse into one frame.
            while let Some(e) = self.next_event()? {
                self.handle(e)?;
            }
            self.take_results();
            if self.quit {
                return Ok(());
            }
            if !open {
                return Err(Error::Disconnected);
            }
            self.expire_message();
            self.keys_tick();
            self.repeat_tick();
            self.slide_tick();
            self.live_tick();
            let drew = self.draw()?;
            if let Err(e) = self.conn.flush() {
                return Err(self.write_error(e));
            }
            // Lets the preloading start.
            if drew && let Some(browser) = &mut self.browser {
                browser.drawn();
            }
            self.thumbnails_tick();
            // Spawning the render threads while the compositor works on our first
            // requests keeps it off the path to the first frame.
            if !warmed && self.surface != 0 {
                render::warm_up();
                warmed = true;
            }
            // Compiling the keymap takes milliseconds: not before the first frame.
            if self.shown.is_some() {
                self.load_keymap();
            }
            self.watch();

            // Further event sources join this array.
            let watch = |fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let decode_fd = decoder.as_ref().map_or(-1, |(_, s)| s.as_raw_fd());
            let browser_fd = self.browser.as_ref().map_or(-1, Browser::fd);
            let mut fds = [
                watch(self.conn.fd()),
                watch(decode_fd),
                watch(browser_fd),
                watch(self.wake.0.as_raw_fd()),
                watch(self.gallery.fd()),
                watch(self.watching.fd()),
                watch(self.text.as_ref().and_then(|t| t.fd()).unwrap_or(-1)),
            ];
            let timeout = self.timeout(Instant::now());
            // SAFETY: a valid array of the given length; negative fds are ignored.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::Io("poll failed", e));
            }
            if fds[1].revents != 0
                && let Some((thread, _)) = decoder.take()
            {
                let opened = thread.join().ok().flatten().ok_or(Error::NoImage)?;
                let limit = usize::try_from(self.config.viewer.memory_limit)
                    .map_or(usize::MAX, |mb| mb.saturating_mul(1 << 20));
                let mut browser =
                    Browser::new(opened, limit).map_err(|e| Error::Io("cannot browse", e))?;
                let notice = browser.take_notice();
                self.browser = Some(browser);
                if let Some(notice) = notice {
                    self.notify(notice);
                }
                if self.config.gallery.start {
                    self.switch_mode(Mode::Gallery);
                } else {
                    self.image_changed();
                }
            }
            if fds[2].revents != 0
                && let Some(browser) = &mut self.browser
            {
                let changed = browser.process();
                let notice = browser.take_notice();
                if changed {
                    self.image_changed();
                }
                if let Some(notice) = notice {
                    self.notify(notice);
                }
            }
            if fds[4].revents != 0 {
                self.gallery.take();
            }
            if fds[5].revents != 0 {
                self.folder_changed();
            }
            if fds[6].revents != 0 && self.text.as_mut().is_some_and(|t| t.process()) {
                self.text_serial += 1;
            }
            if fds[0].revents != 0 {
                open = self
                    .conn
                    .fill()
                    .map_err(|e| Error::Io("cannot read from the compositor", e))?;
            }
        }
    }

    fn next_event(&mut self) -> Result<Option<Event>, Error> {
        let objects = &self.objects;
        let takes_fd = |h: &Header| {
            h.opcode == event::KEYBOARD_KEYMAP
                && objects
                    .get(h.object)
                    .is_some_and(|o| o.interface == Interface::Keyboard)
        };
        Ok(self.conn.next_event(takes_fd)?)
    }

    fn sender(&mut self) -> Option<Sender> {
        match self.wake.1.try_clone() {
            Ok(wake) => Some(Sender {
                results: self.results.0.clone(),
                wake,
            }),
            Err(e) => {
                self.notify(format!("cannot duplicate a socket: {e}"));
                None
            }
        }
    }

    fn take_results(&mut self) {
        let mut buf = [0; 64];
        while matches!((&self.wake.0).read(&mut buf), Ok(n) if n > 0) {}
        while let Ok(result) = self.results.1.try_recv() {
            match result {
                Async::Ran(ran) => self.ran(ran),
                Async::NotSaved(e) => self.notify(format!("order not saved: {e}")),
                Async::Planned(serial, plan) => self.planned(serial, plan),
                Async::Renamed(result) => self.renamed(result),
                Async::Watching(serial, watcher) => self.watching(serial, watcher),
                Async::Font(Ok(text)) => {
                    self.font_pending = false;
                    if text.is_fallback() {
                        let family = &self.config.font.family;
                        rivvc::errln!("rivvc: no font {family:?}, using another");
                    }
                    self.text = Some(text);
                }
                Async::Font(Err(e)) => {
                    self.font_pending = false;
                    rivvc::errln!("rivvc: no status bar: {e}");
                }
            }
        }
    }

    /// Timeout for `poll`: until something is due, or -1.
    fn timeout(&self, now: Instant) -> i32 {
        let until = |at: Instant| {
            let left = at.saturating_duration_since(now);
            i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
        };
        let repeat = self.repeat.deadline().map(until);
        let keys = self.engine.deadline().map(until);
        let message = self.message.as_ref().map(|&(_, at)| until(at));
        let slide = self.slide_deadline().map(until);
        let due = repeat
            .into_iter()
            .chain(keys)
            .chain(message)
            .chain(slide)
            .chain(self.live_deadline().map(until));
        due.min().unwrap_or(-1)
    }

    /// A failed write usually means a protocol error is waiting to be read.
    fn write_error(&mut self, e: io::Error) -> Error {
        if !matches!(
            e.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        ) {
            return Error::Io("cannot write to the compositor", e);
        }
        if self.conn.fill().is_ok() {
            while let Ok(Some(event)) = self.next_event() {
                if let Err(e) = self.handle(event) {
                    return e;
                }
            }
        }
        Error::Disconnected
    }

    fn handle(&mut self, e: Event) -> Result<(), Error> {
        let Header { object, opcode, .. } = e.header;
        let Some(&Object { interface, dead }) = self.objects.get(object) else {
            return Ok(());
        };
        if dead {
            return Ok(());
        }
        let mut args = Args::new(&e.body);
        match (interface, opcode) {
            (Interface::Display, event::DISPLAY_ERROR) => {
                let object = args.uint()?;
                let code = args.uint()?;
                let message = String::from_utf8_lossy(args.string()?).into_owned();
                let interface = self
                    .objects
                    .get(object)
                    .map_or("unknown", |o| o.interface.name());
                return Err(Error::Protocol {
                    interface,
                    object,
                    code,
                    message,
                });
            }
            (Interface::Display, event::DISPLAY_DELETE_ID) => self.objects.delete(args.uint()?),
            (Interface::Registry, event::REGISTRY_GLOBAL) => {
                let name = args.uint()?;
                let interface = args.string()?;
                let version = args.uint()?;
                self.global(name, interface, version);
            }
            (Interface::Registry, event::REGISTRY_GLOBAL_REMOVE) => {
                self.global_remove(args.uint()?);
            }
            (Interface::Callback, event::CALLBACK_DONE) => {
                if self.registry_done.take_if(|id| *id == object).is_some() {
                    self.create_window()?;
                } else if self.frame == Some(object) {
                    self.frame = None;
                    if let Some(shown) = &self.shown {
                        let sight = if shown.seen { shown.sight } else { 0 };
                        self.sight.presented(sight, self.told);
                        let text = shown.bar.as_ref().and_then(|b| b.message.clone());
                        self.prompt_presented(text.as_deref());
                    }
                }
                // The server destroys callbacks; delete_id follows.
                self.objects.destroy(object);
            }
            (Interface::WmBase, event::WM_BASE_PING) => {
                let serial = args.uint()?;
                self.conn
                    .request(object, request::WM_BASE_PONG)
                    .uint(serial);
            }
            (Interface::Toplevel, event::TOPLEVEL_CONFIGURE) => {
                let w = args.int()?.max(0) as u32;
                let h = args.int()?.max(0) as u32;
                self.pending_size = (w, h);
                let (states, _) = args.array()?.as_chunks();
                let has = |state: u32| states.iter().any(|&s| u32::from_ne_bytes(s) == state);
                self.fullscreen = has(STATE_FULLSCREEN);
                // Otherwise it answers an earlier request, and one is to come.
                self.fullscreen_asked.take_if(|a| *a == self.fullscreen);
                self.pending_fixed = self.fullscreen || has(STATE_MAXIMIZED);
            }
            (Interface::Toplevel, event::TOPLEVEL_CONFIGURE_BOUNDS) => {
                let w = args.int()?.max(0) as u32;
                let h = args.int()?.max(0) as u32;
                self.bounds = (w, h);
            }
            (Interface::Toplevel, event::TOPLEVEL_CLOSE) => self.quit = true,
            (Interface::XdgSurface, event::XDG_SURFACE_CONFIGURE) => {
                self.ack = Some(args.uint()?);
                let side = |new: u32, old: Option<u32>, default: u32, bound: u32| {
                    let fallback = || {
                        let limit = if bound == 0 { u32::MAX } else { bound };
                        old.unwrap_or(default.min(limit))
                    };
                    if new == 0 { fallback() } else { new }
                };
                let (w, h) = self.pending_size;
                let size = (
                    side(w, self.floating.map(|s| s.0), DEFAULT_SIZE.0, self.bounds.0),
                    side(h, self.floating.map(|s| s.1), DEFAULT_SIZE.1, self.bounds.1),
                );
                if self.window != Some(size) {
                    trace!("configured {}x{}", size.0, size.1);
                }
                self.window = Some(size);
                if !self.pending_fixed {
                    self.floating = Some(size);
                }
            }
            (Interface::FractionalScale, event::FRACTIONAL_SCALE_PREFERRED_SCALE) => {
                let scale = args.uint()?;
                if scale != 0 {
                    trace!("preferred scale {scale}/120");
                    self.preferred_fraction = Some(scale.min(MAX_SCALE * 120));
                }
            }
            (Interface::Surface, event::SURFACE_PREFERRED_BUFFER_SCALE) => {
                let scale = args.int()?;
                self.preferred_scale = Some(scale.clamp(1, MAX_SCALE as i32) as u32);
            }
            (Interface::Surface, event::SURFACE_ENTER | event::SURFACE_LEAVE) => {
                let id = args.uint()?;
                if let Some(o) = self.outputs.iter_mut().find(|o| o.global.id == id) {
                    o.entered = opcode == event::SURFACE_ENTER;
                }
            }
            (Interface::Output, event::OUTPUT_SCALE) => {
                let scale = args.int()?.clamp(1, MAX_SCALE as i32) as u32;
                if let Some(o) = self.outputs.iter_mut().find(|o| o.global.id == object) {
                    o.scale = scale;
                }
            }
            (Interface::Buffer, event::BUFFER_RELEASE) => {
                if let Some(b) = self.buffers.iter_mut().find(|b| b.id == object) {
                    b.busy = false;
                }
                // Do not sit on the memory of an outgrown buffer.
                if let Some(shown) = &self.shown {
                    self.destroy_stale_buffers(shown.picture.size.buffer);
                }
            }
            (Interface::Seat, event::SEAT_CAPABILITIES) => {
                self.capabilities(args.uint()?);
            }
            (Interface::Keyboard, _) => self.keyboard_event(e)?,
            (Interface::Pointer, _) => self.pointer_event(e)?,
            _ => {}
        }
        Ok(())
    }

    /// Creates an object of a global and returns it with the bound version.
    fn bind(&mut self, name: u32, interface: Interface, version: u32) -> Global {
        let id = self.objects.create(interface);
        self.conn
            .request(self.registry, request::REGISTRY_BIND)
            .uint(name)
            .string(interface.name())
            .uint(version)
            .uint(id);
        Global { name, id, version }
    }

    fn global(&mut self, name: u32, interface: &[u8], advertised: u32) {
        use Interface as I;
        // The interfaces we want, with the highest version we know how to use.
        let wanted = [
            (I::Compositor, 6),
            (I::Shm, 1),
            (I::WmBase, 6),
            (I::Seat, 8),
            (I::Output, 3),
            (I::DecorationManager, 1),
            (I::Viewporter, 1),
            (I::FractionalScaleManager, 1),
            (I::CursorShapeManager, 1),
        ];
        let Some(&(kind, supported)) = wanted
            .iter()
            .find(|(i, _)| i.name().as_bytes() == interface)
        else {
            return;
        };
        let version = advertised.min(supported);
        let taken = match kind {
            I::Compositor => self.globals.compositor.is_some(),
            I::Shm => self.globals.shm.is_some(),
            I::WmBase => self.globals.wm_base.is_some(),
            I::Seat => self.globals.seat.is_some(),
            I::DecorationManager => self.globals.decoration.is_some(),
            I::Viewporter => self.globals.viewporter.is_some(),
            I::FractionalScaleManager => self.globals.fractional.is_some(),
            I::CursorShapeManager => self.globals.cursor_shape.is_some(),
            _ => false,
        };
        if taken || version == 0 {
            return;
        }
        let global = Some(self.bind(name, kind, version));
        match kind {
            I::Compositor => self.globals.compositor = global,
            I::Shm => self.globals.shm = global,
            I::WmBase => self.globals.wm_base = global,
            I::Seat => self.globals.seat = global,
            I::DecorationManager => self.globals.decoration = global,
            I::Viewporter => self.globals.viewporter = global,
            I::FractionalScaleManager => self.globals.fractional = global,
            I::CursorShapeManager => self.globals.cursor_shape = global,
            _ => self.outputs.extend(global.map(|global| Output {
                global,
                scale: 1,
                entered: false,
            })),
        }
    }

    fn global_remove(&mut self, name: u32) {
        if let Some(i) = self.outputs.iter().position(|o| o.global.name == name) {
            let Global { id, version, .. } = self.outputs.remove(i).global;
            if version >= 3 {
                self.conn.request(id, request::OUTPUT_RELEASE);
                self.objects.destroy(id);
            }
        }
        if self.globals.seat.is_some_and(|s| s.name == name) {
            self.capabilities(0);
            self.globals.seat = None;
        }
    }

    /// Asks for a toplevel window, without content yet.
    fn create_window(&mut self) -> Result<(), Error> {
        let missing = |name| Error::Other(format!("the compositor lacks {name}"));
        let compositor = self
            .globals
            .compositor
            .ok_or_else(|| missing("wl_compositor"))?;
        self.globals.shm.ok_or_else(|| missing("wl_shm"))?;
        let wm_base = self.globals.wm_base.ok_or_else(|| missing("xdg_wm_base"))?;

        self.surface = self.objects.create(Interface::Surface);
        self.conn
            .request(compositor.id, request::COMPOSITOR_CREATE_SURFACE)
            .uint(self.surface);
        self.xdg_surface = self.objects.create(Interface::XdgSurface);
        self.conn
            .request(wm_base.id, request::WM_BASE_GET_XDG_SURFACE)
            .uint(self.xdg_surface)
            .uint(self.surface);
        self.toplevel = self.objects.create(Interface::Toplevel);
        self.conn
            .request(self.xdg_surface, request::XDG_SURFACE_GET_TOPLEVEL)
            .uint(self.toplevel);
        self.conn
            .request(self.toplevel, request::TOPLEVEL_SET_APP_ID)
            .string("rivvc");
        self.set_title();
        if let Some(manager) = self.globals.decoration {
            let id = self.objects.create(Interface::ToplevelDecoration);
            self.conn
                .request(
                    manager.id,
                    request::DECORATION_MANAGER_GET_TOPLEVEL_DECORATION,
                )
                .uint(id)
                .uint(self.toplevel);
            self.conn
                .request(id, request::TOPLEVEL_DECORATION_SET_MODE)
                .uint(DECORATION_SERVER_SIDE);
        }
        // A fractional scale is only usable with a viewport.
        if let (Some(viewporter), Some(fractional)) =
            (self.globals.viewporter, self.globals.fractional)
        {
            let viewport = self.objects.create(Interface::Viewport);
            self.conn
                .request(viewporter.id, request::VIEWPORTER_GET_VIEWPORT)
                .uint(viewport)
                .uint(self.surface);
            self.viewport = Some(viewport);
            let id = self.objects.create(Interface::FractionalScale);
            self.conn
                .request(
                    fractional.id,
                    request::FRACTIONAL_SCALE_MANAGER_GET_FRACTIONAL_SCALE,
                )
                .uint(id)
                .uint(self.surface);
        }
        self.conn.request(self.surface, request::SURFACE_COMMIT);
        trace!("globals bound");
        Ok(())
    }

    fn set_title(&mut self) {
        if self.toplevel == 0 {
            return;
        }
        let gone = self.is_empty();
        let file = self.selected().filter(|_| !gone);
        let file = file.and_then(|id| self.browser.as_ref()?.path_of(id));
        let title = file.map_or_else(
            || match gone {
                true => "no files left - rivvc".to_owned(),
                false => "rivvc".to_owned(),
            },
            |path| {
                // Keeps the title within a protocol message.
                let name = path.file_name().unwrap_or(path.as_os_str());
                let name = name.to_string_lossy();
                let name: String = name.chars().take(MAX_TITLE).collect();
                format!("{name} - rivvc")
            },
        );
        self.conn
            .request(self.toplevel, request::TOPLEVEL_SET_TITLE)
            .string(&title);
    }

    /// The browser shows another image than before.
    fn image_changed(&mut self) {
        let Some(browser) = &self.browser else {
            return;
        };
        // Started in the gallery, there may be none yet.
        if browser.has_image() {
            let image = browser.image();
            let of = Some((browser.current(), (image.width, image.height)));
            // A file that changed is looked at as before.
            if self.image_of != of {
                self.view.set_image(image.width, image.height);
                self.image_of = of;
            }
            self.image_serial += 1;
        }
        self.set_title();
    }

    /// Scale in 120ths: what the compositor prefers or, before it has said so,
    /// a guess from the outputs.
    fn scale(&self) -> u32 {
        let largest = |entered| {
            let on = self.outputs.iter().filter(|o| o.entered || !entered);
            on.map(|o| o.scale).max()
        };
        let guess = || largest(true).or_else(|| largest(false)).unwrap_or(1);
        if self.viewport.is_some() {
            return self.preferred_fraction.unwrap_or_else(|| guess() * 120);
        }
        // wl_surface.set_buffer_scale appeared in version 3.
        if self.globals.compositor.is_none_or(|c| c.version < 3) {
            return 120;
        }
        self.preferred_scale.unwrap_or_else(guess) * 120
    }

    fn target(&self) -> Result<Option<Size>, Error> {
        let Some(logical) = self.window else {
            return Ok(None);
        };
        let scale = u64::from(self.scale());
        // Rounded half away from zero, as fractional-scale asks.
        let side = |v: u32| {
            u32::try_from((u64::from(v) * scale + 60) / 120)
                .ok()
                .filter(|&v| (1..=MAX_SIDE).contains(&v))
                .ok_or_else(|| Error::Other(format!("unusable window size {logical:?}")))
        };
        Ok(Some(Size {
            logical,
            buffer: (side(logical.0)?, side(logical.1)?),
        }))
    }

    fn ack_configure(&mut self) {
        if let Some(serial) = self.ack.take() {
            self.conn
                .request(self.xdg_surface, request::XDG_SURFACE_ACK_CONFIGURE)
                .uint(serial);
        }
    }

    /// Commits a new frame if something changed and the compositor is ready.
    /// Returns true if it did.
    fn draw(&mut self) -> Result<bool, Error> {
        if self.browser.is_none() {
            return Ok(false);
        }
        let empty = self.is_empty();
        if self.gallery.active && !empty {
            return self.draw_gallery();
        }
        if !empty && let Some(browser) = &self.browser {
            // Back from the gallery, which stays up until the image is there.
            if !browser.has_image() && !browser.is_pending() {
                self.switch_mode(Mode::Gallery);
                self.show_message("no image could be decoded".into());
                return self.draw_gallery();
            }
            if !browser.has_image() || self.gallery.leaving && browser.is_pending() {
                return Ok(false);
            }
            self.gallery.leaving = false;
        }
        let Some(size) = self.target()? else {
            return Ok(false);
        };
        let (w, h) = size.buffer;
        let scale = self.scale();
        let ratio = f64::from(scale) / 120.0;
        if empty {
            // For the notice, even with the bar hidden.
            self.load_font();
        }
        let bar = if self.bar_visible() && !empty {
            self.bar_height(h, ratio)
        } else {
            0
        };
        let area = h - bar;
        self.view.set_window(w, area);
        let placement = self.view.placement();
        // Filtering a large image down without its levels takes many frames'
        // time. Once it has been seen, changes to the view do without the
        // filter until they arrive.
        let rough = !empty
            && self.view.zoom() < 0.5
            && self.browser.as_ref().is_some_and(Browser::levels_coming)
            && self.shown.as_ref().is_some_and(|s| {
                let s = s.picture;
                s.image == self.image_serial && (s.rough || s.placement != placement)
            });
        let next = Shown {
            picture: Picture {
                size,
                image: self.image_serial,
                frame: self.live_frame,
                placement,
                bar,
                top: match self.config.bar.position {
                    Position::Top => bar,
                    Position::Bottom => 0,
                },
                rough,
                checkerboard: !empty && self.config.viewer.checkerboard,
                empty,
            },
            // Until the font arrives, the bar's place is left blank.
            bar: if (bar > 0 || empty) && self.text.is_some() {
                self.bar_state()
            } else {
                None
            },
            sight: self.image_serial,
            seen: true,
            grid: None,
            listing: self.listing(),
        };
        if self.shown.as_ref() == Some(&next) {
            if self.ack.is_some() {
                self.ack_configure();
                self.conn.request(self.surface, request::SURFACE_COMMIT);
            }
            return Ok(false);
        }
        if self.frame.is_some() {
            return Ok(false);
        }
        let Some(index) = self.free_buffer(size.buffer)? else {
            return Ok(false);
        };
        let Some(browser) = &self.browser else {
            return Ok(false);
        };
        let buffer = &mut self.buffers[index];
        let picture = next.picture;
        if buffer.holds != Some(picture) {
            let start = if trace::enabled() { trace::now() } else { 0 };
            trace!("render start {w}x{area}, scale {scale}/120");
            if empty {
                let bg = self.config.background | 0xff00_0000;
                buffer.map.pixels_mut().fill(bg);
            } else {
                let levels = browser.levels().map_or(&[][..], |l| l.as_slice());
                let from = picture.top as usize * w as usize;
                let still = || {
                    let place = Placement {
                        antialias: picture.placement.antialias && !picture.rough,
                        ..picture.placement
                    };
                    (&**browser.image(), levels, place)
                };
                // That of another image is stopped before drawing.
                let live = self.live.as_ref();
                let live = live.and_then(|l| l.picture(&picture.placement, (w, area)));
                let (image, levels, place) =
                    live.map_or_else(still, |(image, place)| (image, &[][..], place));
                self.renderer.render(
                    image,
                    levels,
                    &place,
                    &mut buffer.map.pixels_mut()[from..],
                    w,
                    area,
                    Backdrop {
                        // The window itself is opaque.
                        color: self.config.background | 0xff00_0000,
                        checker: (picture.checkerboard)
                            .then(|| (CHECKER_SIDE * scale).div_ceil(120)),
                    },
                );
            }
            buffer.holds = Some(picture);
            buffer.grid = None;
            trace!(
                "render end {w}x{area}, {:.3} ms",
                (trace::now() - start) as f64 / 1e6
            );
        }
        if next.bar.is_none() && bar > 0 {
            let from = if picture.top == 0 { area } else { 0 };
            let (from, rows) = (from as usize * w as usize, bar as usize * w as usize);
            buffer.map.pixels_mut()[from..from + rows].fill(self.config.background | 0xff00_0000);
        }
        // The compositor already has this picture: only the bar differs.
        let bar_only = !empty && self.shown.as_ref().is_some_and(|s| s.picture == picture);
        let mut counted = false;
        if let Some(state) = &next.bar {
            let start = if trace::enabled() { trace::now() } else { 0 };
            if empty {
                self.draw_empty(index, state, ratio);
            } else {
                counted = self.draw_bar(index, state, bar, ratio);
            }
            trace!("bar drawn, {:.3} ms", (trace::now() - start) as f64 / 1e6);
        }

        if self
            .shown
            .as_ref()
            .is_some_and(|s| s.picture.empty != empty)
        {
            self.set_title();
        }
        let damage = if bar_only {
            let y = if picture.top == 0 { area } else { 0 };
            Damage::rows(y as i32, bar as i32)
        } else {
            Damage::ALL
        };
        self.tell(counted, next.listing);
        self.commit(index, size, scale, &[damage], next);
        Ok(true)
    }

    /// Hands buffer `index` to the compositor; it shows `next`.
    fn commit(&mut self, index: usize, size: Size, scale: u32, damage: &[Damage], next: Shown) {
        self.buffers[index].busy = true;
        let buffer = self.buffers[index].id;
        self.ack_configure();
        let surface = self.surface;
        if let Some(viewport) = self.viewport {
            self.conn
                .request(viewport, request::VIEWPORT_SET_DESTINATION)
                .int(size.logical.0 as i32)
                .int(size.logical.1 as i32);
        } else {
            let scale = scale / 120;
            if scale != self.buffer_scale {
                self.conn
                    .request(surface, request::SURFACE_SET_BUFFER_SCALE)
                    .int(scale as i32);
                self.buffer_scale = scale;
            }
        }
        self.conn
            .request(surface, request::SURFACE_ATTACH)
            .uint(buffer)
            .int(0)
            .int(0);
        // Damage in buffer pixels appeared in version 4; before it, everything.
        let buffers = self.globals.compositor.is_some_and(|c| c.version >= 4);
        let (request, damage) = if buffers {
            (request::SURFACE_DAMAGE_BUFFER, damage)
        } else {
            (request::SURFACE_DAMAGE, &[Damage::ALL][..])
        };
        for d in damage {
            self.conn
                .request(surface, request)
                .int(d.x)
                .int(d.y)
                .int(d.width)
                .int(d.height);
        }
        let frame = self.objects.create(Interface::Callback);
        self.conn
            .request(surface, request::SURFACE_FRAME)
            .uint(frame);
        self.frame = Some(frame);
        self.conn.request(surface, request::SURFACE_COMMIT);
        if self.shown.is_none() {
            trace!("first commit");
        }
        trace!(
            "commit {:?}",
            self.browser
                .as_ref()
                .map_or_else(Default::default, Browser::name)
        );
        self.shown = Some(next);
    }

    /// Destroys the released buffers that are not of `size`.
    fn destroy_stale_buffers(&mut self, size: (u32, u32)) {
        let (conn, objects) = (&mut self.conn, &mut self.objects);
        self.buffers.retain(|b| {
            let keep = b.busy || b.size == size;
            if !keep {
                conn.request(b.id, request::BUFFER_DESTROY);
                objects.destroy(b.id);
            }
            keep
        });
    }

    /// Index of a buffer of `size` that we may write to, creating one if
    /// needed.
    fn free_buffer(&mut self, size: (u32, u32)) -> Result<Option<usize>, Error> {
        self.destroy_stale_buffers(size);
        if let Some(i) = self.buffers.iter().position(|b| !b.busy) {
            return Ok(Some(i));
        }
        if self.buffers.iter().filter(|b| b.size == size).count() >= MAX_BUFFERS {
            return Ok(None);
        }
        let buffer = self.create_buffer(size)?;
        self.buffers.push(buffer);
        Ok(Some(self.buffers.len() - 1))
    }

    fn create_buffer(&mut self, (w, h): (u32, u32)) -> Result<Buffer, Error> {
        let io = |e| Error::Io("cannot create a shared memory buffer", e);
        let too_large = || Error::Other(format!("window of {w}x{h} pixels is too large"));
        let stride = w.checked_mul(4).ok_or_else(too_large)?;
        // The protocol counts bytes in a signed 32-bit integer.
        let len = stride
            .checked_mul(h)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(too_large)?;
        let shm = self.globals.shm.map_or(0, |g| g.id);
        let (fd, map) = Mapping::shared(len as usize).map_err(io)?;
        let pool = self.objects.create(Interface::ShmPool);
        self.conn
            .request(shm, request::SHM_CREATE_POOL)
            .uint(pool)
            .int(len);
        self.conn.send_fd(fd.as_fd()).map_err(io)?;
        let id = self.objects.create(Interface::Buffer);
        self.conn
            .request(pool, request::SHM_POOL_CREATE_BUFFER)
            .uint(id)
            .int(0)
            .int(w as i32)
            .int(h as i32)
            .int(stride as i32)
            .uint(WL_SHM_FORMAT_XRGB8888);
        // The buffer keeps the memory alive on the other side.
        self.conn.request(pool, request::SHM_POOL_DESTROY);
        self.objects.destroy(pool);
        Ok(Buffer {
            id,
            size: (w, h),
            map,
            holds: None,
            grid: None,
            busy: false,
        })
    }
}
