//! FFI to libjxl (jxl/decode.h, jxl/thread_parallel_runner.h). Only the first
//! frame is decoded.

use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::dl::{Library, functions};
use super::{
    DecodeError, Format, Image, clamp_to_alpha, is_opaque, pixel_count, premultiply, threads,
    zeroed,
};
use crate::par;

pub(super) mod anim;

/// Estimated peak bytes per pixel of a still decode, ours and the library's: up
/// to 54 (progressive lossy; others under 18) measured with libjxl 0.13 on
/// 2000x2000 files, lossless and lossy, 8 and 16 bits, with alpha, plus a
/// margin.
const STILL_BYTES_PER_PIXEL: u64 = 64;
const TYPE_UINT8: c_int = 2;
const NATIVE_ENDIAN: c_int = 0;
const SUCCESS: c_int = 0;
const ERROR: c_int = 1;
const NEED_MORE_INPUT: c_int = 2;
const NEED_IMAGE_OUT_BUFFER: c_int = 5;
const BASIC_INFO: c_int = 0x40;
const COLOR_ENCODING: c_int = 0x100;
const FULL_IMAGE: c_int = 0x1000;

/// JxlBasicInfo. The header reserves padding for new fields.
#[repr(C)]
struct BasicInfo {
    have_container: c_int,
    xsize: u32,
    ysize: u32,
    bits_per_sample: u32,
    exponent_bits_per_sample: u32,
    intensity_target: f32,
    min_nits: f32,
    relative_to_max_display: c_int,
    linear_below: f32,
    uses_original_profile: c_int,
    have_preview: c_int,
    have_animation: c_int,
    orientation: c_int,
    num_color_channels: u32,
    num_extra_channels: u32,
    alpha_bits: u32,
    alpha_exponent_bits: u32,
    alpha_premultiplied: c_int,
    preview: [u32; 2],
    animation: [u32; 4],
    intrinsic_xsize: u32,
    intrinsic_ysize: u32,
    pad: [u8; 100 + 256],
}

#[repr(C)]
struct PixelFormat {
    num_channels: u32,
    data_type: c_int,
    endianness: c_int,
    align: usize,
}

/// JxlColorEncoding, which only the library reads and writes: 104 bytes.
#[repr(C)]
struct ColorEncoding([u64; 32]);

// Offsets as reported by the C compiler for libjxl 0.13.
const _: () = {
    assert!(std::mem::offset_of!(BasicInfo, uses_original_profile) == 36);
    assert!(std::mem::offset_of!(BasicInfo, num_color_channels) == 52);
    assert!(std::mem::offset_of!(BasicInfo, alpha_bits) == 60);
    assert!(std::mem::offset_of!(BasicInfo, alpha_premultiplied) == 68);
    assert!(std::mem::offset_of!(BasicInfo, pad) == 104);
    assert!(size_of::<PixelFormat>() == 24);
};

type Runner = unsafe extern "C" fn();

functions! {
    Decoding {
        fn JxlDecoderVersion() -> u32;
        fn JxlDecoderCreate(manager: *const c_void) -> *mut c_void;
        fn JxlDecoderDestroy(dec: *mut c_void);
        fn JxlDecoderSubscribeEvents(dec: *mut c_void, events: c_int) -> c_int;
        fn JxlDecoderSetParallelRunner(dec: *mut c_void, runner: Runner, opaque: *mut c_void) -> c_int;
        fn JxlDecoderSetInput(dec: *mut c_void, data: *const u8, size: usize) -> c_int;
        fn JxlDecoderCloseInput(dec: *mut c_void);
        fn JxlDecoderProcessInput(dec: *mut c_void) -> c_int;
        fn JxlDecoderGetBasicInfo(dec: *const c_void, info: *mut BasicInfo) -> c_int;
        fn JxlDecoderSetPreferredColorProfile(dec: *mut c_void, encoding: *const ColorEncoding) -> c_int;
        fn JxlDecoderImageOutBufferSize(
            dec: *const c_void,
            format: *const PixelFormat,
            size: *mut usize,
        ) -> c_int;
        fn JxlDecoderSetImageOutBuffer(
            dec: *mut c_void,
            format: *const PixelFormat,
            buffer: *mut c_void,
            size: usize,
        ) -> c_int;
        fn JxlColorEncodingSetToSRGB(encoding: *mut ColorEncoding, is_gray: c_int);
    }
}

functions! {
    Threads {
        fn JxlThreadParallelRunnerCreate(manager: *const c_void, threads: usize) -> *mut c_void;
        fn JxlThreadParallelRunnerDestroy(runner: *mut c_void);
    }
}

