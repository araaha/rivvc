//! Configuration, key bindings and status bar working together.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rivvc::action::{Action, Direction, Mode};
use rivvc::bar::{self, BarData};
use rivvc::config::Config;
use rivvc::keymap::{Engine, KeyInput, Match, Mods};
use rivvc::render::Rect;
use rivvc::text::TextRenderer;

fn config(text: &str) -> Config {
    let (config, warnings) = Config::parse(text);
    assert!(warnings.is_empty(), "{warnings:?}");
    config
}

/// A key press producing `c`, with Shift as the keyboard would report it.
fn key(c: char, shift: bool) -> KeyInput {
    KeyInput {
        sym: u32::from(c),
        text: Some(c),
        mods: Mods {
            shift,
            ..Mods::default()
        },
    }
}

/// Types characters as a keyboard without Caps Lock would.
fn typed(engine: &mut Engine, config: &Config, mode: Mode, text: &str) -> Vec<Match> {
    let now = Instant::now();
    text.chars()
        .flat_map(|c| engine.feed(&config.keys, mode, key(c, c.is_uppercase()), now))
        .collect()
}

fn hit(action: Action, count: Option<u32>) -> Match {
    Match { action, count }
}

#[test]
fn override_and_unbind_from_config() {
    let config = config(
        r#"
        [keys.viewer]
        "n" = "last"
        "q" = "none"
        "p" = ""
        "<C-x>" = "skip 3"
        "#,
    );
    let mut engine = Engine::new();
    let viewer = Mode::Viewer;
    assert_eq!(
        typed(&mut engine, &config, viewer, "n"),
        [hit(Action::Last, None)]
    );
    assert!(typed(&mut engine, &config, viewer, "qp").is_empty());
    assert_eq!(engine.pending(), "");
    // Other modes keep their bindings.
    assert_eq!(
        typed(&mut engine, &config, Mode::Gallery, "q"),
        [hit(Action::Quit, None)]
    );
    let ctrl_x = KeyInput {
        sym: u32::from('x'),
        text: Some('\u{18}'),
        mods: Mods {
            ctrl: true,
            ..Mods::default()
        },
    };
    assert_eq!(
        engine.feed(&config.keys, viewer, ctrl_x, Instant::now()),
        [hit(Action::Skip(3), None)]
    );
}

#[test]
fn counts_and_sequences() {
    let config = config("");
    let mut engine = Engine::new();
    let gallery = Mode::Gallery;
    assert_eq!(
        typed(&mut engine, &config, gallery, "40gm"),
        [hit(Action::MoveToPosition, Some(40))]
    );
    assert_eq!(
        typed(&mut engine, &config, gallery, "5L"),
        [hit(Action::Nudge(Direction::Right), Some(5))]
    );
    assert!(typed(&mut engine, &config, gallery, "12g").is_empty());
    assert_eq!(engine.pending(), "12g");
    assert_eq!(
        typed(&mut engine, &config, gallery, "g"),
        [hit(Action::First, Some(12))]
    );
    assert_eq!(engine.pending(), "");
    // The count does not leak into the next command.
    assert_eq!(
        typed(&mut engine, &config, gallery, "gg"),
        [hit(Action::First, None)]
    );
    // In the viewer too, where a single `g` does nothing.
    assert!(typed(&mut engine, &config, Mode::Viewer, "g").is_empty());
    assert_eq!(
        typed(&mut engine, &config, Mode::Viewer, "g"),
        [hit(Action::First, None)]
    );
}

#[test]
fn caps_lock_is_not_shift() {
    let config = config("");
    let mut engine = Engine::new();
    let now = Instant::now();
    for (sym, shift, action) in [
        ('q', false, Action::Quit),
        ('Q', true, Action::PrintQuit),
        // Caps Lock: upper-case symbol without Shift.
        ('Q', false, Action::Quit),
        // Caps Lock and Shift: lower-case symbol with Shift.
        ('q', true, Action::PrintQuit),
    ] {
        assert_eq!(
            engine.feed(&config.keys, Mode::Viewer, key(sym, shift), now),
            [hit(action, None)],
            "{sym} shift={shift}"
        );
    }
}

