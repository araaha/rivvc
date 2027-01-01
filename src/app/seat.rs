//! The keyboard and the pointer, and doing what they ask for.

use std::time::Instant;

use rivvc::action::{Action, Direction, ScaleMode};
use rivvc::browse::Nav;
use rivvc::keymap::{Key, Match};
use rivvc::order::model::Model;
use rivvc::view;

use super::{App, Error, Global, MAX_KEYMAP_SIZE};
use crate::input::{self, Wheel};
use crate::trace::trace;
use crate::wl::conn::Event;
use crate::wl::shm::Mapping;
use crate::wl::wire::Args;
use crate::wl::{Interface, event, request};
use crate::xkb;

const CAPABILITY_POINTER: u32 = 1;
const CAPABILITY_KEYBOARD: u32 = 2;
const PRESSED: u32 = 1;
const BTN_LEFT: u32 = 0x110;
const BTN_MIDDLE: u32 = 0x112;
const AXIS_VERTICAL: u32 = 0;
const SHAPE_DEFAULT: u32 = 1;
const SHAPE_GRABBING: u32 = 17;

pub(super) struct Pointer {
    id: u32,
    /// `wp_cursor_shape_device_v1`, if the compositor has the protocol.
    shape: Option<u32>,
    /// Serial of the latest enter.
    serial: u32,
    /// Logical position on the surface.
    at: (f64, f64),
    /// The middle button is down.
    dragging: bool,
    wheel: Wheel,
}

/// Steps along each axis: -1 is left or up.
fn step(direction: Direction) -> (i32, i32) {
    match direction {
        Direction::Left => (-1, 0),
        Direction::Right => (1, 0),
        Direction::Up => (0, -1),
        Direction::Down => (0, 1),
    }
}

pub(super) fn view_mode(mode: ScaleMode) -> view::Mode {
    match mode {
        ScaleMode::Optimal => view::Mode::Optimal,
        ScaleMode::Fit => view::Mode::Fit,
        ScaleMode::Fill => view::Mode::Fill,
        ScaleMode::Width => view::Mode::Width,
        ScaleMode::Height => view::Mode::Height,
    }
}

/// `wl_fixed`: 24.8 bits.
fn fixed(args: &mut Args) -> Result<f64, Error> {
    Ok(f64::from(args.int()?) / 256.0)
}

impl App {
    pub(super) fn capabilities(&mut self, capabilities: u32) {
        let Some(seat) = self.globals.seat else {
            return;
        };
        self.keyboard_capability(seat, capabilities & CAPABILITY_KEYBOARD != 0);
        self.pointer_capability(seat, capabilities & CAPABILITY_POINTER != 0);
    }

    fn keyboard_capability(&mut self, seat: Global, present: bool) {
        if present && self.keyboard.is_none() {
            let id = self.objects.create(Interface::Keyboard);
            self.conn
                .request(seat.id, request::SEAT_GET_KEYBOARD)
                .uint(id);
            self.keyboard = Some(id);
        } else if !present && let Some(id) = self.keyboard.take() {
            if seat.version >= 3 {
                self.conn.request(id, request::KEYBOARD_RELEASE);
            }
            self.objects.destroy(id);
            self.keymap = None;
            self.xkb = None;
            self.repeat.cancel();
            self.engine.clear();
        }
    }

    fn pointer_capability(&mut self, seat: Global, present: bool) {
        if present && self.pointer.is_none() {
            let id = self.objects.create(Interface::Pointer);
            self.conn
                .request(seat.id, request::SEAT_GET_POINTER)
                .uint(id);
            self.pointer = Some(Pointer {
                id,
                shape: None,
                serial: 0,
                at: (0.0, 0.0),
                dragging: false,
                wheel: Wheel::default(),
            });
        } else if !present && let Some(pointer) = self.pointer.take() {
            if let Some(shape) = pointer.shape {
                self.conn
                    .request(shape, request::CURSOR_SHAPE_DEVICE_DESTROY);
                self.objects.destroy(shape);
            }
            if seat.version >= 3 {
                self.conn.request(pointer.id, request::POINTER_RELEASE);
            }
            self.objects.destroy(pointer.id);
        }
    }

