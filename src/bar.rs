//! The status bar: configurable modules on one line of text.

use std::borrow::Cow;

use crate::render::Rect;
use crate::text::{Canvas, Keep, TextRenderer};

/// Straight-alpha 0xAARRGGBB.
pub type Color = u32;

/// Padding left and right of a module, and above and below the line, in
/// logical pixels.
const PAD_X: f64 = 6.0;
const PAD_Y: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Module {
    Mode,
    Name,
    Path,
    Index,
    Dimensions,
    Scale,
    Filesize,
    Format,
    Mtime,
    Marks,
    Keys,
    OrderModified,
    Loading,
}

impl Module {
    /// Every module, in declaration order.
    pub const ALL: [Module; 13] = [
        Self::Mode,
        Self::Name,
        Self::Path,
        Self::Index,
        Self::Dimensions,
        Self::Scale,
        Self::Filesize,
        Self::Format,
        Self::Mtime,
        Self::Marks,
        Self::Keys,
        Self::OrderModified,
        Self::Loading,
    ];
    pub const COUNT: usize = Self::ALL.len();

    pub fn parse(name: &str) -> Option<Module> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Mode => "mode",
            Self::Name => "name",
            Self::Path => "path",
            Self::Index => "index",
            Self::Dimensions => "dimensions",
            Self::Scale => "scale",
            Self::Filesize => "filesize",
            Self::Format => "format",
            Self::Mtime => "mtime",
            Self::Marks => "marks",
            Self::Keys => "keys",
            Self::OrderModified => "order-modified",
            Self::Loading => "loading",
        }
    }

    /// Modules of a lower rank are dropped first when the bar is too narrow.
    fn rank(self) -> u8 {
        match self {
            Self::Format => 0,
            Self::Mtime => 1,
            Self::Filesize => 2,
            Self::Dimensions => 3,
            Self::Scale => 4,
            Self::Path => 5,
            Self::OrderModified => 6,
            Self::Loading => 7,
            Self::Marks => 8,
            Self::Index => 9,
            Self::Name => 10,
            Self::Keys => 11,
            Self::Mode => 12,
        }
    }

    /// Which part survives if this module may be truncated.
    fn truncation(self) -> Option<Keep> {
        match self {
            Self::Name => Some(Keep::Start),
            Self::Path => Some(Keep::End),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Position {
    Top,
    #[default]
    Bottom,
}

/// Overrides of one module's colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModuleColors {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarStyle {
    pub visible: bool,
    pub position: Position,
    pub left: Vec<Module>,
    pub center: Vec<Module>,
    pub right: Vec<Module>,
    pub background: Color,
    pub foreground: Color,
    /// Indexed by `module as usize`.
    pub module_colors: [ModuleColors; Module::COUNT],
}

impl Default for BarStyle {
    fn default() -> Self {
        let mut module_colors = [ModuleColors::default(); Module::COUNT];
        module_colors[Module::Mode as usize] = ModuleColors {
            fg: Some(0xff24_2424),
            bg: Some(0xffeb_dbb2),
        };
        Self {
            visible: true,
            position: Position::Bottom,
            left: vec![
                Module::Mode,
                Module::Name,
                Module::Dimensions,
                Module::Scale,
            ],
            center: Vec::new(),
            right: vec![Module::Marks, Module::Keys, Module::Index],
            background: 0xff24_2424,
            foreground: 0xffeb_dbb2,
            module_colors,
        }
    }
}

/// What the modules show. Unknown or empty values hide their module.
#[derive(Debug, Clone, Copy, Default)]
pub struct BarData<'a> {
    pub mode: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    /// Zero-based.
    pub index: usize,
    pub count: usize,
    pub dimensions: Option<(u32, u32)>,
    /// 1.0 is 100%.
    pub scale: Option<f64>,
    pub filesize: Option<u64>,
    pub format: Option<&'a str>,
    /// Seconds since the Unix epoch.
    pub mtime: Option<i64>,
    pub marks: usize,
    /// Files waiting to be pasted.
    pub cut: usize,
    pub keys: &'a str,
    pub order_modified: bool,
    pub loading: bool,
}

