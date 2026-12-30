//! Running external commands without blocking.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;

use rivvc::action::Exec;

use super::{App, Async};

/// What became of a command.
pub(super) struct Ran {
    pub error: Option<String>,
    /// Positions of the files that are no longer there.
    pub gone: Vec<usize>,
}

/// Runs `argv` to its end, reaping it. After success, looks for the files that
/// have disappeared.
fn run(argv: Vec<OsString>, paths: Vec<PathBuf>, report: impl FnOnce(Ran) + Send + 'static) {
    let Some((program, args)) = argv.split_first() else {
        return;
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
            return report(Ran {
                error: Some(format!("cannot run {name}: {e}")),
                gone: Vec::new(),
            });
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
            report(Ran { error, gone });
        });
    if let Err(e) = waiter {
        eprintln!("rivvc: cannot start a thread: {e}");
    }
}

impl App {
    /// Without marks, `{files}` is the current file.
    pub(super) fn exec(&mut self, exec: &Exec) {
        let Some(browser) = &self.browser else {
            return;
        };
        let file = browser.path().to_path_buf();
        let argv = exec.argv(&file, std::slice::from_ref(&file));
        let paths = browser.paths().to_vec();
        let Some(sender) = self.sender() else {
            return;
        };
        run(argv, paths, move |ran| {
            sender.send(Async::Ran(ran));
        });
    }

    pub(super) fn ran(&mut self, ran: Ran) {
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
            run(argv, paths.clone(), move |ran| send.send(ran).unwrap());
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
