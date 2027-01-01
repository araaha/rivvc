//! The gallery: moving the cursor, drawing the grid and keeping its thumbnails
//! coming.

use std::collections::{HashMap, HashSet};
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use rivvc::action::{Action, Direction, Mode};
use rivvc::bar::Position;
use rivvc::browse::Browser;
use rivvc::config::{Config, ThumbnailBackground};
use rivvc::decode::Image;
use rivvc::gallery::paint::{self, Style, Thumb, Tile};
use rivvc::gallery::{Layout, Rect};
use rivvc::thumb::{self, Background, Item, Scheduler};

use super::{App, Damage, Picture, Shown, Size};
use crate::trace::{self, trace};
use crate::wl::request;

/// Tells the cells of the gallery from the images of the viewer, which are
/// numbered from one, where what is on screen is identified.
const CELL: u64 = 1 << 63;

/// What the grid of a frame depends on, apart from the cells themselves.
#[derive(Clone, Copy, PartialEq)]
struct Key {
    size: Size,
    bar: u32,
    top: u32,
    /// Top of the first cell.
    origin: i64,
    scroll: u64,
    columns: usize,
}

/// The grid as drawn into a buffer.
#[derive(PartialEq)]
pub(super) struct Frame {
    key: Key,
    tiles: Vec<Tile>,
}

impl Frame {
    /// The cells that differ, if only cells do.
    fn changed<'a>(&'a self, old: &'a Frame) -> Option<impl Iterator<Item = &'a Tile>> {
        let same = self.key == old.key
            && self.tiles.len() == old.tiles.len()
            && (self.tiles.iter().zip(&old.tiles)).all(|(a, b)| a.rect == b.rect);
        same.then(|| {
            let pairs = self.tiles.iter().zip(&old.tiles);
            pairs.filter(|(a, b)| a != b).map(|(a, _)| a)
        })
    }
}

pub(super) struct Gallery {
    pub active: bool,
    /// Gone back to the viewer, which has not drawn yet.
    pub leaving: bool,
    /// Side of a thumbnail in logical pixels.
    size: u32,
    scroll: u64,
    scheduler: Option<Scheduler>,
    /// It could not be started.
    broken: bool,
    /// `Browser::revision` of the list the scheduler has.
    listed: Option<u64>,
    background: Background,
    /// The thumbnails at the size shown: source and result, by id. The source
    /// is only told apart, so that it can be evicted.
    scaled: HashMap<u64, (Weak<Image>, Arc<Image>)>,
    /// The side they were scaled to fit.
    side: u32,
    cursor: usize,
    direction: thumb::Direction,
    /// Every visible thumbnail was there in the last frame.
    complete: bool,
    /// The cells a page further on, to be scaled before they are scrolled to.
    ahead: std::ops::Range<usize>,
}

impl Gallery {
    pub fn new(config: &Config) -> Self {
        Self {
            active: false,
            leaving: false,
            size: config.thumbnails.size,
            scroll: 0,
            scheduler: None,
            broken: false,
            listed: None,
            background: Background::Off,
            scaled: HashMap::new(),
            side: 0,
            cursor: 0,
            direction: thumb::Direction::Forward,
            complete: false,
            ahead: 0..0,
        }
    }

    pub fn fd(&self) -> RawFd {
        self.scheduler.as_ref().map_or(-1, Scheduler::fd)
    }

    pub fn scheduler(&self) -> Option<&Scheduler> {
        self.scheduler.as_ref()
    }

    /// Clears the wakeup; `draw` asks for what it needs.
    pub fn take(&self) {
        if let Some(scheduler) = &self.scheduler {
            scheduler.take();
        }
    }