/// The text of a module, or an empty string if it has nothing to show.
fn value<'a>(module: Module, data: &BarData<'a>) -> Cow<'a, str> {
    let owned = |s: Option<String>| Cow::Owned(s.unwrap_or_default());
    match module {
        Module::Mode => data.mode.into(),
        Module::Name => data.name.into(),
        Module::Path => data.path.into(),
        Module::Index => owned(
            (data.count > 0).then(|| format!("{}/{}", data.index.saturating_add(1), data.count)),
        ),
        Module::Dimensions => owned(data.dimensions.map(|(w, h)| format!("{w}x{h}"))),
        Module::Scale => owned(data.scale.and_then(percent)),
        Module::Filesize => owned(data.filesize.map(file_size)),
        Module::Format => data.format.unwrap_or_default().into(),
        Module::Mtime => owned(data.mtime.and_then(local_time)),
        Module::Marks => owned(match (data.marks, data.cut) {
            (0, 0) => None,
            (marks, 0) => Some(format!("{marks} marked")),
            (0, cut) => Some(format!("{cut} cut")),
            (marks, cut) => Some(format!("{marks} marked, {cut} cut")),
        }),
        Module::Keys => data.keys.into(),
        Module::OrderModified => if data.order_modified { "[+]" } else { "" }.into(),
        Module::Loading => if data.loading { "loading…" } else { "" }.into(),
    }
}

fn percent(scale: f64) -> Option<String> {
    let p = scale * 100.0;
    if !p.is_finite() || p <= 0.0 {
        None
    } else if p < 9.95 {
        Some(format!("{p:.1}%"))
    } else {
        Some(format!("{p:.0}%"))
    }
}

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let (mut size, mut unit) = (bytes as f64 / 1024.0, 0);
    // Also moves on if rounding would print 1024.0.
    while size >= 1023.95 && unit + 1 < units.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", units[unit])
}

fn local_time(secs: i64) -> Option<String> {
    let time = libc::time_t::try_from(secs).ok()?;
    // SAFETY: an all-zero `tm` is valid (a null zone name included).
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return None;
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        i64::from(tm.tm_year) + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Center,
    Right,
}

struct Segment<'a> {
    module: Module,
    side: Side,
    text: Cow<'a, str>,
    /// Including the padding.
    width: i64,
    x: i64,
}

fn device(logical: f64, scale: f64) -> u32 {
    (logical * scale).round().clamp(0.0, 4096.0) as u32
}

/// The height of the bar in device pixels, zero if it is hidden.
pub fn height(text: &mut TextRenderer, style: &BarStyle, scale: f64) -> u32 {
    if style.visible {
        full_height(text, scale)
    } else {
        0
    }
}

/// The height the bar has in device pixels when it is shown.
pub fn full_height(text: &mut TextRenderer, scale: f64) -> u32 {
    let px = text.px(scale);
    text.metrics(px).height + 2 * device(PAD_Y, scale)
}

/// What [`height`] is likely to give for a font of logical `size` that is still
/// loading, so that room can be left for the bar. Exact for the default font
/// at the usual sizes.
pub fn estimated_height(size: f32, scale: f64) -> u32 {
    (crate::text::device_px(size, scale) * 9).div_ceil(7) + 2 * device(PAD_Y, scale)
}

/// Measures the modules and places them in a bar `width` pixels wide, so that
/// none overlap.
fn layout<'a>(
    text: &mut TextRenderer,
    width: i64,
    scale: f64,
    style: &BarStyle,
    data: &BarData<'a>,
) -> Vec<Segment<'a>> {
    let px = text.px(scale);
    let pad = i64::from(device(PAD_X, scale));
    let sides = [
        (Side::Left, &style.left),
        (Side::Center, &style.center),
        (Side::Right, &style.right),
    ];
    let mut segments = Vec::new();
    for (side, modules) in sides {
        for &module in modules {
            let value = value(module, data);
            if !value.is_empty() {
                segments.push(Segment {
                    module,
                    side,
                    width: i64::from(text.measure(&value, px)) + 2 * pad,
                    text: value,
                    x: 0,
                });
            }
        }
    }

    // A truncated module keeps at least about this much.
    let least = i64::from(text.measure("mmm…", px)) + 2 * pad;
    let smallest = |s: &Segment<'_>| match s.module.truncation() {
        Some(_) => s.width.min(least),
        None => s.width,
    };
    // Drop modules that do not fit even with the others truncated.
    while segments.len() > 1 && segments.iter().map(&smallest).sum::<i64>() > width {
        if let Some(i) = (0..segments.len()).min_by_key(|&i| segments[i].module.rank()) {
            segments.remove(i);
        }
    }

    // Truncate, the path before the name.
    let mut excess = segments.iter().map(|s| s.width).sum::<i64>() - width;
    for module in [Module::Path, Module::Name] {
        for s in segments.iter_mut().filter(|s| s.module == module) {
            let Some(keep) = module.truncation() else {
                continue;
            };
            if excess <= 0 {
                break;
            }
            let target = (s.width - excess).max(smallest(s)).min(width);
            let max = (target - 2 * pad).max(0) as u32;
            s.text = text.truncate(&s.text, px, max, keep).into();
            let new = (i64::from(text.measure(&s.text, px)) + 2 * pad).min(width);
            excess -= s.width - new;
            s.width = new;
        }
    }

    let total = |side| -> i64 {
        segments
            .iter()
            .filter(|s| s.side == side)
            .map(|s| s.width)
            .sum()
    };
    let (left, center, right) = (total(Side::Left), total(Side::Center), total(Side::Right));
    // Centred in the window, pushed aside only if a side reaches that far.
    let mut next = [
        0,
        ((width - center) / 2).min(width - right - center).max(left),
        (width - right).max(left + center),
    ];
    for s in &mut segments {
        let x = &mut next[s.side as usize];
        s.x = *x;
        *x += s.width;
    }
    segments
}

