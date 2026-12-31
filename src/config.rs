//! The configuration file, `$XDG_CONFIG_HOME/rivvc/config.toml` or else
//! `~/.config/rivvc/config.toml`.
//!
//! A bad configuration never stops the viewer. A file that cannot be read or
//! parsed gives the defaults, but with no `exec` binding; an unknown key or a bad value only affects that
//! item. Either way there is a [`Warning`].
//!
//! ```toml
//! background = "#242424"        # window background
//! scale = "fit"                 # "optimal", "fit", "fill", "width", "height"
//! [viewer]
//! memory_limit = 512            # MB of decoded images kept
//! adjacent = false              # one file argument browses its folder
//! keep_zoom = false             # zoom carries over between images
//! checkerboard = false          # squares behind transparent images
//! slideshow_delay = 5           # seconds, 1 to 86400
//! [font]
//! family = "MesloLGS NF"        # a family name or the path of a font file
//! size = 14                     # 4 to 200; integer or float
//! [bar]
//! visible = true
//! position = "bottom"           # or "top"
//! left = ["mode", "name", "dimensions", "scale"]
//! center = []
//! right = ["marks", "keys", "index"]
//! [bar.colors]
//! background = "#242424"
//! foreground = "#ebdbb2"
//! mode = { fg = "#242424", bg = "#ebdbb2" }   # any module name; an unspecified fg/bg keeps the default
//! [thumbnails]
//! size = 128                    # 16 to 1024
//! cache_limit = 512             # MB
//! memory_limit = 256            # MB
//! background = "folder"         # "folder", "nearby", "off"
//! [gallery]
//! start = false                 # start in the gallery
//! selected = "#3c3836"          # behind the image with the cursor
//! border = "#ebdbb2"            # around it
//! mark = "#fb4934"              # marked images
//! placeholder = "#504945"       # thumbnail not there yet
//! failed = "#cc241d"            # file that cannot be decoded
//! [keys]
//! timeout = 1000                # ms for ambiguous sequences
//! [keys.viewer]
//! "n" = "next"
//! [keys.gallery]
//! "gg" = "first"
//! "<C-s>" = "toggle-bar"
//! "X" = "exec garbage put -q -- {files}"
//! "q" = "none"                  # unbinds
//! ```
//!
//! Colors are `#rrggbb` or `#rrggbbaa`. For key sequences see [`crate::keymap`]
//! and for actions [`crate::action`].
//!
//! A binding that is a prefix of longer ones waits for `[keys] timeout` before
//! it acts. This includes the defaults: `"g"` in the gallery waits while `gg`,
//! `gm`, `gH`, `gL` and `gs` remain, and in the viewer while `gg` does; so does
//! `"["` in the gallery with `"[m"`. To make it act at once, set the longer ones
//! to `"none"`.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::action::{Mode, ScaleMode};
use crate::bar::{BarStyle, Color, Module, Position};
use crate::keymap::Keymap;
use crate::text::{DEFAULT_FAMILY, DEFAULT_SIZE};
use crate::toml::{self, Data, Entry, Pos, Table, Value};

#[cfg(test)]
mod tests;

/// Largest configuration file that is read.
const MAX_FILE_SIZE: u64 = 1 << 20;
const THUMBNAIL_SIZES: (i64, i64) = (16, 1024);
const FONT_SIZES: (f64, f64) = (4.0, 200.0);
/// In MB; one TB, so that the size in bytes cannot overflow.
const MAX_LIMIT: i64 = 1 << 20;
/// Ten minutes, in milliseconds.
const MAX_TIMEOUT: i64 = 600_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub bar: BarStyle,
    pub thumbnails: Thumbnails,
    pub gallery: Gallery,
    pub keys: Keymap,
    pub font: Font,
    /// The window background.
    pub background: Color,
    pub scale: ScaleMode,
    pub viewer: Viewer,
    /// The key bindings could not all be read, so nothing is bound to `exec`:
    /// what could not may have been meant to rebind or unbind one.
    pub exec_disabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bar: BarStyle::default(),
            thumbnails: Thumbnails::default(),
            gallery: Gallery::default(),
            keys: Keymap::default(),
            font: Font::default(),
            background: 0xff24_2424,
            scale: ScaleMode::Fit,
            viewer: Viewer::default(),
            exec_disabled: false,
        }
    }
}

