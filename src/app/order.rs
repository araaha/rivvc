//! Reordering in the gallery, saving the order, and renaming the files to it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};

use rivvc::action::{Action, Direction};
use rivvc::decode;
use rivvc::order::model::Model;
use rivvc::order::rename::{self, Error, Rename};
use rivvc::order::saved::{self, Saver};

use super::{App, Async};

/// How far renaming the files has come.
#[derive(Default)]
pub(super) enum Renaming {
    #[default]
    Idle,
    /// It is being worked out what would be renamed.
    Planning,
    /// The user is asked.
    Asking {
        names: Vec<OsString>,
        prompt: String,
        /// The question has been on screen.
        seen: bool,
    },
    Running(JoinHandle<()>),
}

/// What renaming would do.
pub(super) struct Plan {
    /// The images, in order, of which `changes` get another name.
    names: Vec<OsString>,
    changes: usize,
    /// Files that are not images and stay as they are.
    others: usize,
    caution: Option<&'static str>,
}

/// What this program can tell is an image. Others in the list, as a text file
/// among the photos, are not to be renamed.
fn plan(folder: &Path, files: &[PathBuf]) -> Result<Plan, String> {
    let mut names = Vec::with_capacity(files.len());
    for file in files {
        let image = decode::format_of(file)
            .map(|f| f.is_some())
            .map_err(|e| format!("{}: {e}", file.display()))?;
        names.extend(file.file_name().filter(|_| image).map(OsString::from));
    }
    let changes = rename::plan(folder, &names).map_err(|e| e.to_string())?;
    Ok(Plan {
        others: files.len() - names.len(),
        names,
        changes: changes.len(),
        caution: rename::caution(folder),
    })
}

fn question(folder: &Path, plan: &Plan) -> String {
    let whole = std::fs::canonicalize(folder);
    let whole = whole.as_deref().unwrap_or(folder);
    let name = whole.file_name().unwrap_or(whole.as_os_str());
    let files = if plan.changes == 1 { "file" } else { "files" };
    let mut text = format!(
        "Rename {} {files} in {} to 001, 002…?",
        plan.changes,
        name.to_string_lossy()
    );
    if let Some(caution) = plan.caution {
        text += &format!(" It is on {caution}: keep it connected.");
    }
    if plan.others > 0 {
        text += &format!(" {} not images, kept.", plan.others);
    }
    text + " y = yes, any other key = no"
}

impl App {
    /// Undoes or redoes what was done to the list. Unlike the other actions on
    /// it the viewer has this too, as files can be dropped there.
    fn step_history(&mut self, undo: bool, times: usize) {
        if self.behind_gallery() {
            return;
        }
        let Some(browser) = &mut self.browser else {
            return;
        };
        let step = if undo { Model::undo } else { Model::redo };
        let changed = browser.step_history(|order| {
            // Stops when there is nothing left, however large the count.
            (0..times).map_while(|_| step(order)).last()
        });
        match changed {
            Some(image) => {
                if image {
                    self.image_changed();
                } else {
                    self.set_title();
                }
                self.save_order();
            }
            None if undo => self.show_message("nothing to undo".into()),
            None => self.show_message("nothing to redo".into()),
        }
    }

    /// The actions on the order. But for undoing, they are for the gallery
    /// only.
    pub(super) fn order_act(&mut self, action: &Action, count: Option<u32>) {
        let times = count.unwrap_or(1) as usize;
        if *action == Action::Undo {
            return self.step_history(true, times);
        }
        if !self.gallery.active && *action != Action::Redo {
            return self.show_message("only in the gallery".into());
        }
        let columns = self.grid().map_or(1, |layout| layout.columns());
        let Some(browser) = &mut self.browser else {
            return;
        };
        let moves = !matches!(
            action,
            Action::Cut | Action::PasteAfter | Action::PasteBefore
        );
        if moves && !browser.order().cut_ids().is_empty() {
            return self.show_message("paste what is cut first, or cancel".into());
        }
        if *action == Action::Redo {
            return self.step_history(false, times);
        }
        let nothing = match action {
            Action::PasteAfter | Action::PasteBefore => "nothing is cut",
            Action::Swap => "mark exactly two files to swap",
            Action::Sort => "already in natural order",
            Action::MoveToPosition if count.is_none() => {
                return self.show_message("type the position first, as in 5gm".into());
            }
            _ => "",
        };
        let changed = browser.reorder(|order: &mut Model| match *action {
            Action::Nudge(Direction::Left) => order.nudge_left(times),
            Action::Nudge(Direction::Right) => order.nudge_right(times),
            Action::Nudge(Direction::Up) => order.nudge_up(times, columns),
            Action::Nudge(Direction::Down) => order.nudge_down(times, columns),
            Action::MoveToPosition => order.move_to(times.saturating_sub(1)),
            Action::MoveToStart => order.move_to_start(),
            Action::MoveToEnd => order.move_to_end(),
            Action::Swap => order.swap(),
            Action::Cut => order.cut(),
            Action::PasteAfter => order.paste_after(),
            Action::PasteBefore => order.paste_before(),
            Action::Sort => order.sort(),
            _ => None,
        });
        if !changed {
            if !nothing.is_empty() {
                self.show_message(nothing.into());
            }
        } else if *action != Action::Cut {
            self.save_order();
        }
    }