    /// Starts the scheduler if need be and brings its list up to date.
    fn sync(&mut self, config: &Config, browser: &Browser) -> Option<&Scheduler> {
        if self.scheduler.is_none() && !self.broken {
            let t = &config.thumbnails;
            let scheduler = Scheduler::new(thumb::Config {
                cache_dir: thumb::default_dir(),
                cache_limit_mb: t.cache_limit,
                memory_limit_mb: t.memory_limit,
                background: self.background,
            });
            match scheduler {
                Ok(scheduler) => self.scheduler = Some(scheduler),
                Err(e) => {
                    rivvc::errln!("rivvc: no thumbnails: {e}");
                    self.broken = true;
                }
            }
        }
        let scheduler = self.scheduler.as_ref()?;
        if self.listed != Some(browser.revision()) {
            self.listed = Some(browser.revision());
            let item = |&id: &u64| {
                Some(Item {
                    id,
                    path: browser.path_of(id)?.to_path_buf(),
                })
            };
            scheduler.set_items(browser.order().ids().iter().filter_map(item).collect());
        }
        Some(scheduler)
    }

    fn set_background(&mut self, background: Background) {
        if let Some(scheduler) = &self.scheduler
            && self.background != background
        {
            self.background = background;
            scheduler.set_background(background);
        }
    }

    /// Bytes of the scaled thumbnails.
    fn scaled_bytes(&self) -> usize {
        self.scaled
            .values()
            .map(|(_, to)| bytes(to.width, to.height))
            .sum()
    }

    /// Scales what is in memory of the next page, so that scrolling there only
    /// has to draw.
    fn prepare(&mut self, browser: &Browser, budget: usize) {
        let Some(scheduler) = &self.scheduler else {
            return;
        };
        let ids = browser.order().ids();
        let end = self.ahead.end.min(ids.len());
        let mut wanted = Vec::new();
        let mut jobs = Vec::new();
        let mut used = self.scaled_bytes();
        for &id in ids.get(self.ahead.start.min(end)..end).unwrap_or_default() {
            if let Some(source) = scheduler.get(id)
                && !(self.scaled.get(&id)).is_some_and(|(from, _)| is_of(from, &source))
            {
                let size = paint::shown_size((source.width, source.height), self.side);
                used = used.saturating_add(bytes(size.0, size.1));
                if used > budget {
                    break;
                }
                wanted.push(id);
                jobs.push((source, size));
            }
        }
        let shrunk = paint::shrink_all(&jobs);
        for ((id, (source, _)), image) in wanted.into_iter().zip(jobs).zip(shrunk) {
            self.scaled.insert(id, (Arc::downgrade(&source), image));
        }
    }

    /// The thumbnails of the cells `visible`.
    fn tiles(
        &mut self,
        browser: &Browser,
        layout: &Layout,
        visible: std::ops::Range<usize>,
        side: u32,
        budget: usize,
    ) -> Vec<Tile> {
        if self.side != side {
            self.side = side;
            self.scaled.clear();
        }
        let order = browser.order();
        let ids = order.ids().get(visible.clone()).unwrap_or_default();
        let scheduler = self.scheduler.as_ref();
        let mut jobs = Vec::new();
        let mut wanted = Vec::new();
        let mut tiles = Vec::with_capacity(ids.len());
        for (position, &id) in visible.zip(ids) {
            let thumb = match scheduler.and_then(|s| s.get(id)) {
                Some(source) => match self.scaled.get(&id) {
                    Some((from, to)) if is_of(from, &source) => Thumb::Image(to.clone()),
                    _ => {
                        let size = paint::shown_size((source.width, source.height), side);
                        wanted.push((tiles.len(), id));
                        jobs.push((source, size));
                        Thumb::Loading
                    }
                },
                None if browser.is_bad(id) || scheduler.is_some_and(|s| s.is_failed(id)) => {
                    Thumb::Failed
                }
                None if scheduler.is_some_and(|s| s.is_on_demand(id)) => Thumb::OnDemand,
                None => Thumb::Loading,
            };
            tiles.push(Tile {
                rect: layout.cell_rect(position),
                thumb,
                selected: order.cursor() == Some(position),
                marked: order.is_marked(id),
            });
        }
        let shrunk = paint::shrink_all(&jobs);
        for (((tile, id), (source, _)), image) in wanted.into_iter().zip(jobs).zip(shrunk) {
            tiles[tile].thumb = Thumb::Image(image.clone());
            self.scaled.insert(id, (Arc::downgrade(&source), image));
        }
        // Other pages are kept for going back and forth, while there is room.
        if self.scaled_bytes() > budget {
            let ids: HashSet<u64> = ids.iter().copied().collect();
            self.scaled.retain(|id, _| ids.contains(id));
        }
        tiles
    }
}