/// Seconds in a day.
const MAX_DELAY: i64 = 86_400;

/// The image viewer itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer {
    /// Of the decoded images held in memory, in MB.
    pub memory_limit: u64,
    /// A single file argument browses its whole folder, starting there.
    pub adjacent: bool,
    /// The zoom mode carries over from one image to the next.
    pub keep_zoom: bool,
    /// Squares show through the transparent parts of an image.
    pub checkerboard: bool,
    /// Seconds an image stays in the slideshow.
    pub slideshow_delay: u64,
}

impl Default for Viewer {
    fn default() -> Self {
        Self {
            memory_limit: 512,
            adjacent: false,
            keep_zoom: false,
            checkerboard: false,
            slideshow_delay: 5,
        }
    }
}

/// The grid of thumbnails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gallery {
    /// Start in it instead of the viewer.
    pub start: bool,
    /// `None` for the window background.
    pub background: Option<Color>,
    pub selected: Color,
    pub border: Color,
    pub mark: Color,
    pub placeholder: Color,
    pub failed: Color,
}

impl Default for Gallery {
    fn default() -> Self {
        Self {
            start: false,
            background: None,
            selected: 0xff3c_3836,
            border: 0xffeb_dbb2,
            mark: 0xfffb_4934,
            placeholder: 0xff50_4945,
            failed: 0xffcc_241d,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnails {
    pub size: u32,
    /// Of the cache on disk, in MB.
    pub cache_limit: u64,
    /// Of the thumbnails held in memory, in MB.
    pub memory_limit: u64,
    pub background: ThumbnailBackground,
}

impl Default for Thumbnails {
    fn default() -> Self {
        Self {
            size: 128,
            cache_limit: 512,
            memory_limit: 256,
            background: ThumbnailBackground::default(),
        }
    }
}

/// Which thumbnails are made before they are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThumbnailBackground {
    /// Those of all files.
    #[default]
    Folder,
    /// Those close to the visible ones.
    Nearby,
    Off,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Font {
    pub family: String,
    /// In logical pixels.
    pub size: f32,
}

impl Default for Font {
    fn default() -> Self {
        Self {
            family: DEFAULT_FAMILY.into(),
            size: DEFAULT_SIZE,
        }
    }
}

/// Something in the configuration that was ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub path: Option<PathBuf>,
    pub pos: Option<Pos>,
    pub message: String,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = &self.path {
            write!(f, "{}:", path.display())?;
        }
        if let Some(Pos { line, column }) = self.pos {
            write!(f, "{line}:{column}:")?;
        }
        if self.path.is_some() || self.pos.is_some() {
            f.write_str(" ")?;
        }
        f.write_str(&self.message)
    }
}

impl Config {
    /// Loads the user's configuration file, if there is one.
    pub fn load() -> (Config, Vec<Warning>) {
        match config_path(env::var_os("XDG_CONFIG_HOME"), env::var_os("HOME")) {
            Some(path) => Self::load_from(&path),
            None => (Self::default(), Vec::new()),
        }
    }

    /// Loads `path`. A missing file gives the defaults without a warning.
    pub fn load_from(path: &Path) -> (Config, Vec<Warning>) {
        let (config, mut warnings) = match read_file(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (Self::default(), Vec::new()),
            Err(e) => {
                let warning = Warning {
                    path: None,
                    pos: None,
                    message: format!("cannot read: {e}"),
                };
                (Self::discarded(), vec![warning])
            }
        };
        for warning in &mut warnings {
            warning.path = Some(path.to_owned());
        }
        (config, warnings)
    }

