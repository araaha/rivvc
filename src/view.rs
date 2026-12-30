//! View geometry: which part of the image is on screen, at what size and in
//! which of the eight orientations. All window coordinates are buffer pixels.

/// Offered by manual zooming, ascending. 1.0 is one buffer pixel per image
/// pixel.
pub const ZOOM_STEPS: [f64; 38] = [
    0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0, 1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9,
    2.0, 2.2, 2.4, 2.6, 2.8, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 13.0, 16.0, 20.0, 25.0, 30.0, 35.0,
    40.0, 45.0,
];
const EPSILON: f64 = 1e-6;
/// Bound on the scaled size, so that sampling arithmetic cannot overflow.
const MAX_SIZE: u64 = 1 << 34;

/// How the zoom follows the window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 100%.
    Actual,
    /// Like `Fit`, but small images are not enlarged.
    Optimal,
    /// All of the image, as large as the window allows.
    #[default]
    Fit,
    /// Covers the window.
    Fill,
    Width,
    Height,
}

/// One of the eight ways to rotate and mirror a picture. The shown pixel
/// (x, y) is found by mirroring x and y as flagged and then, if `transpose`,
/// swapping them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Orientation {
    pub transpose: bool,
    pub flip_x: bool,
    pub flip_y: bool,
}

impl Orientation {
    /// Turned a quarter clockwise on screen.
    pub fn rotate_90(self) -> Self {
        Self {
            transpose: !self.transpose,
            flip_x: !self.flip_y,
            flip_y: self.flip_x,
        }
    }

    /// Turned a quarter anticlockwise on screen.
    pub fn rotate_270(self) -> Self {
        Self {
            transpose: !self.transpose,
            flip_x: self.flip_y,
            flip_y: !self.flip_x,
        }
    }

    /// Mirrored left to right on screen.
    pub fn flip_horizontal(self) -> Self {
        Self {
            flip_x: !self.flip_x,
            ..self
        }
    }

    /// Mirrored top to bottom on screen.
    pub fn flip_vertical(self) -> Self {
        Self {
            flip_y: !self.flip_y,
            ..self
        }
    }
}

/// What a renderer needs to draw a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// Top left corner of the scaled image in the window; negative when it
    /// sticks out.
    pub x: i64,
    pub y: i64,
    /// Size of the whole scaled image, after orientation.
    pub width: u64,
    pub height: u64,
    pub orientation: Orientation,
    pub antialias: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    image: (u32, u32),
    window: (u32, u32),
    /// `None` after manual zooming.
    mode: Option<Mode>,
    manual_zoom: f64,
    /// The point of the oriented image at the window centre, in 0..=1.
    centre: (f64, f64),
    orientation: Orientation,
    antialias: bool,
    /// What a new image is shown with.
    default_mode: Mode,
    /// A new image is shown with the zoom of the last one instead.
    keep_zoom: bool,
}

impl View {
    pub fn new(image_w: u32, image_h: u32, window_w: u32, window_h: u32) -> Self {
        Self {
            image: (image_w.max(1), image_h.max(1)),
            window: (window_w, window_h),
            mode: Some(Mode::Fit),
            manual_zoom: 1.0,
            centre: (0.5, 0.5),
            orientation: Orientation::default(),
            antialias: true,
            default_mode: Mode::Fit,
            keep_zoom: false,
        }
    }

    /// Sets the zoom new images get, and this one.
    pub fn set_zoom_policy(&mut self, default_mode: Mode, keep_zoom: bool) {
        self.default_mode = default_mode;
        self.keep_zoom = keep_zoom;
        self.set_mode(default_mode);
    }