fn is_of(from: &Weak<Image>, source: &Arc<Image>) -> bool {
    std::ptr::eq(from.as_ptr(), Arc::as_ptr(source))
}

fn bytes(width: u32, height: u32) -> usize {
    (width as usize * height as usize).saturating_mul(size_of::<u32>())
}

/// The whole of a cell is in the grid area.
fn in_sight(rect: &Rect, width: u32, height: u32) -> bool {
    rect.x >= 0
        && rect.y >= 0
        && rect.x + i64::from(rect.w) <= i64::from(width)
        && rect.y + i64::from(rect.h) <= i64::from(height)
}

impl App {
    /// Bytes of scaled thumbnails to keep beyond the visible ones.
    fn scaled_budget(&self) -> usize {
        let mb = self.config.thumbnails.memory_limit;
        usize::try_from(mb.saturating_mul(1 << 20)).unwrap_or(usize::MAX)
    }

    pub(super) fn mode(&self) -> Mode {
        if self.gallery.active {
            Mode::Gallery
        } else {
            Mode::Viewer
        }
    }

    /// Identifies what commands would act on: the image of the viewer, or the
    /// cell with the cursor.
    pub(super) fn sight_id(&self) -> u64 {
        match &self.browser {
            Some(browser) if self.gallery.active => {
                browser.order().cursor_id().map_or(0, |id| CELL | id)
            }
            _ => self.image_serial,
        }
    }

    /// The file under the cursor, or of the image shown.
    pub(super) fn selected(&self) -> Option<u64> {
        let browser = self.browser.as_ref()?;
        if self.gallery.active {
            browser.order().cursor_id()
        } else {
            Some(browser.current())
        }
    }

    /// No file is left to show.
    pub(super) fn is_empty(&self) -> bool {
        self.browser.as_ref().is_some_and(|b| {
            if self.gallery.active {
                b.count() == 0
            } else {
                b.is_gone()
            }
        })
    }

    pub(super) fn switch_mode(&mut self, mode: Mode) {
        let gallery = mode == Mode::Gallery;
        let Some(browser) = &mut self.browser else {
            return;
        };
        if self.gallery.active == gallery {
            return;
        }
        browser.order_mut().end_visual(true);
        if gallery {
            browser.enter_gallery();
            self.gallery.active = true;
            self.gallery.leaving = false;
            // Even with the bar hidden, for the room to keep for it.
            self.load_font();
            self.drop_drag();
            self.set_title();
        } else {
            let changed = browser.leave_gallery();
            self.gallery.active = false;
            self.gallery.leaving = true;
            self.gallery.scaled.clear();
            if changed {
                self.image_changed();
            } else {
                self.set_title();
            }
        }
    }