    /// Has the order saved, if it is that of a folder.
    pub(super) fn save_order(&mut self) {
        let Some(browser) = &self.browser else {
            return;
        };
        let Some(folder) = browser.folder().map(Path::to_path_buf) else {
            return;
        };
        // Files dropped from the list keep their places.
        let whole = browser.order().whole_order();
        let path = |&id: &u64| browser.path_of(id).map(Path::to_path_buf);
        let files = whole.iter().filter_map(path).collect();
        if self.saver.is_none() {
            let Some(state) = saved::default_dir() else {
                return self.notify("order not saved: no home directory".into());
            };
            let results = self.results.0.clone();
            let Ok(wake) = self.wake.1.try_clone() else {
                return self.notify("order not saved: too many open files".into());
            };
            let saver = Saver::new(state, move |e| {
                use std::io::Write;
                let _ = results.send(Async::NotSaved(e));
                let _ = (&wake).write(&[0]);
            });
            match saver {
                Ok(saver) => self.saver = Some(saver),
                Err(e) => return self.notify(format!("order not saved: {e}")),
            }
        }
        if let Some(saver) = &self.saver {
            saver.save(folder, files);
        }
    }

    /// Works out what to rename, to ask for it then.
    pub(super) fn write_order(&mut self) {
        if !self.gallery.active {
            return self.show_message("only in the gallery".into());
        }
        let Some(browser) = &self.browser else {
            return;
        };
        let order = browser.order();
        let refusal = if browser.folder().is_none() {
            Some("not renamed: these are not the files of one folder")
        } else if !self.running.is_empty() {
            Some("not renamed: a command is running")
        } else if !order.cut_ids().is_empty() {
            Some("paste what is cut first, or cancel")
        } else if !matches!(self.renaming, Renaming::Idle) {
            return;
        } else {
            None
        };
        if let Some(why) = refusal {
            return self.show_message(why.into());
        }
        let folder = browser.folder().unwrap_or(Path::new(".")).to_path_buf();
        let path = |&id: &u64| browser.path_of(id).map(Path::to_path_buf);
        let files: Vec<PathBuf> = order.ids().iter().filter_map(path).collect();
        self.planned += 1;
        let serial = self.planned;
        let Some(sender) = self.sender() else {
            return;
        };
        let worker = thread::Builder::new()
            .name("rivvc-plan".into())
            .spawn(move || {
                let plan = plan(&folder, &files);
                let question = plan.map(|plan| (question(&folder, &plan), plan));
                sender.send(Async::Planned(serial, question));
            });
        match worker {
            Ok(_) => self.renaming = Renaming::Planning,
            Err(e) => self.notify(format!("cannot start a thread: {e}")),
        }
    }

    pub(super) fn planned(&mut self, serial: u64, plan: Result<(String, Plan), String>) {
        if serial != self.planned || !matches!(self.renaming, Renaming::Planning) {
            return;
        }
        self.renaming = Renaming::Idle;
        match plan {
            Err(e) => self.notify(format!("not renamed: {e}")),
            Ok((_, plan)) if plan.changes == 0 => {
                self.show_message("the names already follow the order".into());
            }
            Ok((prompt, plan)) => {
                self.message = None;
                self.load_font();
                self.renaming = Renaming::Asking {
                    names: plan.names,
                    prompt,
                    seen: false,
                };
            }
        }
    }

    /// The question to show instead of anything else.
    pub(super) fn prompt(&self) -> Option<&str> {
        match &self.renaming {
            Renaming::Asking { prompt, .. } => Some(prompt),
            Renaming::Running(_) => Some("Renaming…"),
            _ => None,
        }
    }

    /// The compositor has shown a frame with this in the bar.
    pub(super) fn prompt_presented(&mut self, text: Option<&str>) {
        if let Renaming::Asking { prompt, seen, .. } = &mut self.renaming {
            *seen |= text == Some(prompt);
        }
    }

