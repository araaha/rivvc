//! Follows what happens to the files in the folder, and the slideshow.

use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rivvc::browse::Nav;
use rivvc::watch::{Changes, Watcher};

use super::{App, Async};

#[derive(Default)]
pub(super) struct Watching {
    watcher: Option<Watcher>,
    /// One has been asked for since the last `stop`.
    started: bool,
    /// Counts them, to know the latest.
    serial: u64,
}

impl Watching {
    pub(super) fn fd(&self) -> i32 {
        self.watcher.as_ref().map_or(-1, Watcher::fd)
    }
}

/// The slideshow, when it is on.
#[derive(Default)]
pub(super) struct Slide {
    /// `App::image_serial` of the image that is on screen, and when it has been
    /// there for long enough.
    due: Option<(u64, Instant)>,
    /// The image there was no way on from.
    stuck: Option<u64>,
}

impl App {
    /// Starts watching, once there is something on screen. Listing the folder
    /// takes a while, so another thread does.
    pub(super) fn watch(&mut self) {
        if self.watching.started || self.shown.is_none() || self.is_renaming() {
            return;
        }
        let Some(browser) = &self.browser else {
            return;
        };
        self.watching.started = true;
        let Some(dir) = browser.watched() else {
            return;
        };
        let known = browser.known_names();
        self.watching.serial += 1;
        let serial = self.watching.serial;
        let Some(sender) = self.sender() else {
            return;
        };
        let start = move || {
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                &dir
            };
            sender.send(Async::Watching(serial, Watcher::new(dir, known)));
        };
        let worker = thread::Builder::new().name("rivvc-watch".into());
        if let Err(e) = worker.spawn(start) {
            self.not_watching(&e);
        }
    }

    fn not_watching(&mut self, e: &io::Error) {
        self.notify(format!("changes to the folder are not followed: {e}"));
    }

    /// Stops until the next `watch`, which finds out what happened meanwhile.
    pub(super) fn unwatch(&mut self) {
        self.watching.watcher = None;
        self.watching.started = false;
        self.watching.serial += 1;
    }

    pub(super) fn watching(&mut self, serial: u64, watcher: io::Result<Watcher>) {
        if serial != self.watching.serial {
            return;
        }
        match watcher {
            Ok(watcher) => {
                self.watching.watcher = Some(watcher);
                // What changed before it started may not make it readable.
                self.folder_changed();
            }
            Err(e) => self.not_watching(&e),
        }
    }

    pub(super) fn is_watching(&self) -> bool {
        self.watching.watcher.is_some()
    }

    /// The watcher is readable.
    pub(super) fn folder_changed(&mut self) {
        let Some(watcher) = &mut self.watching.watcher else {
            return;
        };
        match watcher.read() {
            Ok(Some(changes)) => self.apply(&changes),
            Ok(None) => {}
            Err(e) => {
                self.watching.watcher = None;
                self.not_watching(&e);
            }
        }
    }

    fn apply(&mut self, changes: &Changes) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        let applied = browser.apply(changes);
        let ordered = applied.list && !browser.order().is_natural();
        if let Some(scheduler) = self.gallery.scheduler() {
            for &id in &applied.modified {
                scheduler.invalidate(id);
            }
        }
        if applied.image {
            self.image_changed();
        } else if applied.list {
            // The name may be another.
            self.set_title();
        }
        if ordered {
            self.save_order();
        }
        if changes.gone {
            self.watching.watcher = None;
            self.notify("the folder is gone".into());
        }
    }

    pub(super) fn reload(&mut self) {
        let Some(id) = self.selected() else {
            return;
        };
        if let Some(scheduler) = self.gallery.scheduler() {
            scheduler.invalidate(id);
        }
        if self.browser.as_mut().is_some_and(|b| b.reload(id)) {
            self.image_changed();
        }
    }

    pub(super) fn alternate(&mut self) {
        if self.browser.as_mut().is_some_and(|b| b.alternate()) {
            self.image_changed();
        }
    }

    pub(super) fn toggle_slideshow(&mut self) {
        self.slide = match self.slide {
            Some(_) => None,
            None => Some(Slide::default()),
        };
        let on = if self.slide.is_some() { "on" } else { "off" };
        self.show_message(format!("slideshow {on}"));
    }

    /// Goes on to the next image when it is time, after the last one to the
    /// first. To be called once all input received has been handled.
    pub(super) fn slide_tick(&mut self) {
        if self.slide.is_none() || self.gallery.active || self.is_renaming() {
            return;
        }
        // The time counts from when the image is on screen.
        if !self.image_on_screen() {
            return;
        }
        let now = Instant::now();
        let again = now + Duration::from_secs(self.config.viewer.slideshow_delay);
        let serial = self.image_serial;
        let (Some(slide), Some(browser)) = (&mut self.slide, &self.browser) else {
            return;
        };
        match slide.due {
            Some((image, at)) if image == serial => {
                if now < at {
                    return;
                }
            }
            _ => {
                slide.due = Some((serial, again));
                return;
            }
        }
        slide.due = Some((serial, again));
        // Broken files may be all that follows.
        let last = browser.position() + 1 >= browser.count();
        let nav = if last || slide.stuck == Some(serial) {
            slide.stuck = None;
            Nav::First
        } else {
            slide.stuck = Some(serial);
            Nav::Next
        };
        self.navigate(nav);
    }

    pub(super) fn slide_deadline(&self) -> Option<Instant> {
        if self.gallery.active || self.is_renaming() || !self.image_on_screen() {
            return None;
        }
        let (_, at) = self.slide.as_ref()?.due?;
        Some(at)
    }
}
