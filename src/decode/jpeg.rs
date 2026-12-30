//! FFI to the TurboJPEG 3 API (turbojpeg.h).

use std::ffi::{CStr, c_char, c_int, c_void};

use super::{DecodeError, Format, Image, MAX_PIXELS, exif, pixel_count, zeroed};

const INIT_DECOMPRESS: c_int = 1;
const PARAM_JPEGWIDTH: c_int = 5;
const PARAM_JPEGHEIGHT: c_int = 6;
const PARAM_PRECISION: c_int = 7;
const PARAM_COLORSPACE: c_int = 8;
const PARAM_SCANLIMIT: c_int = 13;
const PARAM_LOSSLESS: c_int = 15;
const PARAM_MAXPIXELS: c_int = 24;
const PF_GRAY: c_int = 6;
const PF_BGRA: c_int = 8;
const PF_CMYK: c_int = 11;
const CS_GRAY: c_int = 2;
const CS_CMYK: c_int = 3;
const CS_YCCK: c_int = 4;
const ERR_WARNING: c_int = 0;
/// Its alpha is zero, so BGRA output can never produce it.
const UNWRITTEN: u32 = 0x00ba_dbad;
/// TurboJPEG's downscaling factors (num, denom), smallest first.
const SCALES: [(u32, u32); 7] = [(1, 8), (1, 4), (3, 8), (1, 2), (5, 8), (3, 4), (7, 8)];

#[repr(C)]
struct ScalingFactor {
    num: c_int,
    denom: c_int,
}

#[link(name = "turbojpeg")]
unsafe extern "C" {
    fn tj3Init(init_type: c_int) -> *mut c_void;
    fn tj3Destroy(handle: *mut c_void);
    fn tj3Set(handle: *mut c_void, param: c_int, value: c_int) -> c_int;
    fn tj3Get(handle: *mut c_void, param: c_int) -> c_int;
    fn tj3GetErrorStr(handle: *mut c_void) -> *const c_char;
    fn tj3GetErrorCode(handle: *mut c_void) -> c_int;
    fn tj3SetScalingFactor(handle: *mut c_void, factor: ScalingFactor) -> c_int;
    fn tj3DecompressHeader(handle: *mut c_void, buf: *const u8, size: usize) -> c_int;
    fn tj3Decompress8(
        handle: *mut c_void,
        buf: *const u8,
        size: usize,
        dst: *mut u8,
        pitch: c_int,
        pixel_format: c_int,
    ) -> c_int;
}

struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a non-null handle, destroyed once.
        unsafe { tj3Destroy(self.0) }
    }
}

impl Handle {
    /// Turns a failed call into an error. Warnings (such as a short or slightly
    /// damaged entropy stream) still leave a usable image, so they pass.
    fn check(&self, status: c_int) -> Result<(), DecodeError> {
        // SAFETY: valid handle; the error string is NUL-terminated.
        unsafe {
            if status == 0 || tj3GetErrorCode(self.0) == ERR_WARNING {
                return Ok(());
            }
        }
        Err(self.error())
    }

    fn error(&self) -> DecodeError {
        // SAFETY: valid handle; the error string is NUL-terminated.
        let why = unsafe { CStr::from_ptr(tj3GetErrorStr(self.0)) }.to_string_lossy();
        DecodeError::Corrupt(Format::Jpeg, why.into_owned())
    }
}

/// A decompressor that has read the header of `data`, and the size there.
fn header(data: &[u8]) -> Result<(Handle, u32, u32), DecodeError> {
    // SAFETY: no preconditions.
    let handle = unsafe { tj3Init(INIT_DECOMPRESS) };
    if handle.is_null() {
        return Err(DecodeError::OutOfMemory);
    }
    let handle = Handle(handle);
    // SAFETY: valid handle, and the input pointer and length come from a slice.
    let (status, width, height) = unsafe {
        tj3Set(handle.0, PARAM_SCANLIMIT, 500);
        tj3Set(handle.0, PARAM_MAXPIXELS, MAX_PIXELS as c_int);
        let status = tj3DecompressHeader(handle.0, data.as_ptr(), data.len());
        (
            status,
            tj3Get(handle.0, PARAM_JPEGWIDTH),
            tj3Get(handle.0, PARAM_JPEGHEIGHT),
        )
    };
    handle.check(status)?;
    if width <= 0 || height <= 0 {
        return Err(DecodeError::Corrupt(Format::Jpeg, "no image".into()));
    }
    Ok((handle, width as u32, height as u32))
}

