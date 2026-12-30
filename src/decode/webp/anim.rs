//! Animated WebP through libwebpdemux's WebPAnimDecoder, which composes the
//! canvases.

use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::time::Duration;

use super::{
    DEMUX_ABI, Data, FF_CANVAS_HEIGHT, FF_CANVAS_WIDTH, MODE_BGRA_PREMULTIPLIED, WebPDemuxDelete,
    WebPDemuxGetI, WebPDemuxInternal, corrupt, features,
};
use crate::decode::anim::{Parts, Source, check_limit};
use crate::decode::{DecodeError, Format, is_opaque, pixel_count};

const FF_FRAME_COUNT: c_int = 5;

/// WebPAnimDecoderOptions.
#[repr(C)]
struct Options {
    color_mode: c_int,
    use_threads: c_int,
    pad: [u32; 7],
}

/// WebPAnimInfo.
#[repr(C)]
#[derive(Default)]
struct Info {
    canvas_width: u32,
    canvas_height: u32,
    loop_count: u32,
    bgcolor: u32,
    frame_count: u32,
    pad: [u32; 4],
}

// Sizes as reported by the C compiler for libwebp 1.6.
const _: () = assert!(size_of::<Options>() == 36 && size_of::<Info>() == 36);
const _: () = assert!(size_of::<Data>() == 16);

#[link(name = "webpdemux")]
unsafe extern "C" {
    fn WebPAnimDecoderOptionsInitInternal(options: *mut Options, version: c_int) -> c_int;
    fn WebPAnimDecoderNewInternal(
        data: *const Data,
        options: *const Options,
        version: c_int,
    ) -> *mut c_void;
    fn WebPAnimDecoderGetInfo(dec: *const c_void, info: *mut Info) -> c_int;
    fn WebPAnimDecoderGetNext(
        dec: *mut c_void,
        buffer: *mut *mut u8,
        timestamp: *mut c_int,
    ) -> c_int;
    fn WebPAnimDecoderHasMoreFrames(dec: *const c_void) -> c_int;
    fn WebPAnimDecoderReset(dec: *mut c_void);
    fn WebPAnimDecoderDelete(dec: *mut c_void);
}

struct Webp {
    dec: NonNull<c_void>,
    len: usize,
    /// The decoder's canvas, valid until its next call.
    canvas: *const u32,
    /// When the last frame ends, in milliseconds.
    timestamp: c_int,
}

// SAFETY: the decoder has no ties to the thread that made it, and is only
// reached through `&mut self` (or read, for the canvas, through `&self`).
unsafe impl Send for Webp {}

impl Drop for Webp {
    fn drop(&mut self) {
        // SAFETY: a live decoder, deleted once.
        unsafe { WebPAnimDecoderDelete(self.dec.as_ptr()) }
    }
}

/// The canvas size and frame count, without allocating any canvas.
fn probe(input: &Data) -> Option<(u32, u32, u32)> {
    // SAFETY: the data outlives the demuxer, which is deleted below.
    let demux = unsafe { WebPDemuxInternal(input, 0, ptr::null_mut(), DEMUX_ABI) };
    if demux.is_null() {
        return None;
    }
    // SAFETY: a live demuxer, deleted once.
    unsafe {
        let found = (
            WebPDemuxGetI(demux, FF_CANVAS_WIDTH),
            WebPDemuxGetI(demux, FF_CANVAS_HEIGHT),
            WebPDemuxGetI(demux, FF_FRAME_COUNT),
        );
        WebPDemuxDelete(demux);
        Some(found)
    }
}

pub(in crate::decode) fn open(data: &[u8], limit: usize) -> Result<Option<Parts>, DecodeError> {
    if !features(data).is_ok_and(|f| f.has_animation != 0) {
        return Ok(None);
    }
    let input = Data {
        bytes: data.as_ptr(),
        size: data.len(),
    };
    let (width, height, frames) =
        probe(&input).ok_or_else(|| corrupt("bad animation container"))?;
    if frames < 2 {
        return Ok(None);
    }
    let len = pixel_count(Format::Webp, width, height)?;
    // The decoder keeps two canvases, and may need a third to decode a frame.
    check_limit(len.saturating_mul(12), limit)?;

    let mut options = Options {
        color_mode: 0,
        use_threads: 0,
        pad: [0; 7],
    };
    // SAFETY: the struct matches the C layout (size asserted above).
    if unsafe { WebPAnimDecoderOptionsInitInternal(&mut options, DEMUX_ABI) } == 0 {
        return Err(DecodeError::Unsupported(
            Format::Webp,
            "libwebpdemux version mismatch",
        ));
    }
    options.color_mode = MODE_BGRA_PREMULTIPLIED;
    options.use_threads = 1;
    // SAFETY: the decoder keeps pointers into `data`, which `Animation` keeps
    // unchanged for longer than the decoder.
    let dec = unsafe { WebPAnimDecoderNewInternal(&input, &options, DEMUX_ABI) };
    let dec = NonNull::new(dec).ok_or_else(|| corrupt("bad animation"))?;
    let source = Webp {
        dec,
        len,
        canvas: ptr::null(),
        timestamp: 0,
    };
    let mut info = Info::default();
    // SAFETY: a live decoder and a matching struct.
    if unsafe { WebPAnimDecoderGetInfo(source.dec.as_ptr(), &mut info) } == 0
        || (info.canvas_width, info.canvas_height) != (width, height)
    {
        return Err(corrupt("inconsistent animation"));
    }
    Ok(Some(Parts {
        source: Box::new(source),
        width,
        height,
        loops: (info.loop_count != 0).then_some(info.loop_count),
    }))
}

impl Source for Webp {
    fn next_frame(&mut self, _: &[u8]) -> Result<Option<(Duration, bool)>, DecodeError> {
        let dec = self.dec.as_ptr();
        self.canvas = ptr::null();
        // SAFETY: a live decoder.
        if unsafe { WebPAnimDecoderHasMoreFrames(dec) } == 0 {
            return Ok(None);
        }
        let (mut buffer, mut end) = (ptr::null_mut(), 0);
        // SAFETY: a live decoder and valid out pointers.
        if unsafe { WebPAnimDecoderGetNext(dec, &mut buffer, &mut end) } == 0 || buffer.is_null() {
            return Err(corrupt("damaged frame"));
        }
        // The canvas comes from malloc, so it is aligned for u32.
        self.canvas = buffer.cast();
        let delay = end.saturating_sub(self.timestamp).max(0);
        self.timestamp = end;
        let opaque = is_opaque(self.pixels());
        Ok(Some((Duration::from_millis(delay as u64), opaque)))
    }

    fn pixels(&self) -> &[u32] {
        if self.canvas.is_null() {
            return &[];
        }
        // SAFETY: the decoder's canvas of `len` pixels, which it does not
        // change before the next call, and that needs `&mut self`.
        unsafe { std::slice::from_raw_parts(self.canvas, self.len) }
    }

    fn rewind(&mut self, _: &[u8]) -> Result<(), DecodeError> {
        // SAFETY: a live decoder.
        unsafe { WebPAnimDecoderReset(self.dec.as_ptr()) };
        self.canvas = ptr::null();
        self.timestamp = 0;
        Ok(())
    }
}
