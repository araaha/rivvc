//! Animated AVIF: the frames of an image sequence, each a whole canvas.

use std::ffi::c_int;
use std::sync::OnceLock;
use std::time::Duration;

use super::{Avif, Decoder, Handle, TRANSFORM_IMIR, TRANSFORM_IROT, api, check, convert, create};
use crate::decode::anim::{Parts, Source, check_limit};
use crate::decode::dl::{Library, functions};
use crate::decode::{DecodeError, Format, pixel_count, threads};

/// Estimated peak bytes per pixel while playing, ours, libavif's and the
/// codec's: up to 44 (8 bits) and 82 (10 and 12 bits) measured with libavif
/// 1.4 and dav1d 1.6 on 2000x2000 files with 4:4:4 and alpha, plus a margin.
const BYTES_PER_PIXEL: usize = 48;
const BYTES_PER_DEEP_PIXEL: usize = 96;
const REPETITION_INFINITE: c_int = -1;
const REPETITION_UNKNOWN: c_int = -2;

/// avifImageTiming.
#[repr(C)]
struct Timing {
    timescale: u64,
    pts: f64,
    pts_in_timescales: u64,
    duration: f64,
    duration_in_timescales: u64,
}

/// More of the start of avifDecoder.
#[repr(C)]
struct Sequence {
    head: Decoder,
    image_index: c_int,
    image_count: c_int,
    progressive_state: c_int,
    image_timing: Timing,
    timescale: u64,
    duration: f64,
    duration_in_timescales: u64,
    repetition_count: c_int,
}

// Offsets as reported by the C compiler for libavif 1.4.
const _: () = {
    assert!(size_of::<Timing>() == 40 && std::mem::offset_of!(Timing, duration) == 24);
    assert!(std::mem::offset_of!(Sequence, image_count) == 60);
    assert!(std::mem::offset_of!(Sequence, image_timing) == 72);
    assert!(std::mem::offset_of!(Sequence, timescale) == 112);
    assert!(std::mem::offset_of!(Sequence, repetition_count) == 136);
};

functions! {
    Rewinding {
        fn avifDecoderReset(decoder: *mut Decoder) -> c_int;
    }
}

fn rewinding() -> Result<&'static Rewinding, DecodeError> {
    static API: OnceLock<Result<Rewinding, String>> = OnceLock::new();
    API.get_or_init(|| {
        let lib = Library::open(c"libavif.so.16")?;
        // SAFETY: the declaration above is that of avif.h.
        unsafe { Rewinding::load(&lib) }
    })
    .as_ref()
    .map_err(|why| DecodeError::Unavailable(Format::Avif, why.clone()))
}

struct Player {
    api: &'static Avif,
    rewinding: &'static Rewinding,
    decoder: Handle<'static>,
    threads: c_int,
    canvas: Vec<u32>,
    size: (u32, u32),
    /// Frames handed out since the start.
    index: c_int,
    /// The decoder already holds the frame at `index`.
    pending: bool,
}

// SAFETY: libavif and its codecs allow a decoder to move between threads, and
// it is only reached through `&mut self`.
unsafe impl Send for Player {}

impl Player {
    fn sequence(&self) -> &Sequence {
        // SAFETY: a live decoder, at least as large as `Sequence` in libavif 1.
        unsafe { &*self.decoder.1.cast::<Sequence>() }
    }

    /// Converts the decoder's current image into the canvas.
    fn render(&mut self) -> Result<bool, DecodeError> {
        self.canvas = Vec::new(); // never hold two
        // SAFETY: the decoder's image, unchanged until the next decoder call.
        let image = unsafe { &*self.sequence().head.image };
        let out = convert(self.api, image, self.threads)?;
        self.canvas = out.pixels;
        if self.size != (0, 0) && self.size != (out.width, out.height) {
            return Err(super::corrupt("frame size changes"));
        }
        self.size = (out.width, out.height);
        Ok(out.opaque)
    }

    fn advance(&mut self) -> Result<(), DecodeError> {
        // SAFETY: a parsed decoder.
        let result = unsafe { (self.api.avifDecoderNextImage)(self.decoder.1) };
        check(self.api, result)
    }
}

pub(in crate::decode) fn open(data: &[u8], limit: usize) -> Result<Option<Parts>, DecodeError> {
    // Without the library, the still decoder says so.
    let (Ok(api), Ok(rewinding)) = (api(), rewinding()) else {
        return Ok(None);
    };
    // `data` outlives the decoder: `Animation` keeps it unchanged.
    let threads = threads::cores() as c_int;
    let decoder = create(api, data, threads)?;
    let mut player = Player {
        api,
        rewinding,
        decoder,
        threads,
        canvas: Vec::new(),
        size: (0, 0),
        index: 0,
        pending: true,
    };
    let sequence = player.sequence();
    if sequence.image_count < 2 {
        return Ok(None);
    }
    let loops = match sequence.repetition_count {
        REPETITION_INFINITE | REPETITION_UNKNOWN => None,
        n => Some(u32::try_from(n).map_or(1, |n| n.saturating_add(1))),
    };
    // SAFETY: after a successful parse the image exists.
    let image = unsafe { &*sequence.head.image };
    let len = pixel_count(Format::Avif, image.width, image.height)?;
    let decoding = if image.depth > 8 {
        BYTES_PER_DEEP_PIXEL
    } else {
        BYTES_PER_PIXEL
    };
    // A second canvas while rotating or mirroring.
    let copy = if image.transform_flags & (TRANSFORM_IROT | TRANSFORM_IMIR) != 0 {
        4
    } else {
        0
    };
    check_limit(len.saturating_mul(decoding + copy), limit)?;
    // The first frame gives the size after cropping and rotating.
    player.advance()?;
    player.render()?;
    let (width, height) = player.size;
    Ok(Some(Parts {
        source: Box::new(player),
        width,
        height,
        loops,
    }))
}

impl Source for Player {
    fn next_frame(&mut self, _: &[u8]) -> Result<Option<(Duration, bool)>, DecodeError> {
        if self.index >= self.sequence().image_count {
            return Ok(None);
        }
        if !self.pending {
            self.advance()?;
        }
        self.pending = false;
        let opaque = self.render()?;
        self.index += 1;
        let seconds = self.sequence().image_timing.duration;
        // NaN, negative and absurd values count as no delay.
        let delay = Duration::try_from_secs_f64(seconds).unwrap_or_default();
        Ok(Some((delay, opaque)))
    }

    fn pixels(&self) -> &[u32] {
        &self.canvas
    }

    fn rewind(&mut self, _: &[u8]) -> Result<(), DecodeError> {
        // SAFETY: a parsed decoder.
        let result = unsafe { (self.rewinding.avifDecoderReset)(self.decoder.1) };
        check(self.api, result)?;
        self.index = 0;
        self.pending = false;
        Ok(())
    }
}
