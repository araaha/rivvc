//! Running external commands without blocking.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;

use rivvc::action::Exec;
use rivvc::browse::Browser;
use rivvc::thumb::Stamp;

use super::{App, Async};

/// Which files are marked: changes to the marks, and to the list.
pub(super) type Listing = (u64, u64);

/// What the user can see, to keep commands off anything else. Images, and the
/// cells of the gallery, are told apart by `App::sight_id`; zero is none.
#[derive(Default)]
pub(super) struct Sight {
    /// That of the latest frame the compositor has shown.
    seen: u64,
    /// The one seen when the pending keys were typed; zero if it changed
    /// between them.
    typed: u64,
    /// The marks that frame told all of, if it did, and the same when typed.
    seen_marks: Option<Listing>,
    typed_marks: Option<Listing>,
}

impl Sight {
    /// A frame showing `image` has been presented. `marks` is what it showed
    /// to be marked: the count, or every marked cell, or that nothing is.
    pub fn presented(&mut self, image: u64, marks: Option<Listing>) {
        self.seen = image;
        self.seen_marks = marks;
    }

    /// A key has arrived, which `continues` a pending sequence or starts one.
    pub fn key(&mut self, continues: bool) {
        if !continues {
            self.typed = self.seen;
            self.typed_marks = self.seen_marks;
            return;
        }
        if self.typed != self.seen {
            self.typed = 0;
        }
        if self.typed_marks != self.seen_marks {
            self.typed_marks = None;
        }
    }

    /// The keys were typed with `image`, the current one, on screen.
    fn allows(&self, image: u64) -> bool {
        image != 0 && self.typed == image
    }
}

/// Why a command may not run now: it would act on a file that is not the one
/// the user sees or is heading for, or, with `marks` given for a command that
/// takes `{files}`, on other files than were shown as marked.
fn refusal(
    sight: &Sight,
    image: u64,
    marks: Option<Listing>,
    pending: bool,
    gone: bool,
) -> Option<&'static str> {
    if gone {
        Some("not run: no file left")
    } else if pending {
        Some("not run: another image is loading")
    } else if !sight.allows(image) {
        Some("not run: the image was not on screen yet")
    } else if marks.is_some_and(|m| sight.typed_marks != Some(m)) {
        Some("not run: the marked files were not shown yet")
    } else {
        None
    }
}

/// What became of a command.
pub(super) struct Ran {
    /// Ids of the files it ran on.
    pub files: Vec<u64>,
    pub error: Option<String>,
    /// Positions of the files that are no longer there.
    pub gone: Vec<usize>,
}

/// Runs `argv` to its end, reaping it, then looks for the files that have
/// disappeared. Returns false if `report` will never be called.
fn run(
    argv: Vec<OsString>,
    files: Vec<u64>,
    paths: Vec<PathBuf>,
    report: impl FnOnce(Ran) + Send + 'static,
) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = program.to_string_lossy().into_owned();
    // The thread comes first, as a command must not run unwatched. It is given
    // the child: started here, that runs even if rivvc quits right away.
    let (give, take) = mpsc::sync_channel::<io::Result<Child>>(1);
    let waiter = thread::Builder::new()
        .name("rivvc-exec".into())
        .spawn(move || {
            let mut child = match take.recv() {
                Ok(Ok(child)) => child,
                Ok(Err(e)) => {
                    let error = Some(format!("cannot run {name}: {e}"));
                    let gone = Vec::new();
                    return report(Ran { files, error, gone });
                }
                Err(_) => return,
            };
            let error = match child.wait() {
                Ok(status) if status.success() => None,
                Ok(status) => Some(format!("{name}: {status}")),
                Err(e) => Some(format!("{name}: {e}")),
            };
            let missing = |path: &PathBuf| {
                matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
            };
            // A command may fail with some of its work done.
            let gone = (0..paths.len()).filter(|&i| missing(&paths[i])).collect();
            report(Ran { files, error, gone });
        });
    if let Err(e) = waiter {
        rivvc::errln!("rivvc: cannot start a thread: {e}");
        return false;
    }
    // No shell: the words are the arguments.
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .spawn();
    let _ = give.send(child);
    true
}

/// Whether the file at `path` is not what it was `known` as any more. One that
/// is missing, or was never seen, is not told to be another.
fn is_another(path: &Path, known: &[Option<Stamp>]) -> Option<Stamp> {
    let now = Stamp::of(path).ok()?;
    let mut known = known.iter().flatten().peekable();
    known.peek()?;
    known.all(|&k| k != now).then_some(now)
}

