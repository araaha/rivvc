//! What the status bar shows, its font, and short messages.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rivvc::bar::{self, BarData, BarStyle, Module, Position};
use rivvc::decode::{self, Format};
use rivvc::text::TextRenderer;

use super::{App, Async};
use crate::trace::trace;

/// How long a message stays.
const MESSAGE_TIME: Duration = Duration::from_secs(5);

/// The parts of the bar that can change while the image stays.
#[derive(Clone, PartialEq)]
pub(super) struct BarState {
    index: usize,
    count: usize,
    /// Buffer pixels per image pixel, as bits.
    scale: u64,
    loading: bool,
    /// `App::sight_id`.
    file: u64,
    marks: usize,
    cut: usize,
    modified: bool,
    visual: bool,
    keys: String,
    /// Tells changes of names apart.
    revision: u64,
    /// `App::text_serial`.
    text: u64,
    pub message: Option<String>,
}

/// Facts about the file of the image shown.
#[derive(Clone, Copy, Default)]
pub(super) struct FileInfo {
    /// `App::sight_id` of the file they belong to.
    image: u64,
    size: Option<u64>,
    mtime: Option<i64>,
    format: Option<Format>,
}

fn file_info(image: u64, path: &Path, sniff: bool) -> FileInfo {
    let metadata = path.metadata().ok().filter(|m| m.is_file());
    let format =
        (metadata.as_ref().filter(|_| sniff)).and_then(|_| decode::format_of(path).ok().flatten());
    FileInfo {
        image,
        size: metadata.as_ref().map(|m| m.len()),
        mtime: metadata.as_ref().map(|m| m.mtime()),
        format,
    }
}

impl App {
    /// Finding a font can take long the first time, so it has its own thread.
    pub(super) fn load_font(&mut self) {
        if self.font_asked {
            return;
        }
        self.font_asked = true;
        let font = self.config.font.clone();
        let Some(sender) = self.sender() else {
            return;
        };
        let loader = thread::Builder::new()
            .name("rivvc-font".into())
            .spawn(move || {
                let mut loaded = TextRenderer::new(&font.family, font.size);
                if let Ok(text) = &mut loaded {
                    text.prewarm();
                }
                trace!("font loaded");
                sender.send(Async::Font(loaded.map(Box::new)));
            });
        match loader {
            Ok(_) => self.font_pending = true,
            Err(e) => rivvc::errln!("rivvc: cannot start a thread: {e}"),
        }
    }

    /// A question is shown even if the bar is not.
    pub(super) fn bar_visible(&self) -> bool {
        self.config.bar.visible || self.prompt().is_some()
    }

    pub(super) fn toggle_bar(&mut self) {
        self.config.bar.visible = !self.config.bar.visible;
        if self.config.bar.visible {
            self.load_font();
        }
    }

    /// Failures are told to the user.
    pub(super) fn notify(&mut self, message: String) {
        rivvc::errln!("rivvc: {message}");
        self.show_message(message);
    }

    pub(super) fn show_message(&mut self, message: String) {
        self.message = Some((message, Instant::now() + MESSAGE_TIME));
    }