/// Whether `module` has something to show and all of it fits in the bar.
pub fn shows(
    text: &mut TextRenderer,
    width: u32,
    scale: f64,
    style: &BarStyle,
    data: &BarData<'_>,
    module: Module,
) -> bool {
    let width = i64::from(width);
    layout(text, width, scale, style, data)
        .iter()
        .any(|s| s.module == module && s.x >= 0 && s.x + s.width <= width)
}

/// Draws the bar over its part of the buffer and returns that part, which has
/// zero height if the bar is hidden. A translucent bar blends with what is
/// there, so the caller redraws that first.
///
/// `stride` is in pixels and `scale` is the output's.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    text: &mut TextRenderer,
    buf: &mut [u32],
    width: u32,
    height: u32,
    stride: u32,
    scale: f64,
    style: &BarStyle,
    data: &BarData<'_>,
) -> Rect {
    let mut canvas = Canvas::new(buf, width, height, stride);
    let (width, height) = (canvas.width(), canvas.height());
    let bar = self::height(text, style, scale).min(height);
    let y = match style.position {
        Position::Top => 0,
        Position::Bottom => height - bar,
    };
    let rect = Rect {
        x: 0,
        y,
        width,
        height: bar,
    };
    if bar == 0 || width == 0 {
        return rect;
    }
    let (top, bar) = (i64::from(y), i64::from(bar));
    canvas.fill(0, top, width.into(), bar, style.background);

    let px = text.px(scale);
    let metrics = text.metrics(px);
    // Centres the line if the window cuts the bar short.
    let baseline = top + (bar - i64::from(metrics.height)) / 2 + i64::from(metrics.ascent);
    let pad = i64::from(device(PAD_X, scale));
    for s in layout(text, width.into(), scale, style, data) {
        let colors = style.module_colors[s.module as usize];
        if let Some(bg) = colors.bg {
            canvas.fill(s.x, top, s.width, bar, bg);
        }
        // Text never spills into the next module.
        let clip = (s.x, s.x + s.width);
        let fg = colors.fg.unwrap_or(style.foreground);
        // Glyphs stay inside the bar, even a window-cut one.
        let mut inside = canvas.rows(top, bar);
        text.draw(
            &mut inside,
            s.x + pad,
            baseline - top,
            &s.text,
            px,
            fg,
            clip,
        );
    }
    rect
}

/// Draws `message` centred in a `width` x `height` buffer of `background`,
/// with the bar's font and text colour. Only the rows of the line are written.
pub fn draw_notice(
    text: &mut TextRenderer,
    buf: &mut [u32],
    (width, height): (u32, u32),
    scale: f64,
    style: &BarStyle,
    background: Color,
    message: &str,
) {
    let style = BarStyle {
        // Shown even if the bar is not.
        visible: true,
        position: Position::Top,
        left: Vec::new(),
        center: vec![Module::Name],
        right: Vec::new(),
        background,
        ..style.clone()
    };
    let data = BarData {
        name: message,
        ..BarData::default()
    };
    let rows = self::height(text, &style, scale).min(height);
    let from = ((height - rows) / 2) as usize * width as usize;
    let Some(strip) = buf.get_mut(from..) else {
        return;
    };
    draw(text, strip, width, rows, width, scale, &style, &data);
}

#[cfg(test)]
mod tests;
