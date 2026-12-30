//! Animated JPEG XL. libjxl composes the canvases ("coalescing").

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::time::Duration;

use super::{
    Api, BASIC_INFO, BasicInfo, COLOR_ENCODING, ColorEncoding, Decoder, ERROR, FULL_IMAGE,
    NATIVE_ENDIAN, NEED_IMAGE_OUT_BUFFER, NEED_MORE_INPUT, PixelFormat, SUCCESS, TYPE_UINT8,
    Threadpool, api, check, corrupt, to_argb,
};
use crate::decode::anim::{Parts, Source, check_limit};
use crate::decode::dl::{Library, functions};
use crate::decode::{DecodeError, Format, pixel_count, zeroed};

/// Estimated peak bytes per pixel while playing, ours and the library's: up to
/// 65 measured with libjxl 0.13 on 2000x2000 files, lossless and lossy, 8 and
/// 16 bits, with alpha, plus a margin.
const BYTES_PER_PIXEL: usize = 80;
const FRAME: c_int = 0x400;
const EVENTS: c_int = BASIC_INFO | COLOR_ENCODING | FRAME | FULL_IMAGE;

/// JxlFrameHeader, which ends with JxlLayerInfo.
#[repr(C)]
struct FrameHeader {
    duration: u32,
    timecode: u32,
    name_length: u32,
    is_last: c_int,
    layer: [u32; 10],
}

// Size as reported by the C compiler for libjxl 0.13.
const _: () = assert!(size_of::<FrameHeader>() == 56);
const _: () = assert!(std::mem::offset_of!(BasicInfo, have_animation) == 44);
const _: () = assert!(std::mem::offset_of!(BasicInfo, animation) == 80);

functions! {
    Frames {
        fn JxlDecoderGetFrameHeader(dec: *const c_void, header: *mut FrameHeader) -> c_int;
        fn JxlDecoderRewind(dec: *mut c_void);
    }
}

fn frames_api(api: &Api) -> Result<&'static Frames, DecodeError> {
    static API: OnceLock<Result<Frames, String>> = OnceLock::new();
    API.get_or_init(|| {
        // SAFETY: no arguments.
        let version = unsafe { (api.dec.JxlDecoderVersion)() };
        // The library that `api` loaded.
        let lib = Library::open(match version / 1000 {
            13 => c"libjxl.so.0.13",
            12 => c"libjxl.so.0.12",
            _ => c"libjxl.so.0.11",
        })?;
        // SAFETY: the declarations above are those of jxl/decode.h.
        unsafe { Frames::load(&lib) }
    })
    .as_ref()
    .map_err(|why| DecodeError::Unavailable(Format::Jxl, why.clone()))
}

struct Player {
    api: &'static Api,
    frames: &'static Frames,
    // Declared before the pool, so destroyed before it.
    dec: Decoder<'static>,
    pool: Option<Threadpool<'static>>,
    info: BasicInfo,
    canvas: Vec<u32>,
    len: usize,
}

// SAFETY: a JxlDecoder and its thread pool may move between threads, and are
// only reached through `&mut self`.
unsafe impl Send for Player {}

impl Player {
    /// Gives the decoder the file from the start.
    fn set_input(&mut self, data: &[u8]) -> Result<(), DecodeError> {
        // SAFETY: a new or rewound decoder; `Animation` keeps `data` unchanged
        // for longer than the decoder.
        unsafe {
            check((self.api.dec.JxlDecoderSetInput)(
                self.dec.1,
                data.as_ptr(),
                data.len(),
            ))?;
            (self.api.dec.JxlDecoderCloseInput)(self.dec.1);
        }
        Ok(())
    }

    /// Runs the decoder to the next frame header or finished image.
    fn process(&mut self) -> Result<c_int, DecodeError> {
        let (api, raw) = (self.api, self.dec.1);
        let format = PixelFormat {
            num_channels: 4,
            data_type: TYPE_UINT8,
            endianness: NATIVE_ENDIAN,
            align: 0,
        };
        loop {
            // SAFETY: the input and any output buffer are still alive.
            match unsafe { (api.dec.JxlDecoderProcessInput)(raw) } {
                BASIC_INFO => {
                    // SAFETY: the struct is at least as large as the library's.
                    check(unsafe { (api.dec.JxlDecoderGetBasicInfo)(raw, &mut self.info) })?;
                    return Ok(BASIC_INFO);
                }
                COLOR_ENCODING => {
                    if self.info.uses_original_profile == 0 {
                        // As for still images; failure leaves the default.
                        let mut srgb = ColorEncoding([0; 32]);
                        // SAFETY: the buffer is larger than JxlColorEncoding.
                        unsafe {
                            let gray = self.info.num_color_channels == 1;
                            (api.dec.JxlColorEncodingSetToSRGB)(&mut srgb, gray.into());
                            (api.dec.JxlDecoderSetPreferredColorProfile)(raw, &srgb);
                        }
                    }
                }
                NEED_IMAGE_OUT_BUFFER => {
                    let mut size = 0;
                    // SAFETY: valid decoder and pointers.
                    check(unsafe {
                        (api.dec.JxlDecoderImageOutBufferSize)(raw, &format, &mut size)
                    })?;
                    if self.len.checked_mul(4) != Some(size) {
                        return Err(corrupt("inconsistent image size"));
                    }
                    if self.canvas.is_empty() {
                        self.canvas = zeroed(self.len)?;
                    }
                    // SAFETY: the canvas holds `size` bytes, and is neither
                    // moved nor freed while the decoder can write to it.
                    check(unsafe {
                        (api.dec.JxlDecoderSetImageOutBuffer)(
                            raw,
                            &format,
                            self.canvas.as_mut_ptr().cast(),
                            size,
                        )
                    })?;
                }
                event @ (FRAME | FULL_IMAGE | SUCCESS) => return Ok(event),
                NEED_MORE_INPUT => return Err(corrupt("truncated data")),
                ERROR => return Err(corrupt("damaged data")),
                _ => return Err(corrupt("no image")),
            }
        }
    }

