//! What the user can ask for, whatever key or button asked.

use rivvc::browse::Nav;
use rivvc::view::Mode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    Fullscreen,
    Go(Nav),
    /// Steps: -1 is left or up.
    Pan(i32, i32),
    PanPage(i32, i32),
    ZoomIn,
    ZoomOut,
    Show(Mode),
    Centre,
    Rotate90,
    Rotate270,
    FlipHorizontal,
    FlipVertical,
    Antialias,
}

impl Action {
    /// Holding the key does it again and again.
    pub fn repeats(self) -> bool {
        matches!(
            self,
            Self::Go(_) | Self::Pan(..) | Self::PanPage(..) | Self::ZoomIn | Self::ZoomOut
        )
    }
}