struct Api {
    dec: Decoding,
    threads: Threads,
    /// JxlThreadParallelRunner, which we only hand to the decoder.
    runner: Runner,
}

/// The versions whose declarations match the ones above.
fn load() -> Result<Api, String> {
    let (lib, threads, minor) = [
        (c"libjxl.so.0.13", c"libjxl_threads.so.0.13", 13),
        (c"libjxl.so.0.12", c"libjxl_threads.so.0.12", 12),
        (c"libjxl.so.0.11", c"libjxl_threads.so.0.11", 11),
    ]
    .into_iter()
    .find_map(|(lib, threads, minor)| Some((Library::open(lib).ok()?, threads, minor)))
    .ok_or("cannot load libjxl 0.11 to 0.13")?;
    let threads = Library::open(threads)?;
    // SAFETY: the declarations above are those of the libjxl headers.
    let api = unsafe {
        Api {
            dec: Decoding::load(&lib)?,
            threads: Threads::load(&threads)?,
            runner: threads.symbol("JxlThreadParallelRunner\0")?,
        }
    };
    // SAFETY: no arguments.
    let version = unsafe { (api.dec.JxlDecoderVersion)() };
    if version / 1000 != minor {
        return Err(format!("unexpected libjxl version {version}"));
    }
    Ok(api)
}

fn api() -> Result<&'static Api, DecodeError> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load)
        .as_ref()
        .map_err(|why| DecodeError::Unavailable(Format::Jxl, why.clone()))
}

fn corrupt(why: &str) -> DecodeError {
    DecodeError::Corrupt(Format::Jxl, why.into())
}

struct Threadpool<'a>(&'a Api, *mut c_void);

impl Drop for Threadpool<'_> {
    fn drop(&mut self) {
        // SAFETY: a non-null runner, destroyed once, after its decoder.
        unsafe { (self.0.threads.JxlThreadParallelRunnerDestroy)(self.1) }
    }
}

struct Decoder<'a>(&'a Api, *mut c_void);

impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        // SAFETY: a non-null decoder, destroyed once.
        unsafe { (self.0.dec.JxlDecoderDestroy)(self.1) }
    }
}

fn check(status: c_int) -> Result<(), DecodeError> {
    if status == SUCCESS {
        Ok(())
    } else {
        Err(corrupt("libjxl refused the request"))
    }
}

/// A new decoder reporting `events` for `data`, which the caller must keep
/// unchanged while the decoder lives.
fn create<'a>(api: &'a Api, data: &[u8], events: c_int) -> Result<Decoder<'a>, DecodeError> {
    // SAFETY: the default memory manager.
    let dec = unsafe { (api.dec.JxlDecoderCreate)(ptr::null()) };
    if dec.is_null() {
        return Err(DecodeError::OutOfMemory);
    }
    let dec = Decoder(api, dec);
    // SAFETY: a new decoder; see above for `data`.
    unsafe {
        check((api.dec.JxlDecoderSubscribeEvents)(dec.1, events))?;
        check((api.dec.JxlDecoderSetInput)(
            dec.1,
            data.as_ptr(),
            data.len(),
        ))?;
        (api.dec.JxlDecoderCloseInput)(dec.1);
    }
    Ok(dec)
}

/// The upright size and the peak bytes per pixel, from the basic info alone.
pub(super) fn probe(data: &[u8]) -> Result<(u32, u32, u64), DecodeError> {
    let api = api()?;
    // `data` outlives the decoder, which is dropped on return.
    let dec = create(api, data, BASIC_INFO)?;
    // SAFETY: the input is still alive.
    if unsafe { (api.dec.JxlDecoderProcessInput)(dec.1) } != BASIC_INFO {
        return Err(corrupt("no image"));
    }
    // SAFETY: integers and floats; all zeroes is a valid value.
    let mut info: BasicInfo = unsafe { std::mem::zeroed() };
    // SAFETY: the struct is at least as large as the library's.
    check(unsafe { (api.dec.JxlDecoderGetBasicInfo)(dec.1, &mut info) })?;
    Ok((info.xsize, info.ysize, STILL_BYTES_PER_PIXEL))
}