impl App {
    pub(super) fn listing(&self) -> Listing {
        self.browser
            .as_ref()
            .map_or((0, 0), |b| (b.order().marks_revision(), b.revision()))
    }

    /// Why `exec` would be refused, if it would.
    fn exec_refusal(&self, exec: &Exec) -> Option<&'static str> {
        let pending = self.browser.as_ref().is_some_and(Browser::is_pending);
        let marks = exec.takes_files().then(|| self.listing());
        refusal(
            &self.sight,
            self.sight_id(),
            marks,
            pending,
            self.is_empty(),
        )
    }

    /// Whether the present file and marks are on screen, and the command before
    /// has ended.
    pub(super) fn can_exec(&self, exec: &Exec) -> bool {
        self.running.is_empty() && self.exec_refusal(exec).is_none()
    }

    /// `{files}` is the marked files, or the current one without marks; `{file}`
    /// is the current one. Runs only if that is the one on screen, the screen
    /// told what is marked if `{files}` is used, no navigation is waiting, and
    /// no command is running on any of the files.
    pub(super) fn exec(&mut self, exec: &Exec) {
        let Some(browser) = &self.browser else {
            return;
        };
        if let Some(why) = self.exec_refusal(exec) {
            return self.notify(why.into());
        }
        let Some(selected) = self.selected() else {
            return;
        };
        let path = |id: u64| browser.path_of(id).map(Path::to_path_buf);
        let Some(file) = path(selected) else {
            return;
        };
        let order = browser.order();
        let mut ids: Vec<u64> = Vec::new();
        if exec.takes_files() {
            ids.extend(order.ids().iter().filter(|&&id| order.is_marked(id)));
        }
        if ids.is_empty() {
            ids.push(selected);
        }
        let files: Vec<PathBuf> = ids.iter().filter_map(|&id| path(id)).collect();
        let argv = exec.argv(&file, &files);
        if exec.takes_file() && !ids.contains(&selected) {
            ids.push(selected);
        }
        if ids.iter().any(|id| self.running.contains(id)) {
            return;
        }
        // Other programs may have put something else there, and the folder may
        // not be watched, or not have told yet.
        let another = |&id: &u64| {
            let shown = browser.shown_stamp(id);
            let scheduler = self.gallery.scheduler();
            let thumb = scheduler.and_then(|s| s.seen_stamp(id));
            let known = match id == selected {
                true if !self.gallery.active => [shown, None],
                // What the cell shows.
                true if thumb.is_some() => [thumb, None],
                _ => [shown, thumb],
            };
            Some((id, is_another(browser.path_of(id)?, &known)?))
        };
        let changed: Vec<(u64, Stamp)> = ids.iter().filter_map(another).collect();
        if !changed.is_empty() {
            return self.changed_unseen(&changed);
        }
        let paths = browser.paths().to_vec();
        let Some(sender) = self.sender() else {
            return;
        };
        if run(argv, ids.clone(), paths, move |ran| {
            sender.send(Async::Ran(ran));
        }) {
            self.running.extend(ids);
            // The selection has been acted on.
            if let Some(browser) = &mut self.browser {
                browser.order_mut().end_visual(true);
            }
        }
    }

    /// Shows the files as they are now, instead of running a command on them.
    fn changed_unseen(&mut self, files: &[(u64, Stamp)]) {
        // They may turn out not to be images any more, leaving the old ones on
        // screen: going on takes another press.
        self.repeat.cancel();
        let Some(browser) = &mut self.browser else {
            return;
        };
        let mut image = false;
        for &(id, stamp) in files {
            if let Some(scheduler) = self.gallery.scheduler() {
                scheduler.invalidate(id);
                scheduler.acknowledge(id, stamp);
            }
            image |= browser.reload(id);
            browser.acknowledge(id, stamp);
        }
        let name = browser.path_of(files[0].0).and_then(Path::file_name);
        let name = name.unwrap_or_default().to_string_lossy().into_owned();
        let what = match files.len() {
            1 => format!("{name} has changed"),
            n => format!("{n} files have changed"),
        };
        if image {
            self.image_changed();
        }
        self.notify(format!("not run: {what} since shown"));
    }

    pub(super) fn ran(&mut self, ran: Ran) {
        for file in &ran.files {
            self.running.remove(file);
        }
        if let Some(error) = ran.error {
            // A held key would only fail again.
            self.repeat.cancel();
            self.notify(error);
        }
        let watching = self.is_watching();
        let Some(browser) = &mut self.browser else {
            return;
        };
        // Watching the folder may have told where they are by now. Of files the
        // user has dropped it will, and undoing needs their new names.
        let missing = |&i: &usize| {
            let listed = browser.order().name(i as u64).is_some();
            (listed || !watching) && browser.paths()[i].symlink_metadata().is_err()
        };
        let gone: Vec<usize> = ran.gone.into_iter().filter(missing).collect();
        if !gone.is_empty() && browser.vanish(&gone) {
            self.image_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_image_seen_while_typing_may_be_acted_on() {
        let mut sight = Sight::default();
        sight.key(false);
        assert!(!sight.allows(1), "nothing presented");
        sight.presented(1, None);
        assert!(!sight.allows(1), "typed before it was presented");
        sight.key(false);
        assert!(sight.allows(1));
        assert!(!sight.allows(2), "the next one is not on screen yet");
        sight.presented(2, None);
        assert!(!sight.allows(2), "a binding that waited");
        sight.key(true);
        sight.presented(2, None);
        assert!(!sight.allows(2), "keys typed across a change");
        sight.key(false);
        assert!(sight.allows(2));
    }

    #[test]
    fn refuses_while_loading_or_without_a_file() {
        let mut sight = Sight::default();
        sight.presented(1, None);
        sight.key(false);
        assert_eq!(refusal(&sight, 1, None, false, false), None);
        assert!(refusal(&sight, 1, None, true, false).is_some());
        assert!(refusal(&sight, 1, None, false, true).is_some());
        assert!(refusal(&sight, 2, None, false, false).is_some());
    }

    #[test]
    fn marked_files_must_have_been_shown() {
        let mut sight = Sight::default();
        let refused = |sight: &Sight, marks| refusal(sight, 1, Some(marks), false, false);
        sight.presented(1, Some((1, 0)));
        sight.key(false);
        assert_eq!(refused(&sight, (1, 0)), None);
        assert!(refused(&sight, (2, 0)).is_some(), "marked since");
        assert!(refused(&sight, (1, 1)).is_some(), "the list changed");
        sight.presented(1, Some((2, 0)));
        assert!(refused(&sight, (2, 0)).is_some(), "shown after the keys");
        sight.key(true);
        assert!(refused(&sight, (2, 0)).is_some(), "changed mid-sequence");
        assert!(refused(&sight, (1, 0)).is_some(), "changed mid-sequence");
        sight.key(false);
        assert_eq!(refused(&sight, (2, 0)), None);
        // A frame that does not tell them, as without the bar.
        sight.presented(1, None);
        sight.key(false);
        assert!(refused(&sight, (2, 0)).is_some());
        assert_eq!(refusal(&sight, 1, None, false, false), None);
    }

    #[test]
    fn reports_failures_and_vanished_files() {
        let dir = std::env::temp_dir().join(format!("rivvc-exec-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = vec![dir.join("kept"), dir.join("removed; $x")];
        for path in &paths {
            std::fs::write(path, "").unwrap();
        }
        let ran = |argv: &[&OsString]| {
            let (send, receive) = mpsc::channel();
            let argv = argv.iter().map(|&a| a.clone()).collect();
            assert!(run(argv, Vec::new(), paths.clone(), move |ran| {
                send.send(ran).unwrap();
            }));
            receive.recv().unwrap()
        };
        let file = paths[1].clone().into_os_string();
        let failed = ran(&[&"false".into()]);
        assert!(failed.error.is_some() && failed.gone.is_empty());
        assert!(ran(&[&"/nonexistent".into()]).error.is_some());
        let removed = ran(&[&"rm".into(), &"--".into(), &file]);
        assert_eq!((removed.error, removed.gone), (None, vec![1]));
        // Failing after part of the work.
        let kept = paths[0].clone().into_os_string();
        let failed = ran(&[&"rm".into(), &"--".into(), &kept, &file]);
        assert!(failed.error.is_some());
        assert_eq!(failed.gone, [0, 1]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn notices_that_another_file_took_the_name() {
        let dir = std::env::temp_dir().join(format!("rivvc-another-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "bb").unwrap();
        let [was_a, was_b] = [&a, &b].map(|p| Stamp::of(p).ok());
        assert_eq!(is_another(&a, &[was_a, None]), None);
        assert_eq!(is_another(&a, &[None, None]), None, "never seen");
        std::fs::rename(&b, &a).unwrap();
        assert_eq!(is_another(&a, &[was_a, None]), was_b);
        assert_eq!(is_another(&a, &[was_a, was_b]), None, "seen since");
        assert_eq!(is_another(&b, &[was_b, None]), None, "missing");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
