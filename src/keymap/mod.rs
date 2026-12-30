//! Vim-like key bindings, independent of Wayland.
//!
//! Sequences are written as in vim: `gg`, `<C-s>`, `<S-Tab>`, `<A-x>`,
//! `<D-x>` (super), `<Space>`, `<CR>`, `<Esc>`, `<Tab>`, `<BS>`, `<Del>`,
//! `<Left>`, `<Right>`, `<Up>`, `<Down>`, `<Home>`, `<End>`, `<PageUp>`,
//! `<PageDown>`, `<F1>` to `<F12>`, `<KPAdd>`, `<KPSubtract>` and `<lt>`.
//! Names are case-insensitive; single characters are not. Shift is part of a
//! printable character, so `<S-a>` is `A` and `<S-+>` is an error.
//!
//! [`Engine`] turns key presses into actions:
//!
//! - A digit typed before a sequence is a count, unless a binding starts with
//!   it. `0` is a count digit only after another digit, and then always is.
//! - A binding that also starts a longer one waits for the next key, or for
//!   [`Keymap::timeout`].
//! - When a key does not extend the pending keys, the longest binding among
//!   them runs, then the remaining keys and the new one are read afresh. With
//!   no such binding, the count, the pending keys and the new key are all
//!   dropped, as vim drops an invalid command.
//! - `<Esc>` with anything pending only cancels it.

mod defaults;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::ops::Bound;
use std::time::{Duration, Instant};

use crate::action::{Action, ActionError, Mode};

const MAX_COUNT: u32 = 999_999;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_: bool,
}

/// A key press as the keyboard reports it.
#[derive(Debug, Clone, Copy)]
pub struct KeyInput {
    /// The XKB key symbol.
    pub sym: u32,
    /// The text the key produces, if any.
    pub text: Option<char>,
    pub mods: Mods,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Named {
    Space,
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    /// 1 to 12.
    F(u8),
    KpAdd,
    KpSubtract,
}

/// Notation names; the first one of a key is the one displayed.
const NAMES: [(&str, Named); 16] = [
    ("Space", Named::Space),
    ("CR", Named::Enter),
    ("Esc", Named::Escape),
    ("Tab", Named::Tab),
    ("BS", Named::Backspace),
    ("Del", Named::Delete),
    ("Left", Named::Left),
    ("Right", Named::Right),
    ("Up", Named::Up),
    ("Down", Named::Down),
    ("Home", Named::Home),
    ("End", Named::End),
    ("PageUp", Named::PageUp),
    ("PageDown", Named::PageDown),
    ("KPAdd", Named::KpAdd),
    ("KPSubtract", Named::KpSubtract),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyCode {
    Char(char),
    Named(Named),
}

/// A normalised key with its modifiers. For a character, Shift is folded into
/// the character and `mods.shift` is false.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    code: KeyCode,
    mods: Mods,
}

/// The single-character case mapping of `c`, or `c` if there is none.
fn with_case(c: char, upper: bool) -> char {
    fn single(mut mapped: impl Iterator<Item = char>) -> Option<char> {
        let first = mapped.next()?;
        mapped.next().is_none().then_some(first)
    }
    let mapped = if upper {
        single(c.to_uppercase())
    } else {
        single(c.to_lowercase())
    };
    mapped.unwrap_or(c)
}

impl Key {
    fn new(code: KeyCode, mut mods: Mods) -> Self {
        let code = match code {
            KeyCode::Char(' ') => KeyCode::Named(Named::Space),
            KeyCode::Char(c) => {
                let c = with_case(c, mods.shift);
                mods.shift = false;
                KeyCode::Char(c)
            }
            named => named,
        };
        Self { code, mods }
    }

    pub fn code(&self) -> KeyCode {
        self.code
    }

    pub fn mods(&self) -> Mods {
        self.mods
    }

