use super::defaults::{GALLERY, VIEWER};
use super::*;
use crate::action::Direction;

const NONE: Mods = Mods {
    ctrl: false,
    alt: false,
    shift: false,
    super_: false,
};
const CTRL: Mods = Mods { ctrl: true, ..NONE };
const SHIFT: Mods = Mods {
    shift: true,
    ..NONE
};

fn input(sym: u32, mods: Mods) -> KeyInput {
    KeyInput {
        sym,
        text: None,
        mods,
    }
}

fn key(sym: u32, mods: Mods) -> String {
    Key::from_input(input(sym, mods)).map_or_else(String::new, |k| k.to_string())
}

fn ch(c: char) -> KeyInput {
    let mods = if c.is_uppercase() { SHIFT } else { NONE };
    input(u32::from(c), mods)
}

/// Feeds a character sequence, returning all matches.
fn typed(engine: &mut Engine, keymap: &Keymap, mode: Mode, s: &str) -> Vec<Match> {
    let now = Instant::now();
    s.chars()
        .flat_map(|c| engine.feed(keymap, mode, ch(c), now))
        .collect()
}

fn hit(action: Action, count: Option<u32>) -> Match {
    Match { action, count }
}

fn map(bindings: &[(&str, &str)]) -> Keymap {
    let mut keymap = Keymap::empty();
    for (keys, action) in bindings {
        keymap.set(Mode::Viewer, keys, action).unwrap();
    }
    keymap
}

#[test]
fn defaults_parse_without_duplicates() {
    let keymap = Keymap::default();
    for (mode, table) in [(Mode::Viewer, VIEWER), (Mode::Gallery, GALLERY)] {
        for (keys, action) in table {
            let keys = parse_keys(keys).unwrap();
            assert_eq!(
                keymap.get(mode, &keys),
                Some(&Action::parse(action).unwrap())
            );
        }
        assert_eq!(keymap.bindings(mode).len(), table.len());
    }
}

#[test]
fn notation_round_trips() {
    for s in [
        "gg",
        "<C-s>",
        "<S-Tab>",
        "<A-x>",
        "<D-x>",
        "<Space>",
        "<CR>",
        "<Esc>",
        "<Tab>",
        "<BS>",
        "<Del>",
        "<Left>",
        "<Right>",
        "<Up>",
        "<Down>",
        "<Home>",
        "<End>",
        "<PageUp>",
        "<PageDown>",
        "<F1>",
        "<F12>",
        "<KPAdd>",
        "<KPSubtract>",
        "<lt>",
        "<C-lt>",
        "<C->>",
        "<C-->",
        "<C-A-S-D-Left>",
        "[m",
        ">",
        "é",
    ] {
        let keys = parse_keys(s).unwrap();
        let shown: String = keys.iter().map(Key::to_string).collect();
        assert_eq!(shown, s);
    }
    assert_eq!(parse_keys("<c-cr>"), parse_keys("<C-CR>"));
    assert_eq!(parse_keys("<S-a>"), parse_keys("A"));
    assert_eq!(parse_keys("<C-M>"), parse_keys("<C-S-m>"));
    assert_ne!(parse_keys("<C-M>"), parse_keys("<C-m>"));
}

#[test]
fn bad_notation() {
    for s in [
        "", " ", "a b", "\t", "<", "a<", "<>", "<a>", "<C->", "<C-", "<Nope>", "<F0>", "<F13>",
        "<F01>", "<F+1>", "<X-a>", "<S-+>", "<S-1>", "<S-lt>", "<C- >", "<CR", "<é", "<<", "<C-é",
    ] {
        let error = parse_keys(s).expect_err(s);
        assert!(!error.to_string().is_empty());
    }
}

#[test]
fn case_follows_shift_not_caps_lock() {
    // Caps Lock gives the upper-case symbol without Shift.
    assert_eq!(key(u32::from('Q'), NONE), "q");
    assert_eq!(key(u32::from('q'), NONE), "q");
    assert_eq!(key(u32::from('Q'), SHIFT), "Q");
    // Caps Lock and Shift together may give lower case.
    assert_eq!(key(u32::from('q'), SHIFT), "Q");
    assert_eq!(key(0xc9, NONE), "é");
    assert_eq!(key(0xdf, SHIFT), "ß");
    assert_eq!(key(u32::from('+'), SHIFT), "+");
    assert_eq!(key(u32::from('G'), SHIFT), "G");
}