    fn header(&self) -> Result<FrameHeader, DecodeError> {
        // SAFETY: integers; all zeroes is a valid value.
        let mut header: FrameHeader = unsafe { std::mem::zeroed() };
        // SAFETY: called after the frame event, with a matching struct.
        check(unsafe { (self.frames.JxlDecoderGetFrameHeader)(self.dec.1, &mut header) })?;
        Ok(header)
    }
}

pub(in crate::decode) fn open(data: &[u8], limit: usize) -> Result<Option<Parts>, DecodeError> {
    // Without the library, the still decoder says so.
    let Ok(api) = api() else {
        return Ok(None);
    };
    let frames = frames_api(api)?;
    // SAFETY: the default memory manager.
    let dec = unsafe { (api.dec.JxlDecoderCreate)(ptr::null()) };
    if dec.is_null() {
        return Err(DecodeError::OutOfMemory);
    }
    let mut player = Player {
        api,
        frames,
        dec: Decoder(api, dec),
        pool: None,
        // SAFETY: integers and floats; all zeroes is a valid value.
        info: unsafe { std::mem::zeroed() },
        canvas: Vec::new(),
        len: 0,
    };
    // SAFETY: a new decoder.
    check(unsafe { (api.dec.JxlDecoderSubscribeEvents)(dec, EVENTS) })?;
    player.set_input(data)?;
    if player.process()? != BASIC_INFO || player.info.have_animation == 0 {
        return Ok(None);
    }
    let (width, height) = (player.info.xsize, player.info.ysize);
    player.len = pixel_count(Format::Jxl, width, height)?;
    check_limit(player.len.saturating_mul(BYTES_PER_PIXEL), limit)?;
    // An "animation" of one frame is a still image.
    if player.process()? != FRAME || player.header()?.is_last != 0 {
        return Ok(None);
    }

    // SAFETY: a live decoder.
    unsafe { (frames.JxlDecoderRewind)(dec) };
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    // SAFETY: the default memory manager.
    let runner = unsafe { (api.threads.JxlThreadParallelRunnerCreate)(ptr::null(), workers) };
    if runner.is_null() {
        return Err(DecodeError::OutOfMemory);
    }
    player.pool = Some(Threadpool(api, runner));
    // SAFETY: a rewound decoder; the runner outlives it.
    check(unsafe { (api.dec.JxlDecoderSetParallelRunner)(dec, api.runner, runner) })?;
    player.set_input(data)?;
    let loops = player.info.animation[2];
    Ok(Some(Parts {
        source: Box::new(player),
        width,
        height,
        loops: (loops != 0).then_some(loops),
    }))
}

impl Source for Player {
    fn next_frame(&mut self, _: &[u8]) -> Result<Option<(Duration, bool)>, DecodeError> {
        let mut ticks = 0;
        loop {
            match self.process()? {
                FRAME => ticks = self.header()?.duration,
                FULL_IMAGE => break,
                SUCCESS => return Ok(None),
                _ => {}
            }
        }
        if self.canvas.is_empty() {
            return Err(corrupt("no image"));
        }
        let has_alpha = self.info.alpha_bits != 0;
        let straight = has_alpha && self.info.alpha_premultiplied == 0;
        let opaque = to_argb(
            &mut self.canvas,
            self.info.xsize as usize,
            has_alpha,
            straight,
        );
        // A tick lasts denominator / numerator seconds.
        let [numerator, denominator, ..] = self.info.animation;
        let nanos = (u128::from(ticks) * u128::from(denominator) * 1_000_000_000)
            .checked_div(u128::from(numerator))
            .unwrap_or(0);
        let delay = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        Ok(Some((delay, opaque)))
    }

    fn pixels(&self) -> &[u32] {
        &self.canvas
    }

    fn rewind(&mut self, data: &[u8]) -> Result<(), DecodeError> {
        // SAFETY: a live decoder, which keeps its settings.
        unsafe { (self.frames.JxlDecoderRewind)(self.dec.1) };
        self.set_input(data)
    }
}