    /// `None` for modifiers and keys that cannot be bound.
    pub fn from_input(input: KeyInput) -> Option<Self> {
        use KeyCode::Char;
        use Named::*;

        let mut mods = input.mods;
        let named = match input.sym {
            // Shift_L to Hyper_R, ISO_Level3_Shift, ISO_Level5_Shift,
            // Mode_switch and Num_Lock.
            0xffe1..=0xffee | 0xfe03 | 0xfe11 | 0xff7e | 0xff7f => return None,
            0x20 | 0xff80 => Some(Space),
            0xff0d | 0xff8d => Some(Enter),
            0xff1b => Some(Escape),
            0xff09 | 0xff89 => Some(Tab),
            // ISO_Left_Tab
            0xfe20 => {
                mods.shift = true;
                Some(Tab)
            }
            0xff08 => Some(Backspace),
            0xffff | 0xff9f => Some(Delete),
            0xff51 | 0xff96 => Some(Left),
            0xff52 | 0xff97 => Some(Up),
            0xff53 | 0xff98 => Some(Right),
            0xff54 | 0xff99 => Some(Down),
            0xff50 | 0xff95 => Some(Home),
            0xff57 | 0xff9c => Some(End),
            0xff55 | 0xff9a => Some(PageUp),
            0xff56 | 0xff9b => Some(PageDown),
            sym @ 0xffbe..=0xffc9 => Some(F((sym - 0xffbe + 1) as u8)),
            0xffab => Some(KpAdd),
            0xffad => Some(KpSubtract),
            _ => None,
        };
        if let Some(named) = named {
            return Some(Self::new(KeyCode::Named(named), mods));
        }
        let c = match input.sym {
            sym @ (0x21..=0x7e | 0xa0..=0xff) => char::from_u32(sym),
            sym @ 0x0100_0000..=0x0110_ffff => char::from_u32(sym - 0x0100_0000),
            // Keypad digits.
            sym @ 0xffb0..=0xffb9 => char::from_u32(sym - 0xffb0 + u32::from('0')),
            _ => input.text,
        };
        c.filter(|c| !c.is_control())
            .map(|c| Self::new(Char(c), mods))
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Mods {
            ctrl,
            alt,
            shift,
            super_,
        } = self.mods;
        let plain = self.mods == Mods::default();
        match self.code {
            KeyCode::Char(c) if plain && c != '<' => return f.write_char(c),
            _ => f.write_char('<')?,
        }
        for (on, prefix) in [(ctrl, "C-"), (alt, "A-"), (shift, "S-"), (super_, "D-")] {
            if on {
                f.write_str(prefix)?;
            }
        }
        match self.code {
            KeyCode::Char('<') => f.write_str("lt")?,
            KeyCode::Char(c) => f.write_char(c)?,
            KeyCode::Named(Named::F(n)) => write!(f, "F{n}")?,
            KeyCode::Named(named) => {
                let name = NAMES.iter().find(|(_, n)| *n == named);
                f.write_str(name.map_or("", |(name, _)| name))?;
            }
        }
        f.write_char('>')
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    Empty,
    /// A space or control character written literally.
    Literal(char),
    /// A `<` that does not start a key; write `<lt>`.
    Unclosed,
    UnknownKey(String),
    /// Shift on a printable character.
    Shift(char),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty key sequence"),
            Self::Literal(' ') => f.write_str("write a space as <Space>"),
            Self::Literal(c) => write!(f, "control character {c:?} in key sequence"),
            Self::Unclosed => f.write_str("unclosed '<' (write a literal one as <lt>)"),
            Self::UnknownKey(name) => write!(f, "unknown key <{name}>"),
            Self::Shift(c) => write!(
                f,
                "Shift cannot modify {c:?}; write the shifted character itself"
            ),
        }
    }
}

impl std::error::Error for KeyError {}

/// Parses a sequence in notation form.
pub fn parse_keys(s: &str) -> Result<Vec<Key>, KeyError> {
    let mut keys = Vec::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if c == ' ' || c.is_control() {
            return Err(KeyError::Literal(c));
        }
        if c == '<' {
            let (key, after) = parse_bracketed(&rest[1..])?;
            keys.push(key);
            rest = after;
        } else {
            let mods = Mods {
                shift: c.is_uppercase(),
                ..Mods::default()
            };
            keys.push(Key::new(KeyCode::Char(c), mods));
            rest = &rest[c.len_utf8()..];
        }
    }
    if keys.is_empty() {
        return Err(KeyError::Empty);
    }
    Ok(keys)
}