    /// Sets the cursor over the window, if the compositor can do it by name.
    fn set_cursor(&mut self, shape: u32) {
        let Some(manager) = self.globals.cursor_shape else {
            return;
        };
        let Some(pointer) = &mut self.pointer else {
            return;
        };
        let device = *pointer.shape.get_or_insert_with(|| {
            let id = self.objects.create(Interface::CursorShapeDevice);
            self.conn
                .request(manager.id, request::CURSOR_SHAPE_MANAGER_GET_POINTER)
                .uint(id)
                .uint(pointer.id);
            id
        });
        self.conn
            .request(device, request::CURSOR_SHAPE_DEVICE_SET_SHAPE)
            .uint(pointer.serial)
            .uint(shape);
    }

    pub(super) fn keyboard_event(&mut self, e: Event) -> Result<(), Error> {
        let mut args = Args::new(&e.body);
        match e.header.opcode {
            event::KEYBOARD_KEYMAP => {
                let format = args.uint()?;
                let size = args.uint()?;
                self.xkb = None;
                // 1 is xkb_v1, the only format with text in it.
                self.keymap = e.fd.filter(|_| format == 1).map(|fd| (fd, size));
            }
            event::KEYBOARD_LEAVE => {
                self.repeat.cancel();
                self.engine.clear();
            }
            event::KEYBOARD_MODIFIERS => {
                let _serial = args.uint()?;
                self.modifiers = xkb::Modifiers {
                    depressed: args.uint()?,
                    latched: args.uint()?,
                    locked: args.uint()?,
                    group: args.uint()?,
                };
                if let Some(k) = &mut self.xkb {
                    k.update(self.modifiers);
                }
            }
            event::KEYBOARD_KEY => {
                let _serial = args.uint()?;
                let _time = args.uint()?;
                let key = args.uint()?;
                if args.uint()? == PRESSED {
                    self.key_press(key);
                } else {
                    self.repeat.release(key);
                }
            }
            event::KEYBOARD_REPEAT_INFO => {
                let rate = args.int()?;
                let delay = args.int()?;
                self.repeat.set_info(rate, delay);
            }
            _ => {}
        }
        Ok(())
    }

    fn key_press(&mut self, key: u32) {
        self.load_keymap();
        let Some(xkb) = &self.xkb else {
            return;
        };
        let input = xkb.input(key, self.modifiers);
        trace!("key {key} pressed, sym {:#x}", input.sym);
        if input::is_modifier(input.sym) {
            return;
        }
        let now = Instant::now();
        self.message = None;
        // 'y', also with Caps Lock.
        let yes = matches!(input.sym, 0x59 | 0x79) && !input.mods.ctrl && !input.mods.alt;
        if self.answer(yes) {
            self.repeat.cancel();
            self.repeating = None;
            return self.engine.clear();
        }
        self.sight.key(!self.engine.pending().is_empty());
        let matches = self.engine.feed(&self.config.keys, self.mode(), input, now);
        // What the key did by itself is repeated by holding it, without the
        // count unless that says where to go.
        let repeating = matches
            .last()
            .filter(|_| self.engine.pending().is_empty())
            .map(|m| {
                (
                    m.action.clone(),
                    m.count.filter(|_| m.action.counts_places()),
                )
            });
        match &repeating {
            Some(_) => self.repeat.press(key, now),
            None => self.repeat.cancel(),
        }
        self.repeating = repeating;
        self.run(matches);
    }

    fn run(&mut self, matches: Vec<Match>) {
        for m in matches {
            self.act(&m.action, m.count);
        }
    }

    /// Runs an ambiguous binding that has waited long enough. To be called once
    /// all input received has been handled.
    pub(super) fn keys_tick(&mut self) {
        let now = Instant::now();
        if self.engine.deadline().is_some_and(|at| now >= at) {
            let mode = self.mode();
            let matches = self.engine.timeout(&self.config.keys, mode, now);
            self.run(matches);
        }
    }