    /// Returns false for what is the same as in the viewer.
    pub(super) fn gallery_act(&mut self, action: &Action, count: Option<u32>) -> bool {
        let times = count.unwrap_or(1);
        let signed = isize::try_from(times).unwrap_or(isize::MAX);
        match *action {
            Action::Move(Direction::Left) => self.step(-signed),
            Action::Move(Direction::Right) => self.step(signed),
            Action::Move(Direction::Up) => self.move_cursor(|l, at| l.move_rows(at, -signed)),
            Action::Move(Direction::Down) => self.move_cursor(|l, at| l.move_rows(at, signed)),
            Action::PageUp => self.turn_page(|l, at| l.move_pages(at, -signed)),
            Action::PageDown => self.turn_page(|l, at| l.move_pages(at, signed)),
            Action::HalfPageUp => self.turn_page(|l, at| l.move_half_pages(at, -signed)),
            Action::HalfPageDown => self.turn_page(|l, at| l.move_half_pages(at, signed)),
            Action::RowStart => self.move_cursor(|l, at| l.row_start(at)),
            Action::RowEnd => self.move_cursor(|l, at| l.row_end(at)),
            Action::Next => self.step(signed),
            Action::Previous => self.step(-signed),
            Action::Skip(n) => self.step((n as isize).saturating_mul(signed)),
            // A count is the position, from one.
            Action::First | Action::Last => {
                let at = count.map(|n| n.saturating_sub(1) as usize);
                let end = if *action == Action::First {
                    0
                } else {
                    usize::MAX
                };
                self.move_cursor(|_, _| at.unwrap_or(end));
            }
            Action::ThumbLarger | Action::ThumbSmaller => {
                let larger = *action == Action::ThumbLarger;
                for _ in 0..times.min(paint::SIZES.len() as u32) {
                    self.gallery.size = paint::step_size(self.gallery.size, larger);
                }
            }
            // Only for an image.
            Action::Pan(_)
            | Action::PagePan(_)
            | Action::ZoomIn
            | Action::ZoomOut
            | Action::ActualSize
            | Action::Scale(_)
            | Action::Center
            | Action::RotateLeft
            | Action::RotateRight
            | Action::FlipHorizontal
            | Action::FlipVertical
            | Action::ToggleAntialiasing
            | Action::ToggleCheckerboard
            | Action::ToggleAnimation
            | Action::FrameNext
            | Action::FramePrevious
            | Action::Slideshow
            | Action::Alternate => {}
            _ => return false,
        }
        true
    }

    pub(super) fn step(&mut self, by: isize) {
        self.move_cursor(|_, at| at.saturating_add_signed(by));
    }

    fn move_cursor(&mut self, to: impl FnOnce(&Layout, usize) -> usize) {
        let Some(layout) = self.grid() else {
            return;
        };
        let Some(browser) = &mut self.browser else {
            return;
        };
        let order = browser.order_mut();
        if let Some(at) = order.cursor() {
            order.set_cursor(to(&layout, at));
        }
    }

    /// Moves the cursor and the grid together, so that it stays where it is on
    /// screen.
    fn turn_page(&mut self, to: impl FnOnce(&Layout, usize) -> usize) {
        let mut moved = 0;
        self.move_cursor(|layout, at| {
            let to = to(layout, at);
            moved = layout.cell_rect(to).y - layout.cell_rect(at).y;
            to
        });
        self.gallery.scroll = self.gallery.scroll.saturating_add_signed(moved);
    }

    /// The grid as it would be drawn now.
    pub(super) fn grid(&mut self) -> Option<Layout> {
        let size = self.target().ok()??;
        let ratio = f64::from(self.scale()) / 120.0;
        let room = self.bar_room(size.buffer.1, ratio);
        let count = self.browser.as_ref()?.count();
        Some(self.layout(size.buffer, room, ratio, count))
    }

    fn gallery_bar(&mut self, height: u32, ratio: f64) -> u32 {
        if self.bar_visible() {
            self.bar_height(height, ratio)
        } else {
            0
        }
    }

    /// Height of the bar, and of what is kept clear for it. That is the same
    /// without the bar, so that showing it does not move the cells.
    fn bar_room(&mut self, height: u32, ratio: f64) -> (u32, u32) {
        match self.gallery_bar(height, ratio) {
            0 => (0, self.hidden_bar_height(height, ratio)),
            bar => (bar, bar),
        }
    }

    /// The grid in a buffer of `w` by `h`, from below a bar at the top on.
    fn layout(
        &self,
        (w, h): (u32, u32),
        (bar, room): (u32, u32),
        ratio: f64,
        count: usize,
    ) -> Layout {
        let (top, hidden) = match self.config.bar.position {
            Position::Top => (bar, room - bar),
            Position::Bottom => (0, 0),
        };
        let viewport = Rect {
            x: 0,
            y: hidden.into(),
            w,
            h: h - room,
        };
        let cell = self.gallery.size + 2 * paint::BORDER;
        let scroll = self.gallery.scroll;
        Layout::new(viewport, cell, paint::PADDING, ratio, count, scroll).within(-i64::from(top), h)
    }

