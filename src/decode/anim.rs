//! Frame-by-frame decoding of animated GIF, WebP, AVIF and JPEG XL images.
//!
//! Frames are decoded only when asked for. The pixels handed out are whole,
//! composed canvases in the format of [`Image`](super::Image).

use std::fmt;
use std::time::Duration;

use super::{DecodeError, Format, sniff};

/// Delays up to this are file defects that browsers replace.
const SHORT_DELAY: Duration = Duration::from_millis(10);
const DEFAULT_DELAY: Duration = Duration::from_millis(100);

/// A format's decoder. `data` is the same file on every call, and stays in
/// place until the decoder is dropped.
pub(super) trait Source: Send {
    /// Composes the next frame; returns its delay and whether it is opaque, or
    /// `None` after the last one.
    fn next_frame(&mut self, data: &[u8]) -> Result<Option<(Duration, bool)>, DecodeError>;
    /// The canvas of the frame just composed.
    fn pixels(&self) -> &[u32];
    fn rewind(&mut self, data: &[u8]) -> Result<(), DecodeError>;
}

/// What a format's `open` finds out about an animation.
pub(super) struct Parts {
    pub(super) source: Box<dyn Source>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) loops: Option<u32>,
}

pub struct Animation {
    // Declared before `data`, which it may point into, so as to drop first.
    source: Box<dyn Source>,
    /// Never modified.
    data: Vec<u8>,
    width: u32,
    height: u32,
    loops: Option<u32>,
    done: bool,
}

pub enum Opened {
    Animation(Animation),
    /// Not an animation: the data, for `decode_opened_bytes`.
    Still(Vec<u8>),
}

/// Why `open` failed, with the data so that the first frame can still be tried.
pub struct OpenError {
    pub error: DecodeError,
    pub data: Vec<u8>,
}

impl fmt::Debug for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.error, f)
    }
}

pub struct Frame<'a> {
    /// Premultiplied 0xAARRGGBB, `width` x `height` of the animation.
    pub pixels: &'a [u32],
    /// How long to show the frame.
    pub delay: Duration,
    /// Every pixel has alpha 0xFF.
    pub opaque: bool,
}

/// Opens an image for playing. `limit` bounds, in bytes, the pixel buffers held
/// for an animation (not the file itself); still images are not subject to it.
/// For AVIF and JPEG XL most of that memory is the library's own, which cannot
/// be bounded: it is estimated from the image size before decoding, so a file
/// that needs unusually much can still exceed the limit.
pub fn open(data: Vec<u8>, limit: usize) -> Result<Opened, OpenError> {
    let parts = match sniff(&data) {
        Some(Format::Gif) => super::gif::anim::open(&data, limit),
        Some(Format::Webp) => super::webp::anim::open(&data, limit),
        Some(Format::Avif) => super::avif::anim::open(&data, limit),
        Some(Format::Jxl) => super::jxl::anim::open(&data, limit),
        _ => Ok(None),
    };
    match parts {
        Ok(Some(p)) => Ok(Opened::Animation(Animation {
            source: p.source,
            data,
            width: p.width,
            height: p.height,
            loops: p.loops,
            done: false,
        })),
        Ok(None) => Ok(Opened::Still(data)),
        Err(error) => Err(OpenError { error, data }),
    }
}

impl Animation {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The total number of times to play the frames; `None` means forever.
    pub fn loops(&self) -> Option<u32> {
        self.loops
    }

    /// Decodes the next frame. `None` marks the end of one play, until
    /// `rewind`. An error also ends the play.
    pub fn next_frame(&mut self) -> Result<Option<Frame<'_>>, DecodeError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let Some((delay, opaque)) = self.source.next_frame(&self.data)? else {
            return Ok(None);
        };
        self.done = false;
        let delay = if delay <= SHORT_DELAY {
            DEFAULT_DELAY
        } else {
            delay
        };
        Ok(Some(Frame {
            pixels: self.source.pixels(),
            delay,
            opaque,
        }))
    }

    /// Starts again from the first frame.
    pub fn rewind(&mut self) -> Result<(), DecodeError> {
        self.done = true;
        self.source.rewind(&self.data)?;
        self.done = false;
        Ok(())
    }
}

/// Fails if buffers of `bytes` would exceed the caller's limit.
pub(super) fn check_limit(bytes: usize, limit: usize) -> Result<(), DecodeError> {
    if bytes > limit {
        Err(DecodeError::TooLarge)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
