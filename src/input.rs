//! What clicks and the wheel mean. No protocol here.

use rivvc::action::Action;

/// Shift, Control, the locks, level shifts and the like.
pub fn is_modifier(sym: u32) -> bool {
    matches!(sym, 0xffe1..=0xffee | 0xfe01..=0xfe13 | 0xff7e | 0xff7f)
}

/// What a left click at `x` does in a window `width` wide.
pub fn click(x: f64, width: f64) -> Option<Action> {
    if x < width / 3.0 {
        Some(Action::Previous)
    } else if x >= width * 2.0 / 3.0 {
        Some(Action::Next)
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
    use rivvc::action::Mode;

    #[test]
    fn modifiers_and_repeating_actions() {
        // Shift_L, Control_R, Caps_Lock, Super_L, ISO_Level3_Shift, Num_Lock.
        for sym in [0xffe1, 0xffe4, 0xffe5, 0xffeb, 0xfe03, 0xff7f] {
            assert!(is_modifier(sym), "{sym:#x}");
        }
        assert!(!is_modifier(u32::from('q')) && !is_modifier(0xff51));
        assert!(Action::Next.repeats() && Action::ZoomOut.repeats());
        assert!(Action::MarkNext.repeats() && Action::SwitchMode(Mode::Viewer).repeats());
        assert!(!Action::Quit.repeats() && !Action::Remove.repeats());
        assert!(!Action::ToggleMark.repeats() && !Action::WriteOrder.repeats());
    }

    #[test]
    fn click_zones_are_thirds() {
        assert_eq!(click(0.0, 900.0), Some(Action::Previous));
        assert_eq!(click(299.9, 900.0), Some(Action::Previous));
        assert_eq!(click(300.0, 900.0), None);
        assert_eq!(click(599.9, 900.0), None);
        assert_eq!(click(600.0, 900.0), Some(Action::Next));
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
