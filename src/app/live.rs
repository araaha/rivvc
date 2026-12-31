//! What goes on with the image shown: an animation plays, and an SVG document
//! is rendered at the size it is looked at. A thread of its own prepares the
//! pixels, for as long as the image is shown.

use std::fs::File;
use std::io::{Read, Write};
use std::ops::Range;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use rivvc::decode::anim::{self, Animation, Opened};
use rivvc::decode::{self, DecodeError, Image, SvgCanceller, SvgDocument};
use rivvc::view::{Orientation, Placement};

use super::App;

/// Frames prepared ahead, apart from the one the thread holds.
const AHEAD: usize = 2;
/// The view has to stay the same this long before SVG is rendered for it.
const SETTLE: Duration = Duration::from_millis(80);
/// Larger frames are not filtered when they are shown at less than half size.
const FILTERED_PIXELS: usize = 4 << 20;

/// A part of an SVG document rendered as if all of it were `full` pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Region {
    full: (u32, u32),
    x: Range<u32>,
    y: Range<u32>,
}

enum Command {
    /// Goes on from this frame, or the last one. What is sent from then on has
    /// the number, and counts as this play.
    Seek(u64, Option<usize>, u32),
    Render(Region),
}

struct Frame {
    image: Image,
    delay: Duration,
    index: usize,
    /// Complete plays before this one.
    play: u32,
    /// How often to play; `None` is forever.
    loops: Option<u32>,
    /// Of the latest `Command::Seek`.
    seek: u64,
}

enum Message {
    Frame(Frame),
    Document(SvgCanceller),
    Rendered(Region, Image),
}

/// The thread's side.
struct Worker {
    messages: SyncSender<Message>,
    commands: Receiver<Command>,
    /// Pixels no longer shown.
    used: Receiver<Vec<u32>>,
    wake: UnixStream,
}

/// Nobody listens any more.
struct Left;

impl Worker {
    fn send(&mut self, message: Message) -> Result<(), Left> {
        self.messages.send(message).map_err(|_| Left)?;
        // A full socket is readable.
        let _ = self.wake.write(&[0]);
        Ok(())
    }

    /// `size` is that of the image shown.
    fn run(mut self, path: &Path, size: (u32, u32), limit: usize) -> Result<(), DecodeError> {
        let mut head = Vec::new();
        File::open(path)?
            .take(decode::HEAD as u64)
            .read_to_end(&mut head)?;
        if decode::may_animate(&head) {
            let opened = anim::open(decode::read_file(path)?, limit).map_err(|e| e.error)?;
            return match opened {
                Opened::Animation(a) if (a.width(), a.height()) == size => self.play(a),
                _ => Ok(()),
            };
        }
        if decode::sniff(&head).is_none_or(|f| f == decode::Format::Svg)
            && decode::is_svg_file(path)?
        {
            let document = SvgDocument::open(&decode::read_file(path)?)?;
            if self.send(Message::Document(document.canceller())).is_ok() {
                self.render(&document);
            }
        }
        Ok(())
    }

    fn render(&mut self, document: &SvgDocument) {
        while let Ok(mut command) = self.commands.recv() {
            // Only the latest view counts.
            while let Ok(later) = self.commands.try_recv() {
                command = later;
            }
            let Command::Render(region) = command else {
                continue;
            };
            let (x, y) = (&region.x, &region.y);
            let (w, h) = (x.end - x.start, y.end - y.start);
            let image =
                document.render_region(region.full.0, region.full.1, x.start, y.start, w, h);
            // Without it, the image stays as blurred as it is.
            if let Ok(image) = image
                && self.send(Message::Rendered(region, image)).is_err()
            {
                return;
            }
        }
    }

