//! FFI to libpng's simplified API (png.h), which needs no setjmp.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use super::{DecodeError, Format, Image, pixel_count, premultiply, zeroed};

const IMAGE_VERSION: u32 = 1;
const FORMAT_FLAG_ALPHA: u32 = 0x01;
/// PNG_FORMAT_FLAG_COLOR | _ALPHA | _BGR
const FORMAT_BGRA: u32 = 0x13;
/// Treat 16-bit images without colour information as sRGB, not linear.
const FLAG_16BIT_SRGB: u32 = 0x04;

#[repr(C)]
struct PngImage {
    opaque: *mut c_void,
    version: u32,
    width: u32,
    height: u32,
    format: u32,
    flags: u32,
    colormap_entries: u32,
    warning_or_error: u32,
    message: [c_char; 64],
}

const _: () = assert!(size_of::<PngImage>() == 104);

#[link(name = "png16")]
unsafe extern "C" {
    fn png_image_begin_read_from_memory(
        image: *mut PngImage,
        memory: *const c_void,
        size: usize,
    ) -> c_int;
    fn png_image_finish_read(
        image: *mut PngImage,
        background: *const c_void,
        buffer: *mut c_void,
        row_stride: i32,
        colormap: *mut c_void,
    ) -> c_int;
    fn png_image_free(image: *mut PngImage);
}

struct Reader(PngImage);

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: initialised by us; freeing an already freed image is a no-op.
        unsafe { png_image_free(&mut self.0) }
    }
}

impl Reader {
    fn error(&self) -> DecodeError {
        // SAFETY: libpng keeps the message NUL-terminated within the array,
        // which also started out as all zeroes.
        let why = unsafe { CStr::from_ptr(self.0.message.as_ptr()) };
        DecodeError::Corrupt(Format::Png, why.to_string_lossy().into_owned())
    }
}

/// Reads everything up to the pixel data. The reader must not outlive `data`.
/// libpng keeps the address of the image, hence the box.
fn begin(data: &[u8]) -> Result<Box<Reader>, DecodeError> {
    // SAFETY: integers and a pointer, which libpng requires to start as zero.
    let mut reader = Box::new(Reader(unsafe { std::mem::zeroed() }));
    reader.0.version = IMAGE_VERSION;
    // SAFETY: `data` outlives the reader, which the callers drop before it.
    let ok = unsafe {
        png_image_begin_read_from_memory(&mut reader.0, data.as_ptr().cast(), data.len())
    };
    if ok == 0 {
        return Err(reader.error());
    }
    Ok(reader)
}

pub(super) fn dimensions(data: &[u8]) -> Result<(u32, u32), DecodeError> {
    let reader = begin(data)?;
    Ok((reader.0.width, reader.0.height))
}

pub(super) fn decode(data: &[u8]) -> Result<Image, DecodeError> {
    let mut reader = begin(data)?;
    let (width, height) = (reader.0.width, reader.0.height);
    let len = pixel_count(Format::Png, width, height)?;
    let stride = i32::try_from(u64::from(width) * 4).map_err(|_| DecodeError::TooLarge)?;
    let has_alpha = reader.0.format & FORMAT_FLAG_ALPHA != 0;
    reader.0.format = FORMAT_BGRA;
    reader.0.flags |= FLAG_16BIT_SRGB;
    let mut pixels = zeroed(len)?;
    // SAFETY: the buffer holds `height` rows of `stride` one-byte components;
    // BGRA output is not colour-mapped and needs no background.
    let ok = unsafe {
        png_image_finish_read(
            &mut reader.0,
            ptr::null(),
            pixels.as_mut_ptr().cast(),
            stride,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(reader.error());
    }
    let opaque = !has_alpha || premultiply(&mut pixels);
    Ok(Image {
        width,
        height,
        pixels,
        opaque,
    })
}