/// Parses what follows a `<`, returning the key and what follows its `>`.
fn parse_bracketed(mut s: &str) -> Result<(Key, &str), KeyError> {
    let mut mods = Mods::default();
    while let [m, b'-', ..] = s.as_bytes() {
        match m.to_ascii_uppercase() {
            b'C' => mods.ctrl = true,
            b'A' => mods.alt = true,
            b'S' => mods.shift = true,
            b'D' => mods.super_ = true,
            _ => break,
        }
        s = &s[2..];
    }
    // The first character belongs to the name even if it is `>`.
    let first = s.chars().next().ok_or(KeyError::Unclosed)?;
    let end = s[first.len_utf8()..].find('>').ok_or(KeyError::Unclosed)? + first.len_utf8();
    let (name, after) = (&s[..end], &s[end + 1..]);
    let unknown = || KeyError::UnknownKey(name.into());

    let mut chars = name.chars();
    let code = match (chars.next(), chars.next()) {
        // A lone character needs a modifier: `<a>` is a mistake.
        (Some(c), None) if mods != Mods::default() && c != ' ' && !c.is_control() => {
            if mods.shift && with_case(c, true) == with_case(c, false) {
                return Err(KeyError::Shift(c));
            }
            // `<C-M>` means Ctrl+Shift+m.
            mods.shift |= c.is_uppercase();
            KeyCode::Char(c)
        }
        _ if name.eq_ignore_ascii_case("lt") => {
            if mods.shift {
                return Err(KeyError::Shift('<'));
            }
            KeyCode::Char('<')
        }
        _ => {
            let named = NAMES
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|&(_, named)| named);
            let function = || {
                let digits = name.strip_prefix(['F', 'f'])?;
                let n: u8 = digits.parse().ok()?;
                ((1..=12).contains(&n) && digits == n.to_string()).then_some(Named::F(n))
            };
            KeyCode::Named(named.or_else(function).ok_or_else(unknown)?)
        }
    };
    Ok((Key::new(code, mods), after))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    Key(KeyError),
    Action(ActionError),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(e) => e.fmt(f),
            Self::Action(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for BindError {}

type Bindings = BTreeMap<Vec<Key>, Action>;

/// The bindings of each mode. `Default` gives the built-in ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    viewer: Bindings,
    gallery: Bindings,
    /// How long an ambiguous sequence waits for its next key.
    pub timeout: Duration,
}

impl Keymap {
    /// A keymap without bindings.
    pub fn empty() -> Self {
        Self {
            viewer: Bindings::new(),
            gallery: Bindings::new(),
            timeout: Duration::from_millis(1000),
        }
    }

    fn bindings(&self, mode: Mode) -> &Bindings {
        match mode {
            Mode::Viewer => &self.viewer,
            Mode::Gallery => &self.gallery,
        }
    }

    fn bindings_mut(&mut self, mode: Mode) -> &mut Bindings {
        match mode {
            Mode::Viewer => &mut self.viewer,
            Mode::Gallery => &mut self.gallery,
        }
    }

    /// Binds a sequence, replacing any previous binding. An empty sequence is
    /// ignored.
    pub fn bind(&mut self, mode: Mode, keys: &[Key], action: Action) {
        if !keys.is_empty() {
            self.bindings_mut(mode).insert(keys.to_vec(), action);
        }
    }

    /// Returns whether the sequence was bound.
    pub fn unbind(&mut self, mode: Mode, keys: &[Key]) -> bool {
        self.bindings_mut(mode).remove(keys).is_some()
    }

    /// Removes every binding that runs a command.
    pub fn unbind_exec(&mut self) {
        for bindings in [&mut self.viewer, &mut self.gallery] {
            bindings.retain(|_, action| !matches!(action, Action::Exec(_)));
        }
    }

    pub fn get(&self, mode: Mode, keys: &[Key]) -> Option<&Action> {
        self.bindings(mode).get(keys)
    }

    /// Binds from configuration text. The action `none` or an empty one
    /// unbinds.
    pub fn set(&mut self, mode: Mode, keys: &str, action: &str) -> Result<(), BindError> {
        let keys = parse_keys(keys).map_err(BindError::Key)?;
        match action.trim() {
            "" | "none" => {
                self.unbind(mode, &keys);
            }
            action => {
                let action = Action::parse(action).map_err(BindError::Action)?;
                self.bind(mode, &keys, action);
            }
        }
        Ok(())
    }

    /// Whether a binding is longer than `keys` and starts with them.
    fn has_longer(&self, mode: Mode, keys: &[Key]) -> bool {
        // Sequences sort directly before their extensions.
        self.bindings(mode)
            .range::<[Key], _>((Bound::Excluded(keys), Bound::Unbounded))
            .next()
            .is_some_and(|(k, _)| k.starts_with(keys))
    }