    /// Reads the text of a configuration file.
    pub fn parse(text: &str) -> (Config, Vec<Warning>) {
        let mut config = Self::default();
        let mut warnings = Warnings(Vec::new());
        match toml::parse(text) {
            Ok(root) => config.read(&root, &mut warnings),
            Err(e) => {
                config = Self::discarded();
                warnings.add(e.pos, e.message);
            }
        }
        (config, warnings.0)
    }

    /// The defaults, for a file that cannot be used.
    fn discarded() -> Self {
        let mut config = Self::default();
        config.keys.unbind_exec();
        config.exec_disabled = true;
        config
    }

    fn read(&mut self, root: &Table, w: &mut Warnings) {
        for entry in root.iter() {
            let value = &entry.value;
            let before = w.0.len();
            match entry.key.as_str() {
                "background" => set(&mut self.background, w.color(entry)),
                "scale" => set(&mut self.scale, w.scale(entry)),
                "viewer" => w.table(entry, |w, e| self.viewer.read(e, w)),
                "font" => w.table(entry, |w, e| self.font.read(e, w)),
                "bar" => w.table(entry, |w, e| read_bar(&mut self.bar, e, w)),
                "thumbnails" => w.table(entry, |w, e| self.thumbnails.read(e, w)),
                "gallery" => w.table(entry, |w, e| self.gallery.read(e, w)),
                "keys" => w.table(entry, |w, e| read_keys(&mut self.keys, e, w)),
                _ => w.unknown(entry.pos, value, &entry.key),
            }
            // An unknown table may be a misspelt `keys`.
            let other = ["viewer", "font", "bar", "thumbnails", "gallery"];
            let table = matches!(value.data, Data::Table(_));
            let keys = entry.key == "keys" || table && !other.contains(&entry.key.as_str());
            self.exec_disabled |= keys && w.0.len() > before;
        }
        if self.exec_disabled {
            self.keys.unbind_exec();
        }
    }
}

impl Font {
    fn read(&mut self, entry: &Entry, w: &mut Warnings) {
        match entry.key.as_str() {
            "family" => match &entry.value.data {
                Data::String(s) if !s.is_empty() && !s.contains(char::is_control) => {
                    self.family = s.clone();
                }
                _ => w.expected(entry, "a font family or path"),
            },
            "size" => {
                let size = match entry.value.data {
                    Data::Integer(n) => Some(n as f64),
                    Data::Float(x) => Some(x),
                    _ => None,
                };
                let (min, max) = FONT_SIZES;
                match size.filter(|s| (min..=max).contains(s)) {
                    Some(size) => self.size = size as f32,
                    None => w.expected(entry, &format!("a number from {min} to {max}")),
                }
            }
            _ => w.unknown(entry.pos, &entry.value, &entry.key),
        }
    }
}

impl Viewer {
    fn read(&mut self, entry: &Entry, w: &mut Warnings) {
        match entry.key.as_str() {
            "memory_limit" => set(&mut self.memory_limit, w.limit(entry)),
            "adjacent" => set(&mut self.adjacent, w.boolean(entry)),
            "keep_zoom" => set(&mut self.keep_zoom, w.boolean(entry)),
            "checkerboard" => set(&mut self.checkerboard, w.boolean(entry)),
            "slideshow_delay" => {
                let delay = w.integer(entry, 1, MAX_DELAY).map(|n| n as u64);
                set(&mut self.slideshow_delay, delay);
            }
            _ => w.unknown(entry.pos, &entry.value, &entry.key),
        }
    }
}

impl Gallery {
    fn read(&mut self, entry: &Entry, w: &mut Warnings) {
        match entry.key.as_str() {
            "start" => set(&mut self.start, w.boolean(entry)),
            "background" => self.background = w.color(entry).or(self.background),
            "selected" => set(&mut self.selected, w.color(entry)),
            "border" => set(&mut self.border, w.color(entry)),
            "mark" => set(&mut self.mark, w.color(entry)),
            "placeholder" => set(&mut self.placeholder, w.color(entry)),
            "failed" => set(&mut self.failed, w.color(entry)),
            _ => w.unknown(entry.pos, &entry.value, &entry.key),
        }
    }
}

impl Thumbnails {
    fn read(&mut self, entry: &Entry, w: &mut Warnings) {
        match entry.key.as_str() {
            "size" => {
                let (min, max) = THUMBNAIL_SIZES;
                set(&mut self.size, w.integer(entry, min, max).map(|n| n as u32));
            }
            "cache_limit" => set(&mut self.cache_limit, w.limit(entry)),
            "memory_limit" => set(&mut self.memory_limit, w.limit(entry)),
            "background" => match w.string(entry) {
                Some("folder") => self.background = ThumbnailBackground::Folder,
                Some("nearby") => self.background = ThumbnailBackground::Nearby,
                Some("off") => self.background = ThumbnailBackground::Off,
                Some(_) => w.expected(entry, "\"folder\", \"nearby\" or \"off\""),
                None => {}
            },
            _ => w.unknown(entry.pos, &entry.value, &entry.key),
        }
    }
}

fn read_bar(bar: &mut BarStyle, entry: &Entry, w: &mut Warnings) {
    match entry.key.as_str() {
        "visible" => set(&mut bar.visible, w.boolean(entry)),
        "position" => match w.string(entry) {
            Some("top") => bar.position = Position::Top,
            Some("bottom") => bar.position = Position::Bottom,
            Some(_) => w.expected(entry, "\"top\" or \"bottom\""),
            None => {}
        },
        "left" => set(&mut bar.left, w.modules(entry)),
        "center" => set(&mut bar.center, w.modules(entry)),
        "right" => set(&mut bar.right, w.modules(entry)),
        "colors" => w.table(entry, |w, e| read_bar_color(bar, e, w)),
        _ => w.unknown(entry.pos, &entry.value, &entry.key),
    }
}

fn read_bar_color(bar: &mut BarStyle, entry: &Entry, w: &mut Warnings) {
    match entry.key.as_str() {
        "background" => set(&mut bar.background, w.color(entry)),
        "foreground" => set(&mut bar.foreground, w.color(entry)),
        name => match Module::parse(name) {
            Some(module) => {
                let colors = &mut bar.module_colors[module as usize];
                w.table(entry, |w, e| match e.key.as_str() {
                    "fg" => colors.fg = w.color(e).or(colors.fg),
                    "bg" => colors.bg = w.color(e).or(colors.bg),
                    _ => w.unknown(e.pos, &e.value, &e.key),
                });
            }
            None => w.unknown(entry.pos, &entry.value, name),
        },
    }
}

fn read_keys(keys: &mut Keymap, entry: &Entry, w: &mut Warnings) {
    let mode = match entry.key.as_str() {
        "timeout" => {
            let timeout = w.integer(entry, 0, MAX_TIMEOUT);
            set(
                &mut keys.timeout,
                timeout.map(|ms| Duration::from_millis(ms as u64)),
            );
            return;
        }
        "viewer" => Mode::Viewer,
        "gallery" => Mode::Gallery,
        _ => return w.unknown(entry.pos, &entry.value, &entry.key),
    };
    w.table(entry, |w, e| {
        if let Some(action) = w.string(e)
            && let Err(error) = keys.set(mode, &e.key, action)
        {
            w.add(e.value.pos, format!("binding {:?}: {error}", e.key));
        }
    });
}

fn set<T>(target: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *target = value;
    }
}

