//! Viewer actions and their textual form, as written in the configuration.
//!
//! An action is a kebab-case name followed by its arguments, separated by
//! white space. Missing and extra arguments are errors.
//!
//! | Argument | Actions |
//! |---|---|
//! | none | `next`, `previous`, `first`, `last`, `zoom-in`, `zoom-out`, `actual-size`, `center`, `rotate-left`, `rotate-right`, `flip-horizontal`, `flip-vertical`, `toggle-antialiasing`, `toggle-checkerboard`, `toggle-fullscreen`, `toggle-animation`, `frame-next`, `frame-previous`, `slideshow`, `alternate`, `reload`, `remove`, `quit`, `print-quit`, `cancel`, `toggle-bar`, `page-up`, `page-down`, `half-page-up`, `half-page-down`, `row-start`, `row-end`, `thumb-larger`, `thumb-smaller`, `toggle-mark`, `mark-next`, `unmark-previous`, `mark-range`, `invert-marks`, `unmark-all`, `next-marked`, `previous-marked`, `visual-select`, `cut`, `paste-after`, `paste-before`, `move-to-position`, `move-to-start`, `move-to-end`, `swap`, `undo`, `redo`, `sort`, `write-order` |
//! | integer | `skip` |
//! | `left`, `down`, `up`, `right` | `pan`, `page-pan`, `move`, `nudge` |
//! | `optimal`, `fit`, `fill`, `width`, `height` | `scale` |
//! | `viewer`, `gallery` | `mode` |
//! | command line | `exec` |
//!
//! `exec` splits its command line into words with shell-like quoting (single
//! quotes, double quotes and backslash), but no shell is ever involved, so
//! nothing is expanded. After quotes are removed, a word `{files}` becomes one
//! argument per file, and `{file}`, alone or inside a word, becomes the current
//! file.

use std::ffi::OsString;
use std::fmt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

const FILE: &str = "{file}";
const FILES: &str = "{files}";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Viewer,
    Gallery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    Optimal,
    Fit,
    Fill,
    Width,
    Height,
}

impl FromStr for ScaleMode {
    type Err = ActionError;