    /// Prepares thumbnails: all the time in the gallery, and in the viewer only
    /// while it has nothing else to do, so that no image waits for them. To be
    /// called after `draw`, never before the first frame.
    pub(super) fn thumbnails_tick(&mut self) {
        let budget = self.scaled_budget();
        let Some(browser) = &mut self.browser else {
            return;
        };
        if self.shown.is_none() {
            return;
        }
        let gallery = &mut self.gallery;
        let quiet = !gallery.active && browser.is_quiet();
        if !gallery.active && !quiet && gallery.scheduler.is_none() {
            return;
        }
        if gallery.sync(&self.config, browser).is_none() {
            return;
        }
        if gallery.active || quiet {
            let fresh = browser.take_fresh();
            if let Some(scheduler) = &gallery.scheduler {
                for (id, image, stamp) in fresh {
                    scheduler.offer(id, image, stamp);
                }
            }
        }
        if !gallery.active
            && let Some(scheduler) = &gallery.scheduler
        {
            // Nothing is visible, so all of it is background work.
            let at = browser.position();
            scheduler.set_view(thumb::View {
                visible: at..at,
                cursor: at,
                direction: thumb::Direction::Forward,
            });
        }
        let background = match self.config.thumbnails.background {
            _ if !gallery.active && !quiet => Background::Off,
            ThumbnailBackground::Folder => Background::Folder,
            ThumbnailBackground::Nearby => Background::Nearby,
            ThumbnailBackground::Off => Background::Off,
        };
        gallery.set_background(background);
        if gallery.active && gallery.complete {
            gallery.prepare(browser, budget);
        }
    }