    /// The length of the longest binding that starts `keys`.
    fn bound_prefix(&self, mode: Mode, keys: &[Key]) -> Option<usize> {
        (1..=keys.len())
            .rev()
            .find(|&n| self.get(mode, &keys[..n]).is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub action: Action,
    pub count: Option<u32>,
}

/// The state of a partly typed command.
#[derive(Debug, Default)]
pub struct Engine {
    keys: Vec<Key>,
    count: Option<u32>,
    /// The mode the pending input was typed in.
    mode: Option<Mode>,
    deadline: Option<Instant>,
    pending: String,
}

impl Engine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handles a key press. More than one match means that an ambiguous
    /// binding ran before the new key was handled.
    pub fn feed(
        &mut self,
        keymap: &Keymap,
        mode: Mode,
        input: KeyInput,
        now: Instant,
    ) -> Vec<Match> {
        let mut out = Vec::new();
        let Some(key) = Key::from_input(input) else {
            return out;
        };
        self.enter(mode);
        // The caller may not have called `timeout` in time.
        if self.deadline.is_some_and(|d| now >= d) {
            self.resolve(keymap, now, &mut out);
        }
        let escape = key == Key::new(KeyCode::Named(Named::Escape), Mods::default());
        if escape && (!self.keys.is_empty() || self.count.is_some()) {
            self.clear();
        } else {
            self.push(keymap, key, now, &mut out);
        }
        self.describe();
        out
    }

    /// When to call [`Engine::timeout`].
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Runs the ambiguous binding if its deadline has passed. Keys typed after
    /// it are read again, so there may be several matches, or a new deadline.
    pub fn timeout(&mut self, keymap: &Keymap, mode: Mode, now: Instant) -> Vec<Match> {
        let mut out = Vec::new();
        self.enter(mode);
        if self.deadline.is_some_and(|d| now >= d) {
            self.resolve(keymap, now, &mut out);
        }
        self.describe();
        out
    }

    /// The count and keys typed so far, in notation form.
    pub fn pending(&self) -> &str {
        &self.pending
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.count = None;
        self.deadline = None;
        self.pending.clear();
    }

    fn enter(&mut self, mode: Mode) {
        if self.mode != Some(mode) {
            self.clear();
            self.mode = Some(mode);
        }
    }

    fn describe(&mut self) {
        self.pending.clear();
        // Writing to a `String` cannot fail.
        if let Some(count) = self.count {
            let _ = write!(self.pending, "{count}");
        }
        for key in &self.keys {
            let _ = write!(self.pending, "{key}");
        }
    }

    fn push(&mut self, keymap: &Keymap, key: Key, now: Instant, out: &mut Vec<Match>) {
        let Some(mode) = self.mode else {
            return;
        };
        if self.keys.is_empty()
            && let KeyCode::Char(c @ '0'..='9') = key.code
            && key.mods == Mods::default()
        {
            let digit = u32::from(c) - u32::from('0');
            let starts_binding =
                || keymap.get(mode, &[key]).is_some() || keymap.has_longer(mode, &[key]);
            let counts = match digit {
                0 => self.count.is_some(),
                _ => !starts_binding(),
            };
            if counts {
                let count = self.count.unwrap_or(0).saturating_mul(10) + digit;
                self.count = Some(count.min(MAX_COUNT));
                return;
            }
        }

        self.keys.push(key);
        let bound = keymap.get(mode, &self.keys);
        if keymap.has_longer(mode, &self.keys) {
            self.deadline = keymap
                .bound_prefix(mode, &self.keys)
                .and_then(|_| now.checked_add(keymap.timeout));
        } else if let Some(action) = bound {
            let action = action.clone();
            self.keys.clear();
            self.deadline = None;
            self.emit(action, out);
        } else {
            self.keys.pop();
            if self.keys.is_empty() {
                self.clear();
            } else if self.resolve(keymap, now, out) {
                self.push(keymap, key, now, out);
            }
        }
    }

    /// Ends the pending sequence: runs the longest binding that starts it and
    /// reads the other keys again. Without one, drops everything and returns
    /// false.
    fn resolve(&mut self, keymap: &Keymap, now: Instant, out: &mut Vec<Match>) -> bool {
        let keys = std::mem::take(&mut self.keys);
        self.deadline = None;
        let found = self.mode.and_then(|mode| {
            let n = keymap.bound_prefix(mode, &keys)?;
            Some((n, keymap.get(mode, &keys[..n])?.clone()))
        });
        let Some((n, action)) = found else {
            self.count = None;
            return false;
        };
        self.emit(action, out);
        for &key in &keys[n..] {
            self.push(keymap, key, now, out);
        }
        true
    }

    fn emit(&mut self, action: Action, out: &mut Vec<Match>) {
        // Keys that follow are looked up in the mode this action leads to.
        if let Action::SwitchMode(mode) = action {
            self.mode = Some(mode);
        }
        out.push(Match {
            action,
            count: self.count.take(),
        });
    }
}