    fn play(&mut self, mut animation: Animation) -> Result<(), DecodeError> {
        let (width, height) = (animation.width(), animation.height());
        let loops = animation.loops();
        let (mut index, mut play, mut seek) = (0, 0, 0);
        // Known once they have all been decoded.
        let mut count = None;
        loop {
            while let Ok(command) = self.commands.try_recv() {
                let Command::Seek(number, to, of) = command else {
                    continue;
                };
                let to = match to.or(count.map(|n: usize| n - 1)) {
                    Some(to) => to,
                    None => {
                        while animation.next_frame()?.is_some() {
                            index += 1;
                        }
                        count = Some(index);
                        index - 1
                    }
                };
                animation.rewind()?;
                for _ in 0..to {
                    animation.next_frame()?;
                }
                (index, seek, play) = (to, number, of);
            }
            let Some(frame) = animation.next_frame()? else {
                count = Some(index);
                if index < 2 {
                    return Ok(());
                }
                animation.rewind()?;
                index = 0;
                play += 1;
                continue;
            };
            let mut pixels = self.used.try_recv().unwrap_or_default();
            pixels.clear();
            pixels.extend_from_slice(frame.pixels);
            let frame = Frame {
                image: Image {
                    width,
                    height,
                    pixels,
                    opaque: frame.opaque,
                },
                delay: frame.delay,
                index,
                play,
                loops,
                seek,
            };
            index += 1;
            if self.send(Message::Frame(frame)).is_err() {
                return Ok(());
            }
        }
    }
}

struct Player {
    shown: Frame,
    next: Option<Frame>,
    /// When to show it.
    due: Instant,
    paused: bool,
    /// The user wants it to go on after the last play.
    again: bool,
    /// Counts the `Command::Seek`s; what was sent before the latest is stale.
    seek: u64,
    /// Show the next frame at once, although paused.
    step: bool,
}

impl Player {
    fn new(shown: Frame, now: Instant) -> Self {
        Self {
            due: now + shown.delay,
            shown,
            next: None,
            paused: false,
            again: false,
            seek: 0,
            step: false,
        }
    }

    /// `next` is of a play that is not to happen.
    fn finished(&self) -> bool {
        let next = self.next.as_ref();
        !self.again && next.is_some_and(|f| f.loops.is_some_and(|n| f.play >= n))
    }

    /// Shows the next frame if it is time. Returns the pixels of the last one
    /// if so.
    fn advance(&mut self, now: Instant) -> Option<Vec<u32>> {
        if !self.step {
            self.paused |= self.finished();
            if self.paused || now < self.due {
                return None;
            }
        }
        let next = self.next.take()?;
        self.step = false;
        // Late frames do not make the following ones hurry.
        self.due = (self.due + next.delay).max(now);
        Some(std::mem::replace(&mut self.shown, next).image.pixels)
    }

    fn deadline(&self) -> Option<Instant> {
        let waits = self.next.is_some() && (self.step || !self.paused && !self.finished());
        waits.then_some(self.due)
    }

    fn toggle(&mut self, now: Instant) {
        self.paused = !self.paused;
        if !self.paused {
            self.again |= self.finished();
            self.due = now;
        }
    }
}

struct Document {
    canceller: SvgCanceller,
    sharp: Option<(Region, Image)>,
    /// The latest one asked for.
    asked: Option<Region>,
    /// The view last seen, and when it counts as settled unless it does.
    view: Option<(Placement, Option<Instant>)>,
}

impl Drop for Document {
    fn drop(&mut self) {
        self.canceller.cancel();
    }
}

enum Kind {
    /// Nothing has come yet, and mostly nothing will.
    Unknown,
    Animation(Player),
    Document(Document),
}

pub(super) struct Live {
    path: PathBuf,
    kind: Kind,
    messages: Receiver<Message>,
    commands: mpsc::Sender<Command>,
    used: mpsc::Sender<Vec<u32>>,
}