    /// `draw` for the gallery with files in it.
    pub(super) fn draw_gallery(&mut self) -> Result<bool, super::Error> {
        let Some(size) = self.target()? else {
            return Ok(false);
        };
        let (w, h) = size.buffer;
        let scale = self.scale();
        let ratio = f64::from(scale) / 120.0;
        let room = self.bar_room(h, ratio);
        let bar = room.0;
        let area = h - bar;
        let top = match self.config.bar.position {
            Position::Top => bar,
            Position::Bottom => 0,
        };
        let Some(browser) = &self.browser else {
            return Ok(false);
        };
        let Some(cursor) = browser.order().cursor() else {
            return Ok(false);
        };
        let mut layout = self.layout((w, h), room, ratio, browser.count());
        let scroll = layout.scroll_to_show(cursor);
        self.gallery.scroll = scroll;
        layout = self.layout((w, h), room, ratio, browser.count());

        if cursor != self.gallery.cursor {
            self.gallery.direction = if cursor > self.gallery.cursor {
                thumb::Direction::Forward
            } else {
                thumb::Direction::Backward
            };
            self.gallery.cursor = cursor;
        }
        let visible = layout.visible();
        let page = visible.len();
        let ahead = match self.gallery.direction {
            thumb::Direction::Forward => visible.end..visible.end + page,
            thumb::Direction::Backward => visible.start.saturating_sub(page)..visible.start,
        };
        self.gallery.ahead = ahead;
        let direction = self.gallery.direction;
        if let Some(scheduler) = self.gallery.sync(&self.config, browser) {
            scheduler.set_view(thumb::View {
                visible: visible.clone(),
                cursor,
                direction,
            });
        }
        // A cell's side, less its border.
        let side = paint::image_side(layout.cell_rect(0).w, ratio);
        let budget = self.scaled_budget();
        let tiles = self.gallery.tiles(browser, &layout, visible, side, budget);
        let complete = tiles.iter().all(|t| t.thumb != Thumb::Loading);
        let seen = (tiles.iter()).any(|t| t.selected && t.thumb != Thumb::Loading);
        let frame = Rc::new(Frame {
            key: Key {
                size,
                bar,
                top,
                origin: layout.cell_rect(0).y,
                scroll,
                columns: layout.columns(),
            },
            tiles,
        });
        let next = Shown {
            picture: Picture {
                size,
                image: 0,
                frame: 0,
                placement: self.view.placement(),
                bar,
                top,
                rough: false,
                checkerboard: false,
                empty: false,
            },
            bar: if bar > 0 && self.text.is_some() {
                self.bar_state()
            } else {
                None
            },
            sight: self.sight_id(),
            seen,
            grid: Some(frame.clone()),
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

        let start = if trace::enabled() { trace::now() } else { 0 };
        let style = self.style();
        let buffer = &mut self.buffers[index];
        buffer.holds = None;
        let stride = w as usize;
        let pixels =
            &mut buffer.map.pixels_mut()[top as usize * stride..][..area as usize * stride];
        let mut painted = 0;
        match buffer.grid.as_deref().and_then(|old| frame.changed(old)) {
            Some(changed) => {
                for tile in changed {
                    paint::paint_tile(pixels, w, tile, &style, ratio);
                    painted += 1;
                }
            }
            None => {
                paint::paint(pixels, w, &frame.tiles, &style, ratio);
                painted = frame.tiles.len();
            }
        }
        buffer.grid = Some(frame.clone());
        if next.bar.is_none() && bar > 0 {
            let from = if top == 0 { area } else { 0 };
            let (from, rows) = (from as usize * stride, bar as usize * stride);
            buffer.map.pixels_mut()[from..from + rows].fill(self.config.background | 0xff00_0000);
        }
        let mut told = false;
        if let Some(state) = &next.bar {
            told = self.draw_bar(index, state, bar, ratio);
        }
        // Without the count, every marked cell has to be in sight.
        let seen = |t: &&Tile| t.marked && in_sight(&t.rect, w, area);
        let marks = self.browser.as_ref().map_or(0, |b| b.order().mark_count());
        told |= frame.tiles.iter().filter(seen).count() == marks;
        trace!(
            "gallery render {painted} cells, {:.3} ms",
            (trace::now().saturating_sub(start)) as f64 / 1e6
        );

        // What differs from the frame the compositor has.
        let old = self
            .shown
            .as_ref()
            .and_then(|s| Some((s, s.grid.as_deref()?)));
        let damage = match old.and_then(|(s, grid)| Some((s, frame.changed(grid)?))) {
            Some((shown, changed)) => {
                let mut damage: Vec<Damage> = changed
                    .map(|t| {
                        let y = t.rect.y.max(0);
                        let end = (t.rect.y + i64::from(t.rect.h)).min(area.into());
                        Damage {
                            x: t.rect.x as i32,
                            y: (y + i64::from(top)) as i32,
                            width: t.rect.w as i32,
                            height: (end - y).max(0) as i32,
                        }
                    })
                    .collect();
                if shown.bar != next.bar {
                    let y = if top == 0 { area } else { 0 };
                    damage.push(Damage::rows(y as i32, bar as i32));
                }
                damage
            }
            None => vec![Damage::ALL],
        };
        if self.shown.as_ref().is_some_and(|s| s.sight != next.sight) {
            self.set_title();
        }
        let was_complete = std::mem::replace(&mut self.gallery.complete, complete);
        self.tell(told, next.listing);
        self.commit(index, size, scale, &damage, next);
        if complete && !was_complete {
            trace!("gallery page complete");
        }
        Ok(true)
    }

    fn style(&self) -> Style {
        let g = &self.config.gallery;
        Style {
            background: g.background.unwrap_or(self.config.background),
            selected: g.selected,
            border: g.border,
            mark: g.mark,
            placeholder: g.placeholder,
            failed: g.failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clipped_cell_is_not_in_sight() {
        let cell = |x, y| Rect { x, y, w: 10, h: 10 };
        assert!(in_sight(&cell(0, 0), 10, 10));
        for (x, y) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            assert!(!in_sight(&cell(x, y), 10, 10), "{x} {y}");
        }
    }
}