    /// Acts on a due key repeat. To be called once all input received has been
    /// handled, so that a release stops it first.
    pub(super) fn repeat_tick(&mut self) {
        let Some(key) = self.repeat.tick(Instant::now()) else {
            return;
        };
        let Some((action, count)) = self.repeating.clone() else {
            return;
        };
        // Going on before the last image, or the last move of the cursor, was
        // seen would only pile up work, and act on what nobody has seen.
        let seen = if self.gallery.active {
            self.frame.is_none()
        } else {
            action.is_view() || self.image_on_screen()
        };
        if !seen {
            return;
        }
        let action = match action {
            // Already there: the same key may lead back.
            Action::SwitchMode(mode) if mode == self.mode() => match self.way_back(key) {
                Some(action) => action,
                None => return self.repeat.cancel(),
            },
            Action::Exec(ref exec) => {
                // It was told once if nothing is left.
                if self.is_empty() {
                    return self.repeat.cancel();
                }
                // As if typed again, but only once it would not be refused.
                self.sight.key(false);
                if !self.can_exec(exec) {
                    return;
                }
                action
            }
            action => action,
        };
        self.act(&action, count);
    }

    /// What `key` does by itself in the present mode, if that is to switch to
    /// another one.
    fn way_back(&self, key: u32) -> Option<Action> {
        let input = self.xkb.as_ref()?.input(key, self.modifiers);
        let key = Key::from_input(input)?;
        let action = self.config.keys.get(self.mode(), &[key])?;
        matches!(action, Action::SwitchMode(mode) if *mode != self.mode()).then(|| action.clone())
    }

    /// The image to show has been drawn, and the compositor wants the next
    /// frame.
    pub(super) fn image_on_screen(&self) -> bool {
        self.browser.as_ref().is_some_and(|b| !b.is_pending())
            && self
                .shown
                .as_ref()
                .is_some_and(|s| s.picture.image == self.image_serial)
            && self.frame.is_none()
    }

    pub(super) fn navigate(&mut self, nav: Nav) {
        if self.browser.as_mut().is_some_and(|b| b.navigate(nav)) {
            self.image_changed();
        }
    }