    /// Shows another image: centred, upright and in the default mode, unless
    /// the zoom is kept. Antialiasing stays.
    pub fn set_image(&mut self, width: u32, height: u32) {
        let (mode, manual_zoom) = if self.keep_zoom {
            (self.mode, self.manual_zoom)
        } else {
            (Some(self.default_mode), 1.0)
        };
        *self = Self {
            mode,
            manual_zoom,
            antialias: self.antialias,
            default_mode: self.default_mode,
            keep_zoom: self.keep_zoom,
            ..Self::new(width, height, self.window.0, self.window.1)
        };
    }

    /// Back to fit, centred and upright.
    pub fn reset(&mut self) {
        self.set_image(self.image.0, self.image.1);
    }

    pub fn set_window(&mut self, width: u32, height: u32) {
        self.window = (width, height);
        self.clamp();
    }

    pub fn mode(&self) -> Option<Mode> {
        self.mode
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = Some(mode);
        self.centre = (0.5, 0.5);
        self.clamp();
    }

    pub fn orientation(&self) -> Orientation {
        self.orientation
    }

    pub fn antialias(&self) -> bool {
        self.antialias
    }

    pub fn set_antialias(&mut self, on: bool) {
        self.antialias = on;
    }

    pub fn toggle_antialias(&mut self) {
        self.antialias = !self.antialias;
    }