    /// Takes a key that answers the question. Returns false if none is asked.
    pub(super) fn answer(&mut self, yes: bool) -> bool {
        if matches!(self.renaming, Renaming::Planning) {
            // Whatever it is, it may change what was planned.
            self.renaming = Renaming::Idle;
            self.show_message("not renamed".into());
            return false;
        }
        let Renaming::Asking { .. } = self.renaming else {
            return false;
        };
        if let Renaming::Asking { names, seen, .. } = std::mem::take(&mut self.renaming)
            && yes
            && seen
        {
            self.rename(names);
        } else {
            self.show_message("not renamed".into());
        }
        true
    }

    fn rename(&mut self, names: Vec<OsString>) {
        let folder = self.browser.as_ref().and_then(|b| b.folder());
        let Some(folder) = folder.map(Path::to_path_buf) else {
            return;
        };
        let Some(sender) = self.sender() else {
            return;
        };
        let worker = thread::Builder::new()
            .name("rivvc-rename".into())
            .spawn(move || sender.send(Async::Renamed(rename::rename(&folder, &names))));
        match worker {
            Ok(thread) => {
                self.renaming = Renaming::Running(thread);
                // These changes are not news.
                self.unwatch();
            }
            Err(e) => self.notify(format!("not renamed: {e}")),
        }
    }

    pub(super) fn is_renaming(&self) -> bool {
        matches!(self.renaming, Renaming::Running(_))
    }

    /// Whether `action` has to wait for the renaming, which is told: it could
    /// use a name that is about to change. Quitting happens after it.
    pub(super) fn wait_for_rename(&mut self, action: &Action) -> bool {
        if !self.is_renaming() {
            return false;
        }
        let harmless = action.navigates()
            || matches!(
                action,
                Action::Move(_)
                    | Action::PageUp
                    | Action::PageDown
                    | Action::HalfPageUp
                    | Action::HalfPageDown
                    | Action::RowStart
                    | Action::RowEnd
                    | Action::ThumbLarger
                    | Action::ThumbSmaller
                    | Action::ToggleFullscreen
            );
        if *action == Action::Quit {
            self.quit_after = true;
        }
        !harmless
    }

    pub(super) fn renamed(&mut self, result: Result<Vec<Rename>, Error>) {
        self.renaming = Renaming::Idle;
        self.quit |= self.quit_after;
        let Some(browser) = &mut self.browser else {
            return;
        };
        match result {
            Ok(changes) => {
                browser.renamed(&changes);
                let n = changes.len();
                let files = if n == 1 { "file" } else { "files" };
                self.show_message(format!("renamed {n} {files}"));
            }
            Err(e) => {
                let (moved, gone) = whereabouts(&e);
                // By their old names, which others may have been given.
                let gone = |p: &PathBuf| p.file_name().is_some_and(|n| gone.iter().any(|g| g == n));
                let paths = browser.paths();
                let gone: Vec<usize> = (0..paths.len()).filter(|&i| gone(&paths[i])).collect();
                browser.renamed(&moved);
                browser.remove(&gone);
                self.notify(e.to_string());
            }
        }
        self.set_title();
        self.save_order();
    }

    /// Waits for what must not be cut short by exiting.
    pub(super) fn finish(&mut self) {
        if let Renaming::Running(thread) = std::mem::take(&mut self.renaming) {
            let _ = thread.join();
        }
        self.take_results();
        self.saver = None;
        // It may have failed.
        self.take_results();
    }
}

/// The files that did not get their old names back, and those that are gone,
/// after a renaming that failed.
fn whereabouts(e: &Error) -> (Vec<Rename>, Vec<OsString>) {
    match e {
        Error::Missing { files, moved, .. } => (moved.clone(), files.clone()),
        Error::Incomplete { files, .. } => {
            let (mut moved, mut gone) = (Vec::new(), Vec::new());
            for file in files {
                match &file.now {
                    Some(now) => moved.push(Rename {
                        from: file.original.clone(),
                        to: now.clone(),
                    }),
                    None => gone.push(file.original.clone()),
                }
            }
            (moved, gone)
        }
        _ => (Vec::new(), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_images_are_planned_to_be_renamed() {
        let dir = std::env::temp_dir().join(format!("rivvc-plan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, data: &[u8]| {
            std::fs::write(dir.join(name), data).unwrap();
            dir.join(name)
        };
        let files = [
            file("b.png", b"\x89PNG\r\n\x1a\n"),
            file("notes.txt", b"text"),
            file("a.gif", b"GIF89a"),
            file("003.gif", b"GIF89a"),
        ];
        let plan = plan(&dir, &files).unwrap();
        assert_eq!(plan.names, ["b.png", "a.gif", "003.gif"]);
        assert_eq!((plan.changes, plan.others), (2, 1));
        let text = question(&dir, &plan);
        assert!(text.contains("2 files in rivvc-plan-"), "{text}");
        assert!(text.contains("1 not images"), "{text}");
        // A file that cannot be looked at stops it.
        assert!(super::plan(&dir, &[dir.join("gone.png")]).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