    fn from_str(s: &str) -> Result<Self, ActionError> {
        match s {
            "optimal" => Ok(Self::Optimal),
            "fit" => Ok(Self::Fit),
            "fill" => Ok(Self::Fill),
            "width" => Ok(Self::Width),
            "height" => Ok(Self::Height),
            _ => Err(ActionError::BadArgument {
                action: "scale".into(),
                argument: s.into(),
                expected: "optimal, fit, fill, width or height",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Down,
    Up,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Next,
    Previous,
    First,
    Last,
    Skip(i32),
    Pan(Direction),
    PagePan(Direction),
    ZoomIn,
    ZoomOut,
    /// Show at 100%.
    ActualSize,
    Scale(ScaleMode),
    Center,
    RotateLeft,
    RotateRight,
    FlipHorizontal,
    FlipVertical,
    ToggleAntialiasing,
    ToggleCheckerboard,
    ToggleFullscreen,
    ToggleAnimation,
    FrameNext,
    FramePrevious,
    Slideshow,
    Alternate,
    Reload,
    /// Remove from the list, not from disk.
    Remove,
    Quit,
    /// Print the marked or current paths and quit.
    PrintQuit,
    Cancel,
    ToggleBar,
    SwitchMode(Mode),
    Move(Direction),
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    /// To the leftmost file of the row.
    RowStart,
    /// To the rightmost file of the row.
    RowEnd,
    ThumbLarger,
    ThumbSmaller,
    ToggleMark,
    /// Mark, or unmark if marked, and step right.
    MarkNext,
    /// Unmark and step left.
    UnmarkPrevious,
    MarkRange,
    InvertMarks,
    UnmarkAll,
    NextMarked,
    PreviousMarked,
    VisualSelect,
    Cut,
    PasteAfter,
    PasteBefore,
    Nudge(Direction),
    MoveToPosition,
    MoveToStart,
    MoveToEnd,
    /// Exchange the two marked files.
    Swap,
    Undo,
    Redo,
    Sort,
    WriteOrder,
    Exec(Exec),
}

impl Action {
    /// Holding the key does it again and again. Not for what runs commands,
    /// drops files, or would only flip something back and forth.
    pub fn repeats(&self) -> bool {
        self.navigates()
            || matches!(
                self,
                Self::Pan(_)
                    | Self::PagePan(_)
                    | Self::ZoomIn
                    | Self::ZoomOut
                    | Self::Move(_)
                    | Self::PageUp
                    | Self::PageDown
                    | Self::HalfPageUp
                    | Self::HalfPageDown
                    | Self::ThumbLarger
                    | Self::ThumbSmaller
                    | Self::RotateLeft
                    | Self::RotateRight
                    | Self::FrameNext
                    | Self::FramePrevious
                    | Self::MarkNext
                    | Self::UnmarkPrevious
                    | Self::NextMarked
                    | Self::PreviousMarked
                    | Self::SwitchMode(_)
                    | Self::Nudge(_)
                    | Self::Undo
                    | Self::Redo
            )
    }

    /// Moves through the list.
    pub fn navigates(&self) -> bool {
        matches!(
            self,
            Self::Next | Self::Previous | Self::First | Self::Last | Self::Skip(_)
        )
    }

    pub fn parse(s: &str) -> Result<Self, ActionError> {
        let s = s.trim();
        let (name, rest) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
        if name.is_empty() {
            return Err(ActionError::Empty);
        }
        if name == "exec" {
            return Exec::parse(rest).map(Self::Exec);
        }
        let mut args = Args {
            name,
            words: rest.split_whitespace(),
        };
        let action = match name {
            "next" => Self::Next,
            "previous" => Self::Previous,
            "first" => Self::First,
            "last" => Self::Last,
            "skip" => {
                let arg = args.next()?;
                Self::Skip(arg.parse().map_err(|_| args.bad(arg, "a 32-bit integer"))?)
            }
            "pan" => Self::Pan(args.direction()?),
            "page-pan" => Self::PagePan(args.direction()?),
            "zoom-in" => Self::ZoomIn,
            "zoom-out" => Self::ZoomOut,
            "actual-size" => Self::ActualSize,
            "scale" => Self::Scale(args.next()?.parse()?),
            "center" => Self::Center,
            "rotate-left" => Self::RotateLeft,
            "rotate-right" => Self::RotateRight,
            "flip-horizontal" => Self::FlipHorizontal,
            "flip-vertical" => Self::FlipVertical,
            "toggle-antialiasing" => Self::ToggleAntialiasing,
            "toggle-checkerboard" => Self::ToggleCheckerboard,
            "toggle-fullscreen" => Self::ToggleFullscreen,
            "toggle-animation" => Self::ToggleAnimation,
            "frame-next" => Self::FrameNext,
            "frame-previous" => Self::FramePrevious,
            "slideshow" => Self::Slideshow,
            "alternate" => Self::Alternate,
            "reload" => Self::Reload,
            "remove" => Self::Remove,
            "quit" => Self::Quit,
            "print-quit" => Self::PrintQuit,
            "cancel" => Self::Cancel,
            "toggle-bar" => Self::ToggleBar,
            "mode" => match args.next()? {
                "viewer" => Self::SwitchMode(Mode::Viewer),
                "gallery" => Self::SwitchMode(Mode::Gallery),
                arg => return Err(args.bad(arg, "viewer or gallery")),
            },
            "move" => Self::Move(args.direction()?),
            "page-up" => Self::PageUp,
            "page-down" => Self::PageDown,
            "half-page-up" => Self::HalfPageUp,
            "half-page-down" => Self::HalfPageDown,
            "row-start" => Self::RowStart,
            "row-end" => Self::RowEnd,
            "thumb-larger" => Self::ThumbLarger,
            "thumb-smaller" => Self::ThumbSmaller,
            "toggle-mark" => Self::ToggleMark,
            "mark-next" => Self::MarkNext,
            "unmark-previous" => Self::UnmarkPrevious,
            "mark-range" => Self::MarkRange,
            "invert-marks" => Self::InvertMarks,
            "unmark-all" => Self::UnmarkAll,
            "next-marked" => Self::NextMarked,
            "previous-marked" => Self::PreviousMarked,
            "visual-select" => Self::VisualSelect,
            "cut" => Self::Cut,
            "paste-after" => Self::PasteAfter,
            "paste-before" => Self::PasteBefore,
            "nudge" => Self::Nudge(args.direction()?),
            "move-to-position" => Self::MoveToPosition,
            "move-to-start" => Self::MoveToStart,
            "move-to-end" => Self::MoveToEnd,
            "swap" => Self::Swap,
            "undo" => Self::Undo,
            "redo" => Self::Redo,
            "sort" => Self::Sort,
            "write-order" => Self::WriteOrder,
            _ => return Err(ActionError::Unknown(name.into())),
        };
        match args.words.next() {
            Some(extra) => Err(ActionError::ExtraArgument {
                action: name.into(),
                argument: extra.into(),
            }),
            None => Ok(action),
        }
    }
}

struct Args<'a> {
    name: &'a str,
    words: std::str::SplitWhitespace<'a>,
}

impl<'a> Args<'a> {
    fn next(&mut self) -> Result<&'a str, ActionError> {
        self.words
            .next()
            .ok_or_else(|| ActionError::MissingArgument(self.name.into()))
    }

    fn bad(&self, argument: &str, expected: &'static str) -> ActionError {
        ActionError::BadArgument {
            action: self.name.into(),
            argument: argument.into(),
            expected,
        }
    }

    fn direction(&mut self) -> Result<Direction, ActionError> {
        match self.next()? {
            "left" => Ok(Direction::Left),
            "down" => Ok(Direction::Down),
            "up" => Ok(Direction::Up),
            "right" => Ok(Direction::Right),
            arg => Err(self.bad(arg, "left, down, up or right")),
        }
    }
}

/// An external command, run directly and never through a shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exec {
    /// The program and its arguments, unquoted, placeholders unexpanded.
    words: Vec<String>,
}

impl Exec {
    pub fn parse(command: &str) -> Result<Self, ActionError> {
        let words = split_words(command)?;
        let Some(program) = words.first().filter(|w| !w.is_empty()) else {
            return Err(ActionError::EmptyCommand);
        };
        if program.contains(FILE) || program.contains(FILES) {
            return Err(ActionError::PlaceholderProgram);
        }
        if words.iter().any(|w| w != FILES && w.contains(FILES)) {
            return Err(ActionError::EmbeddedFiles);
        }
        Ok(Self { words })
    }

