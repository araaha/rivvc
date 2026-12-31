//! Running external commands without blocking.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use rivvc::action::Exec;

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
    /// The files it ran on.
    pub files: Vec<PathBuf>,
    pub error: Option<String>,
    /// Positions of the files that are no longer there.
    pub gone: Vec<usize>,
}

/// Runs `argv` to its end, reaping it, then looks for the files that have
/// disappeared. Returns false if `report` will never be called.
fn run(
    argv: Vec<OsString>,
    files: Vec<PathBuf>,
    paths: Vec<PathBuf>,
    report: impl FnOnce(Ran) + Send + 'static,
) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let name = program.to_string_lossy().into_owned();
    // No shell: the words are the arguments.
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            report(Ran {
                files,
                error: Some(format!("cannot run {name}: {e}")),
                gone: Vec::new(),
            });
            return true;
        }
    };
    let waiter = thread::Builder::new()
        .name("rivvc-exec".into())
        .spawn(move || {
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
    true
}

impl App {
    pub(super) fn listing(&self) -> Listing {
        self.browser
            .as_ref()
            .map_or((0, 0), |b| (b.order().marks_revision(), b.revision()))
    }

    /// `{files}` is the marked files, or the current one without marks; `{file}`
    /// is the current one. Runs only if that is the one on screen, the screen
    /// told what is marked if `{files}` is used, no navigation is waiting, and
    /// no command is running on any of the files.
    pub(super) fn exec(&mut self, exec: &Exec) {
        let Some(browser) = &self.browser else {
            return;
        };
        let (pending, gone) = (browser.is_pending(), self.is_empty());
        let marks = exec.takes_files().then(|| self.listing());
        if let Some(why) = refusal(&self.sight, self.sight_id(), marks, pending, gone) {
            return self.notify(why.into());
        }
        let file = self.selected().and_then(|id| browser.path_of(id));
        let Some(file) = file.map(Path::to_path_buf) else {
            return;
        };
        let order = browser.order();
        let mut files: Vec<PathBuf> = Vec::new();
        if exec.takes_files() {
            let marked = order.ids().iter().filter(|&&id| order.is_marked(id));
            files.extend(marked.filter_map(|&id| browser.path_of(id).map(Path::to_path_buf)));
        }
        if files.is_empty() {
            files.push(file.clone());
        }
        let argv = exec.argv(&file, &files);
        if exec.takes_file() && !files.contains(&file) {
            files.push(file);
        }
        if files.iter().any(|f| self.running.contains(f)) {
            return;
        }
        let paths = browser.paths().to_vec();
        let Some(sender) = self.sender() else {
            return;
        };
        if run(argv, files.clone(), paths, move |ran| {
            sender.send(Async::Ran(ran));
        }) {
            self.running.extend(files);
            // The selection has been acted on.
            if let Some(browser) = &mut self.browser {
                browser.order_mut().end_visual(true);
            }
        }
    }

    pub(super) fn ran(&mut self, ran: Ran) {
        for file in &ran.files {
            self.running.remove(file);
        }
        if let Some(error) = ran.error {
            self.notify(error);
        }
        let Some(browser) = &mut self.browser else {
            return;
        };
        // Watching the folder may have told where they are by now.
        let missing = |&i: &usize| browser.paths()[i].symlink_metadata().is_err();
        let gone: Vec<usize> = ran.gone.into_iter().filter(missing).collect();
        if !gone.is_empty() && browser.vanish(&gone) {
            self.image_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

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
}