impl Live {
    fn start(path: PathBuf, size: (u32, u32), limit: usize, wake: UnixStream) -> Option<Self> {
        let (messages_in, messages) = mpsc::sync_channel(AHEAD);
        let (commands, commands_out) = mpsc::channel();
        let (used, used_out) = mpsc::channel();
        let worker = Worker {
            messages: messages_in,
            commands: commands_out,
            used: used_out,
            wake,
        };
        // Whatever fails, the still image is there.
        let opened = path.clone();
        let run = move || drop(worker.run(&opened, size, limit));
        let thread = thread::Builder::new().name("rivvc-live".into());
        thread.spawn(run).ok()?;
        Some(Self {
            path,
            kind: Kind::Unknown,
            messages,
            commands,
            used,
        })
    }

    /// Takes in what the thread has sent, but only as many frames as needed.
    /// Returns true if there is something else to show.
    fn take(&mut self, now: Instant) -> bool {
        let mut changed = false;
        loop {
            if matches!(&self.kind, Kind::Animation(p) if p.next.is_some()) {
                return changed;
            }
            let Ok(message) = self.messages.try_recv() else {
                return changed;
            };
            match (message, &mut self.kind) {
                (Message::Frame(frame), Kind::Animation(player)) => {
                    if frame.seek == player.seek {
                        player.next = Some(frame);
                    } else {
                        let _ = self.used.send(frame.image.pixels);
                    }
                }
                (Message::Frame(frame), kind) => {
                    *kind = Kind::Animation(Player::new(frame, now));
                    changed = true;
                }
                (Message::Document(canceller), kind) => {
                    *kind = Kind::Document(Document {
                        canceller,
                        sharp: None,
                        asked: None,
                        view: None,
                    });
                }
                (Message::Rendered(region, image), Kind::Document(document)) => {
                    document.sharp = Some((region, image));
                    // It may be for a view that has been left since.
                    document.view = None;
                    changed = true;
                }
                (Message::Rendered(..), _) => {}
            }
        }
    }

    /// Has the view rendered once it has settled. `window` is the size of the
    /// area it is in, and `image` that of the image.
    fn sharpen(&mut self, view: Placement, window: (u32, u32), image: (u32, u32), now: Instant) {
        let Kind::Document(document) = &mut self.kind else {
            return;
        };
        match document.view {
            Some((seen, at)) if seen == view => {
                if at.is_none_or(|at| now < at) {
                    return;
                }
            }
            Some(_) => {
                document.view = Some((view, Some(now + SETTLE)));
                return;
            }
            None => {}
        }
        document.view = Some((view, None));
        let Some(visible) = visible(&view, window, 0) else {
            return;
        };
        let covered = |r: &Region| covers(r, &visible);
        let done = visible.full == image
            || document.sharp.as_ref().is_some_and(|(r, _)| covered(r))
            || document.asked.as_ref().is_some_and(covered);
        if done {
            return;
        }
        // Some more, for moving about.
        if let Some(region) = self::visible(&view, window, 4) {
            document.asked = Some(region.clone());
            let _ = self.commands.send(Command::Render(region));
        }
    }