    /// Whether it acts on the marked files.
    pub fn takes_files(&self) -> bool {
        self.words.iter().any(|w| w == FILES)
    }

    /// Whether it names the current file.
    pub fn takes_file(&self) -> bool {
        self.words.iter().any(|w| w.contains(FILE))
    }

    /// The argument vector, program first. `file` is the current file and
    /// `files` the marked ones, or the current one if none is marked.
    pub fn argv(&self, file: &Path, files: &[PathBuf]) -> Vec<OsString> {
        let mut argv = Vec::with_capacity(self.words.len() + files.len());
        for word in &self.words {
            if word == FILES {
                argv.extend(files.iter().map(|f| f.as_os_str().to_owned()));
                continue;
            }
            // Splitting the template first keeps substituted names literal.
            let mut parts = word.split(FILE);
            let mut arg = parts.next().unwrap_or("").as_bytes().to_vec();
            for part in parts {
                arg.extend_from_slice(file.as_os_str().as_bytes());
                arg.extend_from_slice(part.as_bytes());
            }
            argv.push(OsString::from_vec(arg));
        }
        argv
    }
}

fn split_words(s: &str) -> Result<Vec<String>, ActionError> {
    let mut words = Vec::new();
    // `None` between words, so that `''` still makes an empty word.
    let mut word: Option<String> = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_default();
        match c {
            '\'' => loop {
                match chars.next().ok_or(ActionError::UnterminatedQuote)? {
                    '\'' => break,
                    c => word.push(c),
                }
            },
            '"' => loop {
                match chars.next().ok_or(ActionError::UnterminatedQuote)? {
                    '"' => break,
                    '\\' => match chars.next().ok_or(ActionError::UnterminatedQuote)? {
                        c @ ('"' | '\\' | '$' | '`') => word.push(c),
                        c => word.extend(['\\', c]),
                    },
                    c => word.push(c),
                }
            },
            '\\' => word.push(chars.next().ok_or(ActionError::TrailingBackslash)?),
            c => word.push(c),
        }
    }
    words.extend(word);
    Ok(words)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    Empty,
    Unknown(String),
    MissingArgument(String),
    ExtraArgument {
        action: String,
        argument: String,
    },
    BadArgument {
        action: String,
        argument: String,
        expected: &'static str,
    },
    EmptyCommand,
    UnterminatedQuote,
    TrailingBackslash,
    PlaceholderProgram,
    EmbeddedFiles,
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty action"),
            Self::Unknown(name) => write!(f, "unknown action {name:?}"),
            Self::MissingArgument(action) => write!(f, "action {action:?} needs an argument"),
            Self::ExtraArgument { action, argument } => {
                write!(f, "action {action:?}: unexpected argument {argument:?}")
            }
            Self::BadArgument {
                action,
                argument,
                expected,
            } => write!(
                f,
                "action {action:?}: bad argument {argument:?}, expected {expected}"
            ),
            Self::EmptyCommand => f.write_str("exec: empty command"),
            Self::UnterminatedQuote => f.write_str("exec: unterminated quote"),
            Self::TrailingBackslash => f.write_str("exec: trailing backslash"),
            Self::PlaceholderProgram => {
                f.write_str("exec: the program name cannot be a placeholder")
            }
            Self::EmbeddedFiles => f.write_str("exec: {files} must be a word of its own"),
        }
    }
}

