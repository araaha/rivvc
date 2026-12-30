//! Running external commands without blocking.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use rivvc::action::Exec;

use super::{App, Async};

/// Which image the user can see, to keep commands off any other. Images, and
/// the cells of the gallery, are told apart by `App::sight_id`; zero is none.
#[derive(Default)]
pub(super) struct Sight {
    /// That of the latest frame the compositor has shown.
    seen: u64,
    /// The one seen when the pending keys were typed; zero if it changed
    /// between them.
    typed: u64,
}

impl Sight {
    /// A frame showing `image` has been presented.
    pub fn presented(&mut self, image: u64) {
        self.seen = image;
    }

    /// A key has arrived, which `continues` a pending sequence or starts one.
    pub fn key(&mut self, continues: bool) {
        if !continues {
            self.typed = self.seen;
        } else if self.typed != self.seen {
            self.typed = 0;
        }
    }

    /// The keys were typed with `image`, the current one, on screen.
    fn allows(&self, image: u64) -> bool {
        image != 0 && self.typed == image
    }
}

/// Why a command may not run now: it would act on a file that is not the one
/// the user sees or is heading for.
fn refusal(sight: &Sight, image: u64, pending: bool, gone: bool) -> Option<&'static str> {
    if gone {
        Some("not run: no file left")
    } else if pending {
        Some("not run: another image is loading")
    } else if !sight.allows(image) {
        Some("not run: the image was not on screen yet")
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

/// Runs `argv` to its end, reaping it. After success, looks for the files that
/// have disappeared. Returns false if `report` will never be called.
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
            let gone = match error {
                Some(_) => Vec::new(),
                None => (0..paths.len()).filter(|&i| missing(&paths[i])).collect(),
            };
            report(Ran { files, error, gone });
        });
    if let Err(e) = waiter {
        rivvc::errln!("rivvc: cannot start a thread: {e}");
        return false;
    }
    true
}

impl App {
    /// Without marks, `{files}` is the current file. Runs only if that is the
    /// one on screen, no navigation is waiting, and no command is running on it.
    pub(super) fn exec(&mut self, exec: &Exec) {
        let Some(browser) = &self.browser else {
            return;
        };
        let (pending, gone) = (browser.is_pending(), self.is_empty());
        if let Some(why) = refusal(&self.sight, self.sight_id(), pending, gone) {
            return self.notify(why.into());
        }
        let file = self.selected().and_then(|id| browser.path_of(id));
        let Some(file) = file.map(Path::to_path_buf) else {
            return;
        };
        if self.running.contains(&file) {
            return;
        }
        let argv = exec.argv(&file, std::slice::from_ref(&file));
        let paths = browser.paths().to_vec();
        let Some(sender) = self.sender() else {
            return;
        };
        let files = vec![file.clone()];
        if run(argv, files, paths, move |ran| {
            sender.send(Async::Ran(ran));
        }) {
            self.running.insert(file);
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
        if !ran.gone.is_empty() && browser.remove(&ran.gone) {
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
        sight.presented(1);
        assert!(!sight.allows(1), "typed before it was presented");
        sight.key(false);
        assert!(sight.allows(1));
        assert!(!sight.allows(2), "the next one is not on screen yet");
        sight.presented(2);
        assert!(!sight.allows(2), "a binding that waited");
        sight.key(true);
        sight.presented(2);
        assert!(!sight.allows(2), "keys typed across a change");
        sight.key(false);
        assert!(sight.allows(2));
    }

    #[test]
    fn refuses_while_loading_or_without_a_file() {
        let mut sight = Sight::default();
        sight.presented(1);
        sight.key(false);
        assert_eq!(refusal(&sight, 1, false, false), None);
        assert!(refusal(&sight, 1, true, false).is_some());
        assert!(refusal(&sight, 1, false, true).is_some());
        assert!(refusal(&sight, 2, false, false).is_some());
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
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