pub(super) fn dimensions(data: &[u8]) -> Result<(u32, u32), DecodeError> {
    let (_, width, height) = header(data)?;
    Ok((width, height))
}

pub(super) fn decode(data: &[u8], min_long_side: Option<u32>) -> Result<Image, DecodeError> {
    let (handle, mut width, mut height) = header(data)?;
    // SAFETY: valid handle.
    let (precision, colorspace, lossless) = unsafe {
        (
            tj3Get(handle.0, PARAM_PRECISION),
            tj3Get(handle.0, PARAM_COLORSPACE),
            tj3Get(handle.0, PARAM_LOSSLESS),
        )
    };
    let mut len = pixel_count(Format::Jpeg, width, height)?;
    if precision > 8 {
        return Err(DecodeError::Unsupported(Format::Jpeg, "more than 8 bits"));
    }
    // TurboJPEG converts gray and YCbCr to BGRA itself, but not CMYK.
    let cmyk = matches!(colorspace, CS_CMYK | CS_YCCK);
    // TurboJPEG's TJSCALED: rounds up.
    let scaled = |side: u32, (num, denom): (u32, u32)| (side * num).div_ceil(denom);
    // Lossless images cannot be scaled: tj3SetScalingFactor still succeeds for
    // them, but tj3Decompress8 then writes the full image.
    let scale = min_long_side.filter(|_| lossless == 0).and_then(|min| {
        let long = width.max(height);
        SCALES.into_iter().find(|&s| scaled(long, s) >= min)
    });
    if let Some(s) = scale {
        let factor = ScalingFactor {
            num: s.0 as c_int,
            denom: s.1 as c_int,
        };
        // SAFETY: valid handle of a lossy image.
        if unsafe { tj3SetScalingFactor(handle.0, factor) } == 0 {
            (width, height) = (scaled(width, s), scaled(height, s));
            len = width as usize * height as usize;
        }
    }
    // Lossless images get no colour conversion, so gray ones are expanded here.
    let gray = lossless != 0 && colorspace == CS_GRAY;
    let mut pixels = zeroed(len)?;
    // Still there afterwards if decoding stopped before the last row. Gray
    // output is one byte a pixel, at the start of the buffer.
    let last_row = if gray {
        (len - width as usize) / 4..len.div_ceil(4)
    } else {
        len - 1..len
    };
    pixels[last_row.clone()].fill(UNWRITTEN);
    // SAFETY: the destination holds width * height 4-byte pixels, the size that
    // was just read from this same input, and pitch 0 means tightly packed.
    let status = unsafe {
        tj3Decompress8(
            handle.0,
            data.as_ptr(),
            data.len(),
            pixels.as_mut_ptr().cast(),
            0,
            match (cmyk, gray) {
                (true, _) => PF_CMYK,
                (_, true) => PF_GRAY,
                _ => PF_BGRA,
            },
        )
    };
    handle.check(status)?;
    // A fatal error after a warning is still reported as a warning.
    if status != 0 && pixels[last_row].iter().all(|&p| p == UNWRITTEN) {
        return Err(handle.error());
    }
    if gray {
        gray_to_argb(&mut pixels);
    }
    if cmyk {
        cmyk_to_argb(&mut pixels, exif::has_adobe_marker(data));
    }
    let image = Image {
        width,
        height,
        pixels,
        opaque: true,
    };
    // Thumbnail workers must not compete with rendering for its threads.
    exif::orient(image, exif::orientation(data), min_long_side.is_none())
}

/// Expands the gray bytes at the start of the buffer to opaque pixels, from
/// the end so that none is overwritten before it is read.
fn gray_to_argb(pixels: &mut [u32]) {
    for i in (0..pixels.len()).rev() {
        let value = pixels[i / 4].to_ne_bytes()[i % 4];
        pixels[i] = 0xff00_0000 | (u32::from(value) * 0x01_0101);
    }
}

/// Naive CMYK conversion. Adobe applications store the values inverted.
fn cmyk_to_argb(pixels: &mut [u32], inverted: bool) {
    let flip = if inverted { 0 } else { u32::MAX };
    for p in pixels {
        let [c, m, y, k] = (*p ^ flip).to_le_bytes().map(u32::from);
        let mul = |v: u32| (v * k + 127) / 255;
        *p = 0xff00_0000 | mul(c) << 16 | mul(m) << 8 | mul(y);
    }
}