impl std::error::Error for ActionError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec(s: &str) -> Exec {
        match Action::parse(s) {
            Ok(Action::Exec(e)) => e,
            other => panic!("{s:?}: {other:?}"),
        }
    }

    #[test]
    fn parses_arguments() {
        for (text, action) in [
            ("next", Action::Next),
            ("  quit  ", Action::Quit),
            ("skip -10", Action::Skip(-10)),
            ("skip\t10", Action::Skip(10)),
            ("pan left", Action::Pan(Direction::Left)),
            ("page-pan up", Action::PagePan(Direction::Up)),
            ("move down", Action::Move(Direction::Down)),
            ("nudge right", Action::Nudge(Direction::Right)),
            ("scale fit", Action::Scale(ScaleMode::Fit)),
            ("mode gallery", Action::SwitchMode(Mode::Gallery)),
            ("mode viewer", Action::SwitchMode(Mode::Viewer)),
        ] {
            assert_eq!(Action::parse(text), Ok(action), "{text}");
        }
        assert_eq!("optimal".parse(), Ok(ScaleMode::Optimal));
        assert_eq!("height".parse(), Ok(ScaleMode::Height));
    }

    #[test]
    fn rejects_malformed() {
        for text in [
            "",
            "   ",
            "Next",
            "nope",
            "none",
            "next 1",
            "skip",
            "skip x",
            "skip 99999999999",
            "skip 1 2",
            "pan",
            "pan north",
            "scale",
            "scale Fit",
            "scale fit fit",
            "mode",
            "mode slideshow",
            "exec",
            "exec   ",
            "exec ''",
            "exec 'a",
            "exec a \"b",
            "exec a \"b\\",
            "exec a \\",
            "exec {file}",
            "exec {files}",
            "exec ./{file} x",
            "exec a --in={files}",
            "exec a {files}{files}",
        ] {
            let error = Action::parse(text).expect_err(text);
            assert!(!error.to_string().is_empty());
        }
    }

    #[test]
    fn splits_like_a_shell() {
        let e = exec(r#"exec a 'b c' "d \" \\ \n" e\ f '' g'h'"i" $HOME *"#);
        assert_eq!(
            e.words,
            ["a", "b c", r#"d " \ \n"#, "e f", "", "ghi", "$HOME", "*"]
        );
    }

    #[test]
    fn expands_placeholders() {
        let file = PathBuf::from(OsString::from_vec(b"a \xff {files}".to_vec()));
        let files = [file.clone(), PathBuf::from("{file}; rm")];
        let argv = exec("exec p -- {files} --in={file}:{file} {file}").argv(&file, &files);
        let bytes: Vec<&[u8]> = argv.iter().map(|a| a.as_bytes()).collect();
        assert_eq!(
            bytes,
            [
                &b"p"[..],
                b"--",
                b"a \xff {files}",
                b"{file}; rm",
                b"--in=a \xff {files}:a \xff {files}",
                b"a \xff {files}",
            ]
        );
        assert_eq!(exec("exec p {files}").argv(&file, &[]), ["p"]);
    }
}