#[test]
fn ambiguity_timeout_uses_the_configured_time() {
    let config = config(
        r#"
        [keys]
        timeout = 250
        [keys.viewer]
        "g" = "first"
        "gm" = "reload"
        "#,
    );
    let mut engine = Engine::new();
    let start = Instant::now();
    let wait = Duration::from_millis(250);
    let feed =
        |engine: &mut Engine, c, at| engine.feed(&config.keys, Mode::Viewer, key(c, false), at);

    assert!(feed(&mut engine, '3', start).is_empty());
    assert!(feed(&mut engine, 'g', start).is_empty());
    assert_eq!(engine.deadline(), Some(start + wait));
    let early = start + wait - Duration::from_millis(1);
    assert!(engine.timeout(&config.keys, Mode::Viewer, early).is_empty());
    assert_eq!(
        engine.timeout(&config.keys, Mode::Viewer, start + wait),
        [hit(Action::First, Some(3))]
    );
    assert_eq!((engine.pending(), engine.deadline()), ("", None));

    // The longer binding within the time.
    assert!(feed(&mut engine, 'g', start).is_empty());
    assert_eq!(feed(&mut engine, 'm', early), [hit(Action::Reload, None)]);
    // A key that does not extend runs the shorter one first.
    assert!(feed(&mut engine, 'g', start).is_empty());
    assert_eq!(
        feed(&mut engine, 'n', start),
        [hit(Action::First, None), hit(Action::Next, None)]
    );
    // A late key without a call to `timeout`.
    assert!(feed(&mut engine, 'g', start).is_empty());
    assert_eq!(
        feed(&mut engine, 'm', start + wait),
        [hit(Action::First, None), hit(Action::ToggleMark, None)]
    );
}

#[test]
fn mode_switch_applies_to_following_keys() {
    let config = config("[keys.viewer]\n\"a\" = \"mode gallery\"\n\"ab\" = \"reload\"");
    let mut engine = Engine::new();
    let now = Instant::now();
    assert!(
        engine
            .feed(&config.keys, Mode::Viewer, key('a', false), now)
            .is_empty()
    );
    // `L` ends the ambiguity and is read in the gallery.
    assert_eq!(
        engine.feed(&config.keys, Mode::Viewer, key('L', true), now),
        [
            hit(Action::SwitchMode(Mode::Gallery), None),
            hit(Action::Nudge(Direction::Right), None)
        ]
    );
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("rivvc-ui-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const STYLE: &str = r##"
[font]
family = "monospace"
size = 12
[bar]
position = "POSITION"
left = ["mode"]
center = []
right = ["index"]
[bar.colors]
background = "#102030"
foreground = "#ffffff"
mode = { fg = "#000000", bg = "#ff0000" }
"##;

const UNTOUCHED: u32 = 0x0102_0304;

fn data() -> BarData<'static> {
    BarData {
        mode: "viewer",
        index: 0,
        count: 3,
        ..BarData::default()
    }
}

#[test]
fn configured_bar_draws_at_every_scale() {
    let cache = TempDir::new("bar");
    for position in ["top", "bottom"] {
        let config = config(&STYLE.replace("POSITION", position));
        let font = &config.font;
        let mut text = match TextRenderer::with_cache_dir(&font.family, font.size, Some(&cache.0)) {
            Ok(text) => text,
            Err(e) => return eprintln!("skipping: no font: {e}"),
        };
        for scale in [1.0, 1.25, 2.0] {
            let width = (400.0 * scale) as u32;
            let (height, stride) = (100u32, width + 7);
            let mut buf = vec![UNTOUCHED; (stride * height) as usize];
            let rect = bar::draw(
                &mut text,
                &mut buf,
                width,
                height,
                stride,
                scale,
                &config.bar,
                &data(),
            );
            let h = bar::height(&mut text, &config.bar, scale);
            assert_eq!(
                h,
                text.metrics(text.px(scale)).height + 2 * (2.0 * scale).round() as u32
            );
            let y = if position == "top" { 0 } else { height - h };
            assert_eq!(
                rect,
                Rect {
                    x: 0,
                    y,
                    width,
                    height: h
                }
            );
            for (i, &p) in buf.iter().enumerate() {
                let (x, row) = (i as u32 % stride, i as u32 / stride);
                let inside = x < width && (y..y + h).contains(&row);
                if inside {
                    assert_eq!(p >> 24, 0xff, "{position} {scale}: hole at {x},{row}");
                } else {
                    assert_eq!(p, UNTOUCHED, "{position} {scale}: spill at {x},{row}");
                }
            }
            let at = |x: u32, row: u32| buf[(row * stride + x) as usize];
            assert_eq!(at(0, y), 0xffff_0000, "mode background");
            assert_eq!(at(width / 2, y), 0xff10_2030, "bar background");
            let has_text =
                (y..y + h).any(|row| (width / 2..width).any(|x| at(x, row) != 0xff10_2030));
            assert!(has_text, "{position} {scale}: no index text");
        }
    }
}

#[test]
fn hidden_bar_draws_nothing() {
    let config = config("[bar]\nvisible = false\n[font]\nfamily = \"monospace\"");
    let cache = TempDir::new("hidden");
    let Ok(mut text) = TextRenderer::with_cache_dir("monospace", 14.0, Some(&cache.0)) else {
        return eprintln!("skipping: no font");
    };
    let mut buf = vec![UNTOUCHED; 200 * 50];
    let rect = bar::draw(&mut text, &mut buf, 200, 50, 200, 2.0, &config.bar, &data());
    assert_eq!(rect.height, 0);
    assert!(buf.iter().all(|&p| p == UNTOUCHED));
}