    /// Changes to the view show up in the next `draw`. A count moves that many
    /// files, pans or zooms that many steps, or is the position for `first` and
    /// `last`; other actions ignore it.
    fn act(&mut self, action: &Action, count: Option<u32>) {
        // Keys received along with the one that quits.
        if self.quit || self.wait_for_rename(action) {
            return;
        }
        if self.gallery.active && self.gallery_act(action, count) {
            return;
        }
        let times = count.unwrap_or(1);
        // Keeps a silly count from stalling us.
        let steps = times.min(view::ZOOM_STEPS.len() as u32);
        let signed = isize::try_from(times).unwrap_or(isize::MAX);
        let at = count.map(|n| Nav::At(n.saturating_sub(1) as usize));
        match *action {
            Action::Quit => self.quit = true,
            Action::ToggleFullscreen => self.toggle_fullscreen(),
            Action::Next => self.navigate(count.map_or(Nav::Next, |_| Nav::Skip(signed))),
            Action::Previous => {
                self.navigate(count.map_or(Nav::Previous, |_| Nav::Skip(-signed)));
            }
            Action::First => self.navigate(at.unwrap_or(Nav::First)),
            Action::Last => self.navigate(at.unwrap_or(Nav::Last)),
            Action::Skip(n) => self.navigate(Nav::Skip((n as isize).saturating_mul(signed))),
            Action::Pan(d) => {
                let (dx, dy) = step(d);
                (0..steps).for_each(|_| self.view.pan(dx, dy));
            }
            Action::PagePan(d) => {
                let (dx, dy) = step(d);
                (0..steps).for_each(|_| self.view.pan_page(dx, dy));
            }
            Action::ZoomIn => (0..steps).for_each(|_| self.view.zoom_in()),
            Action::ZoomOut => (0..steps).for_each(|_| self.view.zoom_out()),
            Action::ActualSize => self.view.set_mode(view::Mode::Actual),
            Action::Scale(mode) => self.view.set_mode(view_mode(mode)),
            Action::Center => self.view.centre(),
            Action::RotateRight => self.view.rotate_90(),
            Action::RotateLeft => self.view.rotate_270(),
            Action::FlipHorizontal => self.view.flip_horizontal(),
            Action::FlipVertical => self.view.flip_vertical(),
            Action::ToggleAntialiasing => self.view.toggle_antialias(),
            Action::Exec(ref exec) => self.exec(exec),
            Action::ToggleBar => self.toggle_bar(),
            Action::Cancel => {
                self.message = None;
                if let Some(browser) = &mut self.browser {
                    browser.order_mut().end_visual(false);
                    if self.gallery.active {
                        browser.reorder(Model::cancel_cut);
                    }
                }
            }
            Action::ToggleMark
            | Action::MarkNext
            | Action::UnmarkPrevious
            | Action::MarkRange
            | Action::InvertMarks
            | Action::UnmarkAll
            | Action::NextMarked
            | Action::PreviousMarked
            | Action::VisualSelect => self.mark_act(action, count),
            Action::Remove => self.remove_from_list(),
            Action::PrintQuit => self.print_quit(),
            Action::SwitchMode(mode) => self.switch_mode(mode),
            Action::Cut
            | Action::PasteAfter
            | Action::PasteBefore
            | Action::Nudge(_)
            | Action::MoveToPosition
            | Action::MoveToStart
            | Action::MoveToEnd
            | Action::Swap
            | Action::Sort
            | Action::Undo
            | Action::Redo => self.order_act(action, count),
            Action::WriteOrder => self.write_order(),
            Action::Reload => self.reload(),
            Action::Alternate => self.alternate(),
            Action::Slideshow => self.toggle_slideshow(),
            Action::ToggleCheckerboard => {
                let on = &mut self.config.viewer.checkerboard;
                *on = !*on;
            }
            Action::ToggleAnimation => self.toggle_animation(),
            // Only in the gallery.
            Action::Move(_)
            | Action::PageUp
            | Action::PageDown
            | Action::HalfPageUp
            | Action::HalfPageDown
            | Action::RowStart
            | Action::RowEnd
            | Action::ThumbLarger
            | Action::ThumbSmaller => {}
            Action::FrameNext => self.step_frame(true),
            Action::FramePrevious => self.step_frame(false),
        }
    }

    fn toggle_fullscreen(&mut self) {
        let on = !self.fullscreen_asked.unwrap_or(self.fullscreen);
        self.fullscreen_asked = Some(on);
        if !on {
            self.conn
                .request(self.toplevel, request::TOPLEVEL_UNSET_FULLSCREEN);
        } else {
            // No output: the compositor chooses.
            self.conn
                .request(self.toplevel, request::TOPLEVEL_SET_FULLSCREEN)
                .uint(0);
        }
    }

    /// Buffer pixels per logical one, along each axis.
    fn pixel_ratio(&self) -> (f64, f64) {
        self.shown.as_ref().map_or((1.0, 1.0), |s| {
            let s = s.picture;
            let ratio = |b: u32, l: u32| f64::from(b) / f64::from(l);
            (
                ratio(s.size.buffer.0, s.size.logical.0),
                ratio(s.size.buffer.1, s.size.logical.1),
            )
        })
    }

    /// Ends a drag of the image.
    pub(super) fn drop_drag(&mut self) {
        if self
            .pointer
            .as_mut()
            .is_some_and(|p| std::mem::take(&mut p.dragging))
        {
            self.set_cursor(SHAPE_DEFAULT);
        }
    }