/// `#rrggbb` or `#rrggbbaa`.
fn parse_color(s: &str) -> Option<Color> {
    let hex = s.strip_prefix('#')?;
    // `from_str_radix` would also accept a sign.
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    match hex.len() {
        6 => Some(0xff00_0000 | n),
        8 => Some(n.rotate_right(8)),
        _ => None,
    }
}

/// Collects warnings while values are read. The readers return `None` after
/// warning about a value they cannot use.
struct Warnings(Vec<Warning>);

impl Warnings {
    fn add(&mut self, pos: Pos, message: String) {
        // Text from the file must not control the terminal.
        let message = message.replace(char::is_control, "\u{fffd}");
        self.0.push(Warning {
            path: None,
            pos: Some(pos),
            message,
        });
    }

    fn unknown(&mut self, pos: Pos, value: &Value, key: &str) {
        let kind = match value.data {
            Data::Table(_) => "table",
            _ => "key",
        };
        self.add(pos, format!("unknown {kind} {key:?}"));
    }

    fn expected(&mut self, entry: &Entry, what: &str) {
        self.add(entry.value.pos, format!("{:?} must be {what}", entry.key));
    }

    /// Calls `read` for each entry of a table.
    fn table(&mut self, entry: &Entry, mut read: impl FnMut(&mut Self, &Entry)) {
        match &entry.value.data {
            Data::Table(table) => table.iter().for_each(|e| read(self, e)),
            _ => self.expected(entry, "a table"),
        }
    }