#[test]
fn normalises_symbols() {
    assert_eq!(key(0xfe20, SHIFT), "<S-Tab>");
    assert_eq!(key(0xfe20, NONE), "<S-Tab>");
    assert_eq!(key(0xff8d, NONE), "<CR>");
    assert_eq!(key(0xffb7, NONE), "7");
    assert_eq!(key(0x20, SHIFT), "<S-Space>");
    assert_eq!(key(0xff51, SHIFT), "<S-Left>");
    assert_eq!(key(0xffc9, NONE), "<F12>");
    assert_eq!(key(0xffab, NONE), "<KPAdd>");
    assert_eq!(key(0x0100_0107, SHIFT), "Ć");
    let mut cyrillic = input(0x6c1, NONE);
    cyrillic.text = Some('а');
    assert_eq!(Key::from_input(cyrillic).unwrap().to_string(), "а");
    let mut ctrl = input(u32::from('s'), CTRL);
    ctrl.text = Some('\u{13}');
    assert_eq!(Key::from_input(ctrl).unwrap().to_string(), "<C-s>");
    for sym in (0xffe1..=0xffee).chain([0xfe03, 0, 0xfffffff]) {
        assert_eq!(Key::from_input(input(sym, SHIFT)), None);
    }
}

#[test]
fn sequences_and_counts() {
    let keymap = Keymap::default();
    let mut engine = Engine::new();
    let e = &mut engine;
    assert_eq!(
        typed(e, &keymap, Mode::Viewer, "5l"),
        [hit(Action::Pan(Direction::Right), Some(5))]
    );
    assert!(typed(e, &keymap, Mode::Gallery, "40g").is_empty());
    assert_eq!(e.pending(), "40g");
    assert_eq!(e.deadline(), None);
    assert_eq!(
        typed(e, &keymap, Mode::Gallery, "m"),
        [hit(Action::MoveToPosition, Some(40))]
    );
    assert_eq!(e.pending(), "");
    // A leading zero is not a count.
    assert_eq!(
        typed(e, &keymap, Mode::Gallery, "0j"),
        [
            hit(Action::RowStart, None),
            hit(Action::Move(Direction::Down), None)
        ]
    );
    assert_eq!(
        typed(e, &keymap, Mode::Gallery, "10j$"),
        [
            hit(Action::Move(Direction::Down), Some(10)),
            hit(Action::RowEnd, None)
        ]
    );
    assert!(typed(e, &keymap, Mode::Gallery, "99999999999999").is_empty());
    assert_eq!(e.pending(), "999999");
}

#[test]
fn bound_digits() {
    let keymap = map(&[("0", "first"), ("5", "last"), ("g1", "next"), ("j", "quit")]);
    let mut e = Engine::new();
    let run = |e: &mut Engine, s| typed(e, &keymap, Mode::Viewer, s);
    assert_eq!(run(&mut e, "0"), [hit(Action::First, None)]);
    assert_eq!(run(&mut e, "5"), [hit(Action::Last, None)]);
    assert_eq!(run(&mut e, "10j"), [hit(Action::Quit, Some(10))]);
    assert_eq!(run(&mut e, "15"), [hit(Action::Last, Some(1))]);
    assert_eq!(run(&mut e, "2g1"), [hit(Action::Next, Some(2))]);
}

#[test]
fn mismatch_drops_everything() {
    let keymap = Keymap::default();
    let mut e = Engine::new();
    assert!(typed(&mut e, &keymap, Mode::Gallery, "3gj").is_empty());
    assert_eq!(e.pending(), "");
    assert!(typed(&mut e, &keymap, Mode::Gallery, "3t").is_empty());
    assert_eq!(e.pending(), "");
    assert_eq!(
        typed(&mut e, &keymap, Mode::Gallery, "j"),
        [hit(Action::Move(Direction::Down), None)]
    );
}