    pub(super) fn expire_message(&mut self) {
        if self
            .message
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.message = None;
        }
    }

    /// Height of the bar in a buffer `height` high with this output scale; zero
    /// without a bar, or if it would leave no room for the image. An estimate
    /// while the font is loading.
    pub(super) fn bar_height(&mut self, height: u32, scale: f64) -> u32 {
        let bar = match &mut self.text {
            Some(text) => bar::height(text, &self.config.bar, scale),
            None if self.font_pending => bar::estimated_height(self.config.font.size, scale),
            None => 0,
        };
        if bar < height { bar } else { 0 }
    }

    /// Height the bar has, or would have if it were not hidden; an estimate
    /// until the font is there, and zero if there is no font to be had.
    pub(super) fn hidden_bar_height(&mut self, height: u32, scale: f64) -> u32 {
        let bar = match &mut self.text {
            Some(text) => bar::full_height(text, scale),
            None if self.font_pending || !self.font_asked => {
                bar::estimated_height(self.config.font.size, scale)
            }
            None => 0,
        };
        if bar < height { bar } else { 0 }
    }

    pub(super) fn bar_state(&self) -> Option<BarState> {
        let browser = self.browser.as_ref()?;
        let cursor = browser.order().cursor().filter(|_| self.gallery.active);
        Some(BarState {
            index: cursor.unwrap_or_else(|| browser.position()),
            count: browser.count(),
            scale: self.view.zoom().to_bits(),
            loading: browser.is_pending(),
            file: self.sight_id(),
            marks: browser.order().mark_count(),
            cut: browser.order().cut_ids().len(),
            modified: browser.folder().is_some() && !browser.order().is_natural(),
            visual: browser.order().is_visual(),
            keys: self.engine.pending().to_owned(),
            revision: browser.revision(),
            text: self.text_serial,
            message: match self.prompt() {
                Some(prompt) => Some(prompt.to_owned()),
                None => self.message.as_ref().map(|(m, _)| m.clone()),
            },
        })
    }

    /// Says in the middle of buffer `index` that there is no file left, or
    /// shows the current message there.
    pub(super) fn draw_empty(&mut self, index: usize, state: &BarState, scale: f64) {
        let (Some(text), Some(buffer)) = (&mut self.text, self.buffers.get_mut(index)) else {
            return;
        };
        let (w, h) = buffer.size;
        bar::draw_notice(
            text,
            buffer.map.pixels_mut(),
            (w, h),
            scale,
            &self.config.bar,
            self.config.background | 0xff00_0000,
            match &state.message {
                Some(message) => message,
                None if state.cut > 0 => "Every file is cut: paste them, or cancel",
                None => "No files left",
            },
        );
    }

    /// Draws the bar into its part of buffer `index`. Returns whether the
    /// number of marked files can be read there.
    pub(super) fn draw_bar(
        &mut self,
        index: usize,
        state: &BarState,
        height: u32,
        scale: f64,
    ) -> bool {
        let gallery = self.gallery.active;
        let selected = self.selected();
        let style = &self.config.bar;
        let has = |module| {
            [&style.left, &style.center, &style.right]
                .iter()
                .any(|side| side.contains(&module))
        };
        let (Some(browser), Some(text), Some(buffer)) =
            (&self.browser, &mut self.text, self.buffers.get_mut(index))
        else {
            return false;
        };
        let Some(path) = selected.and_then(|id| browser.path_of(id)) else {
            return false;
        };
        let sniff = has(Module::Format);
        if self.info.image != state.file && (sniff || has(Module::Filesize) || has(Module::Mtime)) {
            self.info = file_info(state.file, path, sniff);
        }
        let (w, h) = buffer.size;
        let pixels = buffer.map.pixels_mut();
        // A translucent bar blends with the window background.
        let rows = height as usize * w as usize;
        let from = match style.position {
            Position::Top => 0,
            Position::Bottom => (h as usize * w as usize).saturating_sub(rows),
        };
        if let Some(under) = pixels.get_mut(from..from + rows) {
            under.fill(self.config.background | 0xff00_0000);
        }

        let format = self.info.format.map(|f| f.to_string());
        let name = path.file_name().unwrap_or(path.as_os_str());
        let name = name.to_string_lossy();
        let path = path.to_string_lossy();
        // The gallery has no image whose size and scale could be told.
        let image = (!gallery).then(|| browser.image());
        let mut data = BarData {
            mode: match (state.visual, gallery) {
                (true, _) => "VISUAL",
                (false, true) => "GALLERY",
                (false, false) => "VIEWER",
            },
            name: &name,
            path: &path,
            index: state.index,
            count: state.count,
            dimensions: image.map(|i| (i.width, i.height)),
            scale: image.map(|_| f64::from_bits(state.scale)),
            filesize: self.info.size,
            format: format.as_deref(),
            mtime: self.info.mtime,
            marks: state.marks,
            cut: state.cut,
            keys: &state.keys,
            order_modified: state.modified,
            loading: state.loading,
        };
        // A message takes the whole bar, whatever modules are configured, but
        // for the count of marks: a command may depend on it.
        let plain;
        let style = match &state.message {
            Some(message) => {
                data.name = message;
                plain = BarStyle {
                    left: vec![Module::Name],
                    center: Vec::new(),
                    right: if has(Module::Marks) {
                        vec![Module::Marks]
                    } else {
                        Vec::new()
                    },
                    ..style.clone()
                };
                &plain
            }
            None => style,
        };
        bar::draw(text, pixels, w, h, w, scale, style, &data);
        state.marks > 0 && bar::shows(text, w, scale, style, &data, Module::Marks)
    }
}
