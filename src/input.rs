//! What keys, clicks and the wheel mean. No protocol here.

use rivvc::browse::Nav;
use rivvc::view::Mode;

use crate::action::Action;

const SPACE: u32 = 0x20;
const BACKSPACE: u32 = 0xff08;
const LEFT: u32 = 0xff51;
const UP: u32 = 0xff52;
const RIGHT: u32 = 0xff53;
const DOWN: u32 = 0xff54;
const KP_ADD: u32 = 0xffab;
const KP_SUBTRACT: u32 = 0xffad;

const fn key(c: char) -> u32 {
    // Printable ASCII key symbols are the character codes.
    c as u32
}

/// Key symbol, whether Control is held, and what that does.
const BINDINGS: &[(u32, bool, Action)] = {
    use Action::*;
    &[
        (key('q'), false, Quit),
        (key('f'), false, Fullscreen),
        (key('g'), false, Go(Nav::First)),
        (key('G'), false, Go(Nav::Last)),
        (key('n'), false, Go(Nav::Next)),
        (SPACE, false, Go(Nav::Next)),
        (key('p'), false, Go(Nav::Previous)),
        (BACKSPACE, false, Go(Nav::Previous)),
        (key(']'), false, Go(Nav::Skip(10))),
        (key('['), false, Go(Nav::Skip(-10))),
        (key('h'), false, Pan(-1, 0)),
        (key('j'), false, Pan(0, 1)),
        (key('k'), false, Pan(0, -1)),
        (key('l'), false, Pan(1, 0)),
        (LEFT, false, Pan(-1, 0)),
        (DOWN, false, Pan(0, 1)),
        (UP, false, Pan(0, -1)),
        (RIGHT, false, Pan(1, 0)),
        (key('h'), true, PanPage(-1, 0)),
        (key('j'), true, PanPage(0, 1)),
        (key('k'), true, PanPage(0, -1)),
        (key('l'), true, PanPage(1, 0)),
        (LEFT, true, PanPage(-1, 0)),
        (DOWN, true, PanPage(0, 1)),
        (UP, true, PanPage(0, -1)),
        (RIGHT, true, PanPage(1, 0)),
        (key('='), false, ZoomIn),
        (KP_ADD, false, ZoomIn),
        (key('-'), false, ZoomOut),
        (KP_SUBTRACT, false, ZoomOut),
        (key('+'), false, Show(Mode::Actual)),
        (key('z'), false, Centre),
        (key('w'), false, Show(Mode::Optimal)),
        (key('W'), false, Show(Mode::Fit)),
        (key('F'), false, Show(Mode::Fill)),
        (key('e'), false, Show(Mode::Width)),
        (key('E'), false, Show(Mode::Height)),
        (key(','), false, Rotate270),
        (key('.'), false, Rotate90),
        (key('H'), false, FlipHorizontal),
        (key('V'), false, FlipVertical),
        (key('a'), false, Antialias),
    ]
};

pub fn lookup(sym: u32, ctrl: bool) -> Option<Action> {
    let binding = BINDINGS.iter().find(|b| (b.0, b.1) == (sym, ctrl));
    binding.map(|b| b.2)
}

/// Shift, Control, the locks, level shifts and the like.
pub fn is_modifier(sym: u32) -> bool {
    matches!(sym, 0xffe1..=0xffee | 0xfe01..=0xfe13 | 0xff7e | 0xff7f)
}

/// What a left click at `x` does in a window `width` wide.
pub fn click(x: f64, width: f64) -> Option<Action> {
    if x < width / 3.0 {
        Some(Action::Go(Nav::Previous))
    } else if x >= width * 2.0 / 3.0 {
        Some(Action::Go(Nav::Next))
    } else {
        None
    }
}

/// Smooth scrolling distance that makes one step.
const STEP_DISTANCE: f64 = 10.0;
/// `axis_value120` of one notch.
const NOTCH: i32 = 120;
/// Bounds the work one pointer frame can ask for.
const MAX_STEPS: i32 = 32;

/// Turns the vertical scrolling of pointer frames into whole steps.
#[derive(Debug, Default)]
pub struct Wheel {
    /// Of the frame being received.
    distance: f64,
    discrete: Option<i32>,
    value120: Option<i32>,
    /// Left over from earlier frames.
    rest_distance: f64,
    rest_value120: i32,
}

impl Wheel {
    pub fn axis(&mut self, distance: f64) {
        self.distance += distance;
    }