    /// Image size as shown.
    fn oriented(&self) -> (u32, u32) {
        let (w, h) = self.image;
        if self.orientation.transpose {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// The zoom of the current mode as an exact fraction.
    fn ratio(&self, mode: Mode) -> (u32, u32) {
        let (iw, ih) = self.oriented();
        let (ww, wh) = (self.window.0.max(1), self.window.1.max(1));
        // Whether the width is what limits fitting.
        let wide = u64::from(ww) * u64::from(ih) <= u64::from(wh) * u64::from(iw);
        let (fit, fill) = if wide {
            ((ww, iw), (wh, ih))
        } else {
            ((wh, ih), (ww, iw))
        };
        match mode {
            Mode::Actual => (1, 1),
            Mode::Optimal if fit.0 >= fit.1 => (1, 1),
            Mode::Optimal | Mode::Fit => fit,
            Mode::Fill => fill,
            Mode::Width => (ww, iw),
            Mode::Height => (wh, ih),
        }
    }

    /// Buffer pixels per image pixel.
    pub fn zoom(&self) -> f64 {
        self.mode.map_or(self.manual_zoom, |mode| {
            let (num, den) = self.ratio(mode);
            f64::from(num) / f64::from(den)
        })
    }

    /// Size of the whole scaled image, rounded to whole pixels.
    fn size(&self) -> (u64, u64) {
        let (iw, ih) = self.oriented();
        let side = |s: u32| {
            let size = match self.mode {
                Some(mode) => {
                    let (num, den) = self.ratio(mode);
                    (u64::from(s) * u64::from(num) + u64::from(den) / 2) / u64::from(den)
                }
                None => (f64::from(s) * self.manual_zoom).round() as u64,
            };
            size.clamp(1, MAX_SIZE)
        };
        (side(iw), side(ih))
    }

    pub fn placement(&self) -> Placement {
        let (w, h) = self.size();
        let axis = |size: u64, window: u32, centre: f64| {
            let (size, window) = (size as i64, i64::from(window));
            if size <= window {
                (window - size) / 2
            } else {
                let off = (centre * size as f64 - window as f64 / 2.0).round() as i64;
                -off.clamp(0, size - window)
            }
        };
        Placement {
            x: axis(w, self.window.0, self.centre.0),
            y: axis(h, self.window.1, self.centre.1),
            width: w,
            height: h,
            orientation: self.orientation,
            antialias: self.antialias,
        }
    }

    /// Keeps the image covering the window, or centred where it is smaller.
    fn clamp(&mut self) {
        let (w, h) = self.size();
        let axis = |size: u64, window: u32, centre: f64| {
            let half = f64::from(window) / 2.0 / size as f64;
            if half >= 0.5 {
                0.5
            } else {
                centre.clamp(half, 1.0 - half)
            }
        };
        self.centre = (
            axis(w, self.window.0, self.centre.0),
            axis(h, self.window.1, self.centre.1),
        );
    }

    /// Next step up, keeping the window centre in place.
    pub fn zoom_in(&mut self) {
        let (x, y) = self.middle();
        self.zoom_in_at(x, y);
    }

    pub fn zoom_out(&mut self) {
        let (x, y) = self.middle();
        self.zoom_out_at(x, y);
    }

    /// Next step up, keeping the image point at (x, y) of the window in place.
    pub fn zoom_in_at(&mut self, x: f64, y: f64) {
        let zoom = self.zoom();
        if let Some(&next) = ZOOM_STEPS.iter().find(|&&s| s > zoom + EPSILON) {
            self.zoom_to(next, x, y);
        }
    }

    pub fn zoom_out_at(&mut self, x: f64, y: f64) {
        let zoom = self.zoom();
        if let Some(&next) = ZOOM_STEPS.iter().rev().find(|&&s| s < zoom - EPSILON) {
            self.zoom_to(next, x, y);
        }
    }

    fn middle(&self) -> (f64, f64) {
        (
            f64::from(self.window.0) / 2.0,
            f64::from(self.window.1) / 2.0,
        )
    }

    fn zoom_to(&mut self, zoom: f64, x: f64, y: f64) {
        let old = self.size();
        self.mode = None;
        self.manual_zoom = zoom;
        let new = self.size();
        let (mx, my) = self.middle();
        // `from_middle` is the anchor's distance from the window centre.
        let axis = |centre: f64, from_middle: f64, old: u64, new: u64| {
            let under = centre + from_middle / old as f64;
            under - from_middle / new as f64
        };
        self.centre = (
            axis(self.centre.0, x - mx, old.0, new.0),
            axis(self.centre.1, y - my, old.1, new.1),
        );
        self.clamp();
    }

    /// Moves the view by steps of 1/15 of the window: -1 is left or up.
    pub fn pan(&mut self, dx: i32, dy: i32) {
        let step = |window: u32| f64::from((window / 15).max(1));
        self.move_by(
            f64::from(dx) * step(self.window.0),
            f64::from(dy) * step(self.window.1),
        );
    }

    /// Like `pan`, by whole windows.
    pub fn pan_page(&mut self, dx: i32, dy: i32) {
        self.move_by(
            f64::from(dx) * f64::from(self.window.0),
            f64::from(dy) * f64::from(self.window.1),
        );
    }

    /// The pointer dragged the picture by (dx, dy) pixels.
    pub fn drag(&mut self, dx: f64, dy: f64) {
        self.move_by(-dx, -dy);
    }

    fn move_by(&mut self, dx: f64, dy: f64) {
        let (w, h) = self.size();
        self.centre.0 += dx / w as f64;
        self.centre.1 += dy / h as f64;
        self.clamp();
    }

    /// Centres the image.
    pub fn centre(&mut self) {
        self.centre = (0.5, 0.5);
    }

    pub fn rotate_90(&mut self) {
        let (x, y) = self.centre;
        self.turn(self.orientation.rotate_90(), (1.0 - y, x));
    }

    pub fn rotate_270(&mut self) {
        let (x, y) = self.centre;
        self.turn(self.orientation.rotate_270(), (y, 1.0 - x));
    }

    pub fn flip_horizontal(&mut self) {
        let (x, y) = self.centre;
        self.turn(self.orientation.flip_horizontal(), (1.0 - x, y));
    }

    pub fn flip_vertical(&mut self) {
        let (x, y) = self.centre;
        self.turn(self.orientation.flip_vertical(), (x, 1.0 - y));
    }

    fn turn(&mut self, orientation: Orientation, centre: (f64, f64)) {
        self.orientation = orientation;
        self.centre = centre;
        self.clamp();
    }
}

#[cfg(test)]
mod tests;