pub(super) fn decode(data: &[u8], parallel: bool) -> Result<Image, DecodeError> {
    let api = api()?;
    let share = parallel.then(threads::share);
    let workers = share.as_ref().map_or(1, |s| s.threads);
    // Without a runner the library works on the calling thread alone.
    let pool = if workers > 1 {
        // SAFETY: the default memory manager.
        let runner = unsafe { (api.threads.JxlThreadParallelRunnerCreate)(ptr::null(), workers) };
        if runner.is_null() {
            return Err(DecodeError::OutOfMemory);
        }
        Some(Threadpool(api, runner))
    } else {
        None
    };
    // Declared after the pool, so destroyed before it. `data` outlives it.
    let dec = create(api, data, BASIC_INFO | COLOR_ENCODING | FULL_IMAGE)?;
    if let Some(pool) = &pool {
        // SAFETY: a new decoder; the runner outlives it.
        check(unsafe { (api.dec.JxlDecoderSetParallelRunner)(dec.1, api.runner, pool.1) })?;
    }
    first_frame(&dec, parallel)
}

fn first_frame(dec: &Decoder, parallel: bool) -> Result<Image, DecodeError> {
    let (api, raw) = (dec.0, dec.1);
    // RGBA in memory, also for grayscale images.
    let format = PixelFormat {
        num_channels: 4,
        data_type: TYPE_UINT8,
        endianness: NATIVE_ENDIAN,
        align: 0,
    };
    // SAFETY: integers and floats; all zeroes is a valid value.
    let mut info: BasicInfo = unsafe { std::mem::zeroed() };
    let mut pixels = Vec::new();
    loop {
        // SAFETY: the input and any output buffer set below are still alive.
        match unsafe { (api.dec.JxlDecoderProcessInput)(raw) } {
            BASIC_INFO => {
                // SAFETY: the struct is at least as large as the library's.
                check(unsafe { (api.dec.JxlDecoderGetBasicInfo)(raw, &mut info) })?;
                pixel_count(Format::Jxl, info.xsize, info.ysize)?;
            }
            COLOR_ENCODING => {
                if info.uses_original_profile == 0 {
                    // XYB can be converted to sRGB without a CMS. Where it
                    // cannot, the library's choice stands, so ignore that.
                    let mut srgb = ColorEncoding([0; 32]);
                    // SAFETY: the buffer is larger than JxlColorEncoding.
                    unsafe {
                        let gray = info.num_color_channels == 1;
                        (api.dec.JxlColorEncodingSetToSRGB)(&mut srgb, gray.into());
                        (api.dec.JxlDecoderSetPreferredColorProfile)(raw, &srgb);
                    }
                }
            }
            NEED_IMAGE_OUT_BUFFER => {
                let len = pixel_count(Format::Jxl, info.xsize, info.ysize)?;
                let mut size = 0;
                // SAFETY: valid decoder and pointers.
                check(unsafe { (api.dec.JxlDecoderImageOutBufferSize)(raw, &format, &mut size) })?;
                if len.checked_mul(4) != Some(size) {
                    return Err(corrupt("inconsistent image size"));
                }
                pixels = zeroed(len)?;
                // SAFETY: the buffer holds `size` bytes, and is neither moved
                // nor freed while the decoder can write to it.
                check(unsafe {
                    (api.dec.JxlDecoderSetImageOutBuffer)(
                        raw,
                        &format,
                        pixels.as_mut_ptr().cast(),
                        size,
                    )
                })?;
            }
            // With coalescing (the default), this is a whole canvas.
            FULL_IMAGE => break,
            NEED_MORE_INPUT => return Err(corrupt("truncated data")),
            ERROR => return Err(corrupt("damaged data")),
            _ => return Err(corrupt("no image")),
        }
    }
    if pixels.is_empty() {
        return Err(corrupt("no image"));
    }
    let has_alpha = info.alpha_bits != 0;
    let straight = has_alpha && info.alpha_premultiplied == 0;
    let width = info.xsize as usize;
    let opaque = to_argb(&mut pixels, width, has_alpha, straight, parallel);
    Ok(Image {
        width: info.xsize,
        height: info.ysize,
        pixels,
        opaque,
    })
}

/// Turns RGBA bytes into premultiplied 0xAARRGGBB; returns whether all pixels
/// are opaque.
fn to_argb(
    pixels: &mut [u32],
    width: usize,
    has_alpha: bool,
    straight: bool,
    parallel: bool,
) -> bool {
    let opaque = AtomicBool::new(true);
    let parallel = parallel && pixels.len() > 1 << 18;
    par::for_rows(pixels, width, parallel, |_, band| {
        for p in &mut *band {
            // 0xAABBGGRR on a little-endian machine.
            let v = u32::from_le(*p);
            *p = v & 0xff00_ff00 | v.rotate_left(16) & 0x00ff_00ff;
        }
        let all = if straight {
            premultiply(band)
        } else {
            if has_alpha {
                clamp_to_alpha(band);
            }
            !has_alpha || is_opaque(band)
        };
        if !all {
            opaque.store(false, Ordering::Relaxed);
        }
    });
    opaque.into_inner()
}