    fn boolean(&mut self, entry: &Entry) -> Option<bool> {
        match entry.value.data {
            Data::Boolean(b) => Some(b),
            _ => {
                self.expected(entry, "true or false");
                None
            }
        }
    }

    fn string<'a>(&mut self, entry: &'a Entry) -> Option<&'a str> {
        match &entry.value.data {
            Data::String(s) => Some(s),
            _ => {
                self.expected(entry, "a string");
                None
            }
        }
    }

    fn integer(&mut self, entry: &Entry, min: i64, max: i64) -> Option<i64> {
        match entry.value.data {
            Data::Integer(n) if (min..=max).contains(&n) => Some(n),
            _ => {
                self.expected(entry, &format!("an integer from {min} to {max}"));
                None
            }
        }
    }

    fn limit(&mut self, entry: &Entry) -> Option<u64> {
        self.integer(entry, 0, MAX_LIMIT).map(|n| n as u64)
    }

    fn color(&mut self, entry: &Entry) -> Option<Color> {
        let color = parse_color(self.string(entry)?);
        if color.is_none() {
            self.expected(entry, "a color, #rrggbb or #rrggbbaa");
        }
        color
    }

    fn scale(&mut self, entry: &Entry) -> Option<ScaleMode> {
        let scale = self.string(entry)?.parse().ok();
        if scale.is_none() {
            self.expected(entry, "optimal, fit, fill, width or height");
        }
        scale
    }

    /// A list of module names; unknown and repeated ones are left out.
    fn modules(&mut self, entry: &Entry) -> Option<Vec<Module>> {
        let Data::Array(items) = &entry.value.data else {
            self.expected(entry, "a list of module names");
            return None;
        };
        let mut modules = Vec::with_capacity(items.len());
        for item in items {
            match &item.data {
                Data::String(name) => match Module::parse(name) {
                    Some(module) if modules.contains(&module) => {
                        self.add(item.pos, format!("duplicate module {name:?}"));
                    }
                    Some(module) => modules.push(module),
                    None => self.add(item.pos, format!("unknown module {name:?}")),
                },
                _ => self.add(item.pos, "a module name must be a string".into()),
            }
        }
        Some(modules)
    }
}

/// Where the configuration file is, given the two environment variables.
/// Relative paths in them are ignored.
fn config_path(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |dir: Option<OsString>| dir.map(PathBuf::from).filter(|d| d.is_absolute());
    let dir = absolute(xdg).or_else(|| Some(absolute(home)?.join(".config")))?;
    Some(dir.join("rivvc/config.toml"))
}

fn read_file(path: &Path) -> io::Result<String> {
    // O_NONBLOCK keeps open() from waiting for the other end of a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut data = Vec::new();
    file.take(MAX_FILE_SIZE + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_FILE_SIZE {
        return Err(io::Error::other("larger than 1 MiB"));
    }
    String::from_utf8(data).map_err(|_| io::Error::other("not valid UTF-8"))
}