    /// What to draw instead of the image, and where.
    pub(super) fn picture(
        &self,
        view: &Placement,
        window: (u32, u32),
    ) -> Option<(&Image, Placement)> {
        match &self.kind {
            Kind::Unknown => None,
            Kind::Animation(player) => {
                let image = &player.shown.image;
                let (long, shown) = (image.width.max(image.height), view.width.max(view.height));
                let rough = image.pixels.len() > FILTERED_PIXELS && shown * 2 < u64::from(long);
                let view = Placement {
                    antialias: view.antialias && !rough,
                    ..*view
                };
                Some((image, view))
            }
            Kind::Document(document) => {
                let (region, image) = document.sharp.as_ref()?;
                let visible = visible(view, window, 0)?;
                covers(region, &visible).then(|| (image, place(region, view)))
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match &self.kind {
            Kind::Unknown => None,
            Kind::Animation(player) => player.deadline(),
            Kind::Document(document) => document.view.and_then(|(_, at)| at),
        }
    }
}

fn covers(region: &Region, part: &Region) -> bool {
    let within = |a: &Range<u32>, b: &Range<u32>| a.start <= b.start && b.end <= a.end;
    region.full == part.full && within(&region.x, &part.x) && within(&region.y, &part.y)
}

/// Mirrors a range of `size` pixels.
fn mirror(range: Range<u32>, size: u32, flip: bool) -> Range<u32> {
    if flip {
        size - range.end..size - range.start
    } else {
        range
    }
}

/// The part of the image that `view` shows in a window, with `1 / margin` of the
/// window more on each side if that is not 0. `None` if there is none, or it is
/// too large to tell.
fn visible(view: &Placement, window: (u32, u32), margin: u32) -> Option<Region> {
    let axis = |at: i64, size: u64, window: u32| {
        let more = i64::from(window.checked_div(margin).unwrap_or(0));
        let end = i64::from(u32::try_from(size).ok()?);
        let range = (-at - more).clamp(0, end)..(i64::from(window) - at + more).clamp(0, end);
        (range.start < range.end).then_some((range.start as u32..range.end as u32, size as u32))
    };
    let (x, width) = axis(view.x, view.width, window.0)?;
    let (y, height) = axis(view.y, view.height, window.1)?;
    let Orientation {
        transpose,
        flip_x,
        flip_y,
    } = view.orientation;
    let (x, y) = (mirror(x, width, flip_x), mirror(y, height, flip_y));
    Some(if transpose {
        Region {
            full: (height, width),
            x: y,
            y: x,
        }
    } else {
        Region {
            full: (width, height),
            x,
            y,
        }
    })
}

/// Where a region of the image that `view` places goes.
fn place(region: &Region, view: &Placement) -> Placement {
    let Orientation {
        transpose,
        flip_x,
        flip_y,
    } = view.orientation;
    let (x, y) = (region.x.clone(), region.y.clone());
    let ((x, y), (width, height)) = if transpose {
        ((y, x), (region.full.1, region.full.0))
    } else {
        ((x, y), region.full)
    };
    let (x, y) = (mirror(x, width, flip_x), mirror(y, height, flip_y));
    Placement {
        x: view.x + i64::from(x.start),
        y: view.y + i64::from(y.start),
        width: u64::from(x.end - x.start),
        height: u64::from(y.end - y.start),
        ..*view
    }
}

impl App {
    /// Starts, plays and stops. To be called before drawing.
    pub(super) fn live_tick(&mut self) {
        if self.gallery.active || self.is_empty() {
            self.live = None;
            self.live_for = 0;
            return;
        }
        if self.live_for != self.image_serial {
            // Another image, which has to be seen first.
            self.live = None;
            if !self.image_on_screen() || self.is_renaming() {
                return;
            }
            self.live_for = self.image_serial;
            let limit = usize::try_from(self.config.viewer.memory_limit)
                .map_or(usize::MAX, |mb| mb.saturating_mul(1 << 20));
            if let (Some(browser), Ok(wake)) = (&self.browser, self.wake.1.try_clone()) {
                let image = browser.image();
                let size = (image.width, image.height);
                self.live = Live::start(browser.path().to_path_buf(), size, limit, wake);
            }
            return;
        }
        let now = Instant::now();
        let (Some(live), Some(browser)) = (&mut self.live, &self.browser) else {
            return;
        };
        let mut changed = live.take(now);
        if matches!(live.kind, Kind::Unknown) && live.path != browser.path() {
            // Renamed, maybe before it was opened.
            self.live = None;
            self.live_for = 0;
            return;
        }
        match &mut live.kind {
            // No faster than the compositor shows them.
            Kind::Animation(player) if self.frame.is_none() => {
                if let Some(old) = player.advance(now) {
                    let _ = live.used.send(old);
                    changed = true;
                    // The time until the one after is known only with it.
                    live.take(now);
                }
            }
            Kind::Document(_) => {
                if let Some(shown) = &self.shown {
                    let p = shown.picture;
                    let (w, h) = p.size.buffer;
                    let image = (browser.image().width, browser.image().height);
                    live.sharpen(p.placement, (w, h - p.bar), image, now);
                }
            }
            _ => {}
        }
        self.live_frame += u64::from(changed);
    }

    pub(super) fn live_deadline(&self) -> Option<Instant> {
        let live = self.live.as_ref()?;
        // The next frame callback wakes us otherwise.
        let waits = self.frame.is_none() || matches!(live.kind, Kind::Document(_));
        live.deadline().filter(|_| waits)
    }

    fn player(&mut self) -> Option<&mut Player> {
        let kind = self.live.as_mut().map(|l| &mut l.kind);
        match kind {
            Some(Kind::Animation(player)) => Some(player),
            _ => None,
        }
    }

    pub(super) fn toggle_animation(&mut self) {
        if let Some(player) = self.player() {
            player.toggle(Instant::now());
        } else {
            self.show_message("not an animation".into());
        }
    }

    pub(super) fn step_frame(&mut self, forward: bool) {
        let Some(player) = self.player() else {
            self.show_message("not an animation".into());
            return;
        };
        player.paused = true;
        // The last step is still to come.
        if player.step {
            return;
        }
        player.step = true;
        if forward {
            return;
        }
        player.seek += 1;
        let to = player.shown.index.checked_sub(1);
        // Before the first frame comes the last one of the play before.
        let play = player.shown.play.saturating_sub(u32::from(to.is_none()));
        let command = Command::Seek(player.seek, to, play);
        let stale = player.next.take();
        if let Some(live) = &mut self.live {
            // Before making room for the thread to go on.
            let _ = live.commands.send(command);
            if let Some(frame) = stale {
                let _ = live.used.send(frame.image.pixels);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(index: usize, play: u32, loops: Option<u32>) -> Frame {
        Frame {
            image: Image {
                width: 1,
                height: 1,
                pixels: vec![index as u32],
                opaque: true,
            },
            delay: Duration::from_millis(100),
            index,
            play,
            loops,
            seek: 0,
        }
    }

    #[test]
    fn frames_follow_their_delays_until_the_last_play() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut p = Player::new(frame(0, 0, Some(1)), t);
        assert_eq!(p.deadline(), None, "nothing to show yet");
        p.next = Some(frame(1, 0, Some(1)));
        assert_eq!(p.deadline(), Some(ms(100)));
        assert_eq!(p.advance(ms(99)), None);
        assert_eq!(p.advance(ms(105)), Some(vec![0]));
        assert_eq!(p.due, ms(200), "no drift");
        p.next = Some(frame(0, 1, Some(1)));
        assert_eq!((p.advance(ms(300)), p.deadline()), (None, None));
        assert!(p.paused && p.shown.index == 1);
        // Asked to go on, it does.
        p.toggle(ms(400));
        assert!(p.advance(ms(400)).is_some());
        p.next = Some(frame(1, 1, Some(1)));
        assert!(p.advance(ms(900)).is_some());
        assert_eq!(p.due, ms(900), "late frames are not caught up with");
    }

    #[test]
    fn regions_are_placed_where_the_view_shows_them() {
        let (w, h) = (1000, 600);
        for n in 0..8 {
            let orientation = Orientation {
                transpose: n & 1 != 0,
                flip_x: n & 2 != 0,
                flip_y: n & 4 != 0,
            };
            let view = Placement {
                x: -300,
                y: 20,
                width: w,
                height: h,
                orientation,
                antialias: true,
            };
            let seen = visible(&view, (200, 100), 0).unwrap();
            let more = visible(&view, (200, 100), 4).unwrap();
            assert!(covers(&more, &seen) && !covers(&seen, &more));
            let p = place(&seen, &view);
            assert_eq!((p.x, p.y, p.width, p.height), (0, 20, 200, 80), "{n}");
            let p = place(&more, &view);
            assert_eq!((p.x, p.y, p.width, p.height), (-50, 20, 300, 105), "{n}");
        }
        let away = Placement {
            x: 500,
            y: 0,
            width: 10,
            height: 10,
            orientation: Orientation::default(),
            antialias: true,
        };
        assert_eq!(visible(&away, (200, 100), 0), None);
    }
}