#[test]
fn ambiguity() {
    let keymap = map(&[("a", "next"), ("ab", "previous"), ("j", "quit")]);
    let mut e = Engine::new();
    let now = Instant::now();
    let later = now + Duration::from_millis(1000);

    assert!(e.feed(&keymap, Mode::Viewer, ch('3'), now).is_empty());
    assert!(e.feed(&keymap, Mode::Viewer, ch('a'), now).is_empty());
    assert_eq!(e.deadline(), Some(later));
    assert!(e.timeout(&keymap, Mode::Viewer, now).is_empty());
    assert_eq!(
        e.timeout(&keymap, Mode::Viewer, later),
        [hit(Action::Next, Some(3))]
    );
    assert_eq!((e.deadline(), e.pending()), (None, ""));

    assert_eq!(
        typed(&mut e, &keymap, Mode::Viewer, "ab"),
        [hit(Action::Previous, None)]
    );
    assert_eq!(e.deadline(), None);

    assert_eq!(
        typed(&mut e, &keymap, Mode::Viewer, "2aj"),
        [hit(Action::Next, Some(2)), hit(Action::Quit, None)]
    );

    // A missed timer is applied by the next key.
    e.feed(&keymap, Mode::Viewer, ch('a'), now);
    assert_eq!(
        e.feed(&keymap, Mode::Viewer, ch('b'), later),
        [hit(Action::Next, None)]
    );
}

#[test]
fn replays_keys_after_a_shorter_binding() {
    let keymap = map(&[
        ("a", "next"),
        ("abc", "previous"),
        ("b", "quit"),
        ("x", "last"),
    ]);
    let mut e = Engine::new();
    assert_eq!(
        typed(&mut e, &keymap, Mode::Viewer, "abx"),
        [
            hit(Action::Next, None),
            hit(Action::Quit, None),
            hit(Action::Last, None)
        ]
    );
    let now = Instant::now();
    e.feed(&keymap, Mode::Viewer, ch('a'), now);
    e.feed(&keymap, Mode::Viewer, ch('b'), now);
    assert_eq!(
        e.timeout(&keymap, Mode::Viewer, now + keymap.timeout),
        [hit(Action::Next, None), hit(Action::Quit, None)]
    );
}

#[test]
fn key_after_mode_switch_uses_new_mode() {
    let mut keymap = map(&[("a", "mode gallery"), ("ab", "next")]);
    keymap.set(Mode::Gallery, "j", "quit").unwrap();
    let mut e = Engine::new();
    assert_eq!(
        typed(&mut e, &keymap, Mode::Viewer, "aj"),
        [
            hit(Action::SwitchMode(Mode::Gallery), None),
            hit(Action::Quit, None)
        ]
    );
}

#[test]
fn escape_modifiers_and_mode_change() {
    let keymap = Keymap::default();
    let mut e = Engine::new();
    let now = Instant::now();
    let esc = input(0xff1b, NONE);

    typed(&mut e, &keymap, Mode::Gallery, "2g");
    assert!(e.feed(&keymap, Mode::Gallery, esc, now).is_empty());
    assert_eq!(e.pending(), "");
    assert_eq!(
        e.feed(&keymap, Mode::Gallery, esc, now),
        [hit(Action::Cancel, None)]
    );

    typed(&mut e, &keymap, Mode::Gallery, "g");
    // Shift_L must not cancel the sequence.
    assert!(
        e.feed(&keymap, Mode::Gallery, input(0xffe1, NONE), now)
            .is_empty()
    );
    assert_eq!(
        typed(&mut e, &keymap, Mode::Gallery, "H"),
        [hit(Action::MoveToStart, None)]
    );

    typed(&mut e, &keymap, Mode::Gallery, "7g");
    assert_eq!(
        typed(&mut e, &keymap, Mode::Viewer, "l"),
        [hit(Action::Pan(Direction::Right), None)]
    );

    typed(&mut e, &keymap, Mode::Gallery, "7g");
    e.clear();
    assert_eq!((e.pending(), e.deadline()), ("", None));
}

#[test]
fn override_and_unbind() {
    let mut keymap = Keymap::default();
    let q = parse_keys("q").unwrap();
    keymap.set(Mode::Viewer, "q", "next").unwrap();
    assert_eq!(keymap.get(Mode::Viewer, &q), Some(&Action::Next));
    assert_eq!(keymap.get(Mode::Gallery, &q), Some(&Action::Quit));
    for none in ["none", ""] {
        keymap.set(Mode::Viewer, "q", "next").unwrap();
        keymap.set(Mode::Viewer, "q", none).unwrap();
        assert_eq!(keymap.get(Mode::Viewer, &q), None);
    }
    assert!(!keymap.unbind(Mode::Viewer, &q));
    assert!(matches!(
        keymap.set(Mode::Viewer, "<", "next"),
        Err(BindError::Key(_))
    ));
    assert!(matches!(
        keymap.set(Mode::Viewer, "q", "bogus"),
        Err(BindError::Action(_))
    ));
}