    pub(super) fn pointer_event(&mut self, e: Event) -> Result<(), Error> {
        let (sx, sy) = self.pixel_ratio();
        // Without frames every scroll event stands alone.
        let framed = self.globals.seat.is_some_and(|s| s.version >= 5);
        // The part of the window the bar leaves free, in buffer pixels.
        let area = self.shown.as_ref().map_or((0.0, f64::INFINITY), |s| {
            let p = s.picture;
            let top = f64::from(p.top);
            (top, top + f64::from(p.size.buffer.1 - p.bar))
        });
        // The gallery has no use for the mouse.
        let ignore = self.gallery.active
            && !matches!(e.header.opcode, event::POINTER_ENTER | event::POINTER_LEAVE);
        let Some(pointer) = &mut self.pointer else {
            return Ok(());
        };
        if ignore {
            pointer.wheel = Wheel::default();
            return Ok(());
        }
        let mut args = Args::new(&e.body);
        match e.header.opcode {
            event::POINTER_ENTER => {
                pointer.serial = args.uint()?;
                let _surface = args.uint()?;
                pointer.at = (fixed(&mut args)?, fixed(&mut args)?);
                pointer.dragging = false;
                self.set_cursor(SHAPE_DEFAULT);
            }
            event::POINTER_LEAVE => {
                pointer.dragging = false;
                pointer.wheel = Wheel::default();
            }
            event::POINTER_MOTION => {
                let _time = args.uint()?;
                let at = (fixed(&mut args)?, fixed(&mut args)?);
                let old = std::mem::replace(&mut pointer.at, at);
                if pointer.dragging {
                    self.view.drag((at.0 - old.0) * sx, (at.1 - old.1) * sy);
                }
            }
            event::POINTER_BUTTON => {
                let _serial = args.uint()?;
                let _time = args.uint()?;
                let button = args.uint()?;
                let pressed = args.uint()? == PRESSED;
                if pressed {
                    trace!("button {button:#x} pressed");
                }
                if button == BTN_MIDDLE {
                    pointer.dragging = pressed;
                    self.set_cursor(if pressed {
                        SHAPE_GRABBING
                    } else {
                        SHAPE_DEFAULT
                    });
                } else if button == BTN_LEFT && pressed {
                    let x = pointer.at.0;
                    let shown = self.shown.as_ref();
                    let width = shown.map(|s| f64::from(s.picture.size.logical.0));
                    let on_image = (area.0..area.1).contains(&(pointer.at.1 * sy));
                    let width = width.filter(|_| on_image);
                    if let Some(action) = width.and_then(|w| input::click(x, w)) {
                        self.act(&action, None);
                    }
                }
            }
            event::POINTER_AXIS => {
                let _time = args.uint()?;
                if args.uint()? == AXIS_VERTICAL {
                    pointer.wheel.axis(fixed(&mut args)?);
                    if !framed {
                        self.scroll(sx, sy);
                    }
                }
            }
            event::POINTER_FRAME => self.scroll(sx, sy),
            event::POINTER_AXIS_STOP => {
                let _time = args.uint()?;
                if args.uint()? == AXIS_VERTICAL {
                    pointer.wheel.stop();
                }
            }
            event::POINTER_AXIS_DISCRETE => {
                if args.uint()? == AXIS_VERTICAL {
                    pointer.wheel.discrete(args.int()?);
                }
            }
            event::POINTER_AXIS_VALUE120 => {
                if args.uint()? == AXIS_VERTICAL {
                    pointer.wheel.value120(args.int()?);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Zooms at the pointer by what the wheel moved.
    fn scroll(&mut self, sx: f64, sy: f64) {
        let Some(pointer) = &mut self.pointer else {
            return;
        };
        let steps = pointer.wheel.frame();
        let (x, y) = (pointer.at.0 * sx, pointer.at.1 * sy);
        for _ in 0..steps.unsigned_abs() {
            // Scrolling up zooms in.
            if steps < 0 {
                self.view.zoom_in_at(x, y);
            } else {
                self.view.zoom_out_at(x, y);
            }
        }
    }

    /// Compiles the keymap received last, if that is still to be done.
    pub(super) fn load_keymap(&mut self) {
        let Some((fd, size)) = self.keymap.take() else {
            return;
        };
        let map = if size <= MAX_KEYMAP_SIZE {
            Mapping::private(&fd, size as usize)
        } else {
            Err(std::io::Error::other("too large"))
        };
        match map {
            Ok(map) => self.xkb = xkb::Keyboard::new(map.bytes()),
            Err(e) => rivvc::errln!("rivvc: cannot map the keymap: {e}"),
        }
        match &mut self.xkb {
            Some(k) => k.update(self.modifiers),
            None => rivvc::errln!("rivvc: no usable keymap, keys will not work"),
        }
    }
}
