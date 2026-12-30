//! How thumbnails are stored: a colour JPEG of the premultiplied pixels and,
//! only if the image is not opaque, a grayscale JPEG of the alpha.

use std::ffi::{c_int, c_void};

use crate::decode::{self, Image};

const INIT_COMPRESS: c_int = 0;
const PARAM_QUALITY: c_int = 3;
const PARAM_SUBSAMP: c_int = 4;
const SAMP_420: c_int = 2;
const SAMP_GRAY: c_int = 3;
const PF_GRAY: c_int = 6;
const PF_BGRX: c_int = 3;
const QUALITY: c_int = 85;

#[link(name = "turbojpeg")]
unsafe extern "C" {
    fn tj3Init(init_type: c_int) -> *mut c_void;
    fn tj3Destroy(handle: *mut c_void);
    fn tj3Set(handle: *mut c_void, param: c_int, value: c_int) -> c_int;
    fn tj3Compress8(
        handle: *mut c_void,
        src: *const u8,
        width: c_int,
        pitch: c_int,
        height: c_int,
        pixel_format: c_int,
        jpeg_buf: *mut *mut u8,
        jpeg_size: *mut usize,
    ) -> c_int;
    fn tj3Free(buffer: *mut c_void);
}

/// `src` holds `width * height` pixels of `format`, tightly packed.
fn compress(src: &[u8], width: u32, height: u32, format: c_int, samp: c_int) -> Option<Vec<u8>> {
    let bytes = if format == PF_GRAY { 1 } else { 4 };
    assert_eq!(src.len(), width as usize * height as usize * bytes);
    // SAFETY: the source length was just checked against the dimensions and
    // format. TurboJPEG allocates the output, which is copied and freed here,
    // as is the handle.
    unsafe {
        let handle = tj3Init(INIT_COMPRESS);
        if handle.is_null() {
            return None;
        }
        tj3Set(handle, PARAM_QUALITY, QUALITY);
        tj3Set(handle, PARAM_SUBSAMP, samp);
        let mut buf = std::ptr::null_mut();
        let mut size = 0;
        let status = tj3Compress8(
            handle,
            src.as_ptr(),
            width as c_int,
            0,
            height as c_int,
            format,
            &mut buf,
            &mut size,
        );
        let out =
            (status == 0 && !buf.is_null()).then(|| std::slice::from_raw_parts(buf, size).to_vec());
        tj3Free(buf.cast());
        tj3Destroy(handle);
        out
    }
}

/// The colour and alpha planes; the latter is empty for an opaque image.
pub(super) fn encode(img: &Image) -> Option<(Vec<u8>, Vec<u8>)> {
    let bgra: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_le_bytes()).collect();
    let color = compress(&bgra, img.width, img.height, PF_BGRX, SAMP_420)?;
    let alpha = if img.opaque {
        Vec::new()
    } else {
        let gray: Vec<u8> = img.pixels.iter().map(|p| (p >> 24) as u8).collect();
        compress(&gray, img.width, img.height, PF_GRAY, SAMP_GRAY)?
    };
    Some((color, alpha))
}

pub(super) fn decode(color: &[u8], alpha: &[u8]) -> Option<Image> {
    let mut img = decode::decode_bytes(color).ok()?;
    if img.width.max(img.height) > super::THUMB_SIZE {
        return None;
    }
    if !alpha.is_empty() {
        let mask = decode::decode_bytes(alpha).ok()?;
        if (mask.width, mask.height) != (img.width, img.height) {
            return None;
        }
        for (p, m) in img.pixels.iter_mut().zip(&mask.pixels) {
            let a = m & 0xff;
            // JPEG is lossy: keep every channel within the alpha.
            let [b, g, r, _] = p.to_le_bytes().map(|c| c.min(a as u8));
            *p = u32::from_le_bytes([b, g, r, a as u8]);
        }
        img.opaque = img.pixels.iter().all(|p| p >> 24 == 0xff);
    }
    Some(img)
}
