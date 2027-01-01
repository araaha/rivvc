//! Marking files, and what else acts on the marked ones.

use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;

use rivvc::action::Action;
use rivvc::browse::{Browser, Nav};

use super::{App, exec::Listing};

/// The position of the file the user is on: the cursor of the gallery, or the
/// image of the viewer, which is nowhere once it has been removed.
fn position(browser: &Browser, gallery: bool) -> Option<usize> {
    if gallery {
        browser.order().cursor()
    } else {
        browser.order().position_of(browser.current())
    }
}

/// The ids of the marked files, or else of `current`.
fn targets(browser: &Browser, current: Option<u64>) -> Vec<u64> {
    let order = browser.order();
    let ids = order.ids().iter().copied();
    let mut targets: Vec<u64> = ids.filter(|&id| order.is_marked(id)).collect();
    if targets.is_empty() {
        targets.extend(current.filter(|&id| order.name(id).is_some()));
    }
    targets
}

impl App {
    /// Notes what the frame about to be committed tells about the marks.
    /// `shown` is whether it shows them; that there are none needs no showing.
    pub(super) fn tell(&mut self, shown: bool, listing: Listing) {
        let none = self
            .browser
            .as_ref()
            .is_some_and(|b| b.order().mark_count() == 0);
        self.told = (shown || none).then_some(listing);
    }

    /// Gone back to the viewer, but the gallery is still on screen while the
    /// image under its cursor loads: the current one is not what is seen.
    /// Says so if it is, for what would act on that one to leave off.
    pub(super) fn behind_gallery(&mut self) -> bool {
        let behind = self.gallery.leaving && self.browser.as_ref().is_some_and(Browser::is_pending);
        if behind {
            self.show_message("not done: another image is loading".into());
        }
        behind
    }

    pub(super) fn mark_act(&mut self, action: &Action, count: Option<u32>) {
        let on_current = matches!(
            action,
            Action::ToggleMark
                | Action::MarkRange
                | Action::MarkNext
                | Action::UnmarkPrevious
                | Action::VisualSelect
        );
        if on_current && self.behind_gallery() {
            return;
        }
        let gallery = self.gallery.active;
        let Some(browser) = &mut self.browser else {
            return;
        };
        let Some(at) = position(browser, gallery) else {
            return;
        };
        let pending = !gallery && browser.is_pending();
        let times = count.unwrap_or(1) as usize;
        let len = browser.count();
        let order = browser.order_mut();
        if *action == Action::VisualSelect {
            if order.is_visual() {
                order.end_visual(true);
            } else if !pending {
                order.start_visual(at);
            }
            return;
        }
        if matches!(action, Action::NextMarked | Action::PreviousMarked) {
            let forward = *action == Action::NextMarked;
            let Some(to) = order.marked_beyond(at, forward, times) else {
                return;
            };
            if gallery {
                order.set_cursor(to);
            } else {
                self.navigate(Nav::At(to));
            }
            return;
        }
        // Any other change to the marks ends the selection, keeping it.
        let selecting = order.is_visual();
        order.end_visual(true);
        match action {
            Action::ToggleMark => {
                let marked = order.is_marked(order.ids()[at]);
                order.set_mark(at, !marked);
                order.set_anchor(at);
            }
            Action::MarkRange => {
                if !order.mark_range(at) {
                    self.show_message("no range: mark a file first".into());
                }
            }
            Action::InvertMarks => order.invert_marks(),
            Action::UnmarkAll => {
                order.clear_marks();
            }
            // The next file is not on screen yet, so this one is still.
            Action::MarkNext | Action::UnmarkPrevious if !pending => {
                let forward = *action == Action::MarkNext;
                let n = times.min(len);
                for i in 0..n {
                    // Unmarking undoes marking: it goes back first.
                    let p = if forward {
                        Some(at + i).filter(|&p| p < len)
                    } else {
                        at.checked_sub(i + 1)
                    };
                    if let Some(p) = p {
                        let marked = order.is_marked(order.ids()[p]);
                        order.set_mark(p, forward && (selecting || !marked));
                        order.set_anchor(p);
                    }
                }
                let by = if forward { n as isize } else { -(n as isize) };
                if gallery {
                    self.step(by);
                } else {
                    self.navigate(Nav::Skip(by));
                }
            }
            _ => {}
        }
    }

    /// Drops the marked files, or the current one, from the list, until that is
    /// undone. Nothing is done to them on disk.
    pub(super) fn remove_from_list(&mut self) {
        if self.behind_gallery() {
            return;
        }
        let current = self.selected();
        let Some(browser) = &mut self.browser else {
            return;
        };
        let gone = targets(browser, current);
        let gone: Vec<usize> = gone.into_iter().map(|id| id as usize).collect();
        if browser.drop_files(&gone) {
            self.image_changed();
        }
    }

    /// Writes the paths of the marked files, or of the current one, as they are
    /// to stdout, one per line, and quits.
    pub(super) fn print_quit(&mut self) {
        if self.behind_gallery() {
            return;
        }
        let current = self.selected();
        self.quit = true;
        let Some(browser) = &self.browser else {
            return;
        };
        let mut out = Vec::new();
        for id in targets(browser, current) {
            if let Some(path) = browser.path_of(id) {
                out.extend_from_slice(path.as_os_str().as_bytes());
                out.push(b'\n');
            }
        }
        let mut stdout = io::stdout().lock();
        if let Err(e) = stdout.write_all(&out).and_then(|()| stdout.flush()) {
            rivvc::errln!("rivvc: cannot write to stdout: {e}");
        }
    }
}