    pub fn discrete(&mut self, notches: i32) {
        self.discrete = Some(self.discrete.unwrap_or(0).saturating_add(notches));
    }

    pub fn value120(&mut self, value: i32) {
        self.value120 = Some(self.value120.unwrap_or(0).saturating_add(value));
    }

    /// The scrolling stopped: a partial step is forgotten.
    pub fn stop(&mut self) {
        self.rest_distance = 0.0;
    }

    /// Ends a frame. Positive steps are downwards.
    pub fn frame(&mut self) -> i32 {
        let distance = std::mem::take(&mut self.distance);
        let steps = match (self.value120.take(), self.discrete.take()) {
            (Some(value), _) => {
                let total = self.rest_value120.saturating_add(value);
                self.rest_value120 = total % NOTCH;
                total / NOTCH
            }
            (None, Some(notches)) => notches,
            (None, None) => {
                let total = self.rest_distance + distance;
                let steps = (total / STEP_DISTANCE).trunc();
                self.rest_distance = total - steps * STEP_DISTANCE;
                steps as i32
            }
        };
        steps.clamp(-MAX_STEPS, MAX_STEPS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_keys_with_and_without_control() {
        assert_eq!(lookup(key('q'), false), Some(Action::Quit));
        assert_eq!(lookup(key('Q'), false), None);
        assert_eq!(lookup(key('q'), true), None);
        assert_eq!(lookup(key('h'), false), Some(Action::Pan(-1, 0)));
        assert_eq!(lookup(key('h'), true), Some(Action::PanPage(-1, 0)));
        assert_eq!(lookup(key('H'), false), Some(Action::FlipHorizontal));
        assert_eq!(lookup(DOWN, true), Some(Action::PanPage(0, 1)));
        assert_eq!(lookup(key('='), false), Some(Action::ZoomIn));
        assert_eq!(lookup(key('+'), false), Some(Action::Show(Mode::Actual)));
    }

    #[test]
    fn no_key_is_bound_twice() {
        for (i, a) in BINDINGS.iter().enumerate() {
            assert!(
                BINDINGS[i + 1..].iter().all(|b| (a.0, a.1) != (b.0, b.1)),
                "{:#x}",
                a.0
            );
        }
    }

    #[test]
    fn modifiers_and_repeating_actions() {
        // Shift_L, Control_R, Caps_Lock, Super_L, ISO_Level3_Shift, Num_Lock.
        for sym in [0xffe1, 0xffe4, 0xffe5, 0xffeb, 0xfe03, 0xff7f] {
            assert!(is_modifier(sym), "{sym:#x}");
        }
        assert!(!is_modifier(key('q')) && !is_modifier(LEFT));
        assert!(Action::Go(Nav::Next).repeats() && Action::ZoomOut.repeats());
        assert!(!Action::Quit.repeats() && !Action::Rotate90.repeats());
    }

    #[test]
    fn click_zones_are_thirds() {
        assert_eq!(click(0.0, 900.0), Some(Action::Go(Nav::Previous)));
        assert_eq!(click(299.9, 900.0), Some(Action::Go(Nav::Previous)));
        assert_eq!(click(300.0, 900.0), None);
        assert_eq!(click(599.9, 900.0), None);
        assert_eq!(click(600.0, 900.0), Some(Action::Go(Nav::Next)));
    }

    #[test]
    fn wheel_notches() {
        let mut w = Wheel::default();
        w.axis(15.0);
        w.value120(120);
        assert_eq!(w.frame(), 1);
        w.axis(-15.0);
        w.discrete(-1);
        assert_eq!(w.frame(), -1);
        // High resolution wheels send parts of a notch.
        for want in [0, 0, 0, 1] {
            w.axis(3.75);
            w.value120(30);
            assert_eq!(w.frame(), want);
        }
        w.value120(i32::MAX);
        assert_eq!(w.frame(), MAX_STEPS);
        assert_eq!(w.frame(), 0);
    }

    #[test]
    fn smooth_scrolling_accumulates() {
        let mut w = Wheel::default();
        let mut feed = |d: f64| {
            w.axis(d);
            w.frame()
        };
        assert_eq!(feed(4.0), 0);
        assert_eq!(feed(4.0), 0);
        assert_eq!(feed(4.0), 1);
        assert_eq!(feed(18.0), 2);
        assert_eq!(feed(-25.0), -2);
        assert_eq!(feed(9.0), 0);
        w.stop();
        w.axis(9.0);
        assert_eq!(w.frame(), 0);
    }
}
