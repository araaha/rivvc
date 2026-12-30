//! FFI to libavif (avif/avif.h). Only the first frame is decoded.
//!
//! The decoder and image are allocated by the library and only their leading
//! fields are declared here; libavif 1.x appends new fields at the end.

use std::ffi::{CStr, c_char, c_int};
use std::sync::OnceLock;

use super::dl::{Library, functions};
use super::{
    DecodeError, Format, Image, MAX_PIXELS, clamp_to_alpha, exif, is_opaque, pixel_count, threads,
    zeroed,
};

pub(super) mod anim;

/// Estimated peak bytes per pixel of a still decode, ours, libavif's and the
/// codec's: up to 16 (8 bits) and 27 (10 and 12 bits) measured with libavif
/// 1.4 and dav1d 1.6 on 2000x2000 files with 4:4:4, alpha and rotation, plus a
/// margin.
const STILL_BYTES_PER_PIXEL: u64 = 32;
const STILL_BYTES_PER_DEEP_PIXEL: u64 = 48;
const RGB_FORMAT_BGRA: c_int = 4;
/// Of the strictness checks, only this one: files from older encoders lack the
/// properties that the others demand.
const STRICT_CLAP_VALID: u32 = 1 << 1;
const TRANSFORM_CLAP: u32 = 1 << 1;
const TRANSFORM_IROT: u32 = 1 << 2;
const TRANSFORM_IMIR: u32 = 1 << 3;
const RESULT_OK: c_int = 0;
const RESULT_OUT_OF_MEMORY: c_int = 26;

/// The start of avifDecoder.
#[repr(C)]
struct Decoder {
    codec_choice: c_int,
    max_threads: c_int,
    requested_source: c_int,
    allow_progressive: c_int,
    allow_incremental: c_int,
    ignore_exif: c_int,
    ignore_xmp: c_int,
    image_size_limit: u32,
    image_dimension_limit: u32,
    image_count_limit: u32,
    strict_flags: u32,
    image: *const AvifImage,
}

/// The start of avifImage.
#[repr(C)]
struct AvifImage {
    width: u32,
    height: u32,
    depth: u32,
    yuv_format: c_int,
    yuv_range: c_int,
    chroma_sample_position: c_int,
    yuv_planes: [*mut u8; 3],
    yuv_row_bytes: [u32; 3],
    owns_yuv: c_int,
    alpha_plane: *mut u8,
    alpha_row_bytes: u32,
    owns_alpha: c_int,
    alpha_premultiplied: c_int,
    icc: [usize; 2],
    color_primaries: u16,
    transfer_characteristics: u16,
    matrix_coefficients: u16,
    clli: [u16; 2],
    transform_flags: u32,
    pasp: [u32; 2],
    clap: [u32; 8],
    irot_angle: u8,
    imir_axis: u8,
}

/// avifRGBImage, which we allocate: padded in case it grows.
#[repr(C)]
struct RgbImage {
    width: u32,
    height: u32,
    depth: u32,
    format: c_int,
    chroma_upsampling: c_int,
    chroma_downsampling: c_int,
    avoid_libyuv: c_int,
    ignore_alpha: c_int,
    alpha_premultiplied: c_int,
    is_float: c_int,
    max_threads: c_int,
    pixels: *mut u8,
    row_bytes: u32,
    pad: [u64; 32],
}

#[repr(C)]
#[derive(Default)]
struct CropRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
struct Diagnostics {
    error: [c_char; 256],
}

// Offsets as reported by the C compiler for libavif 1.4.
const _: () = {
    assert!(std::mem::offset_of!(Decoder, image_size_limit) == 28);
    assert!(std::mem::offset_of!(Decoder, strict_flags) == 40);
    assert!(std::mem::offset_of!(Decoder, image) == 48);
    assert!(std::mem::offset_of!(AvifImage, yuv_planes) == 24);
    assert!(std::mem::offset_of!(AvifImage, alpha_plane) == 64);
    assert!(std::mem::offset_of!(AvifImage, icc) == 88);
    assert!(std::mem::offset_of!(AvifImage, transform_flags) == 116);
    assert!(std::mem::offset_of!(AvifImage, clap) == 128);
    assert!(std::mem::offset_of!(AvifImage, irot_angle) == 160);
    assert!(std::mem::offset_of!(AvifImage, imir_axis) == 161);
    assert!(std::mem::offset_of!(RgbImage, alpha_premultiplied) == 32);
    assert!(std::mem::offset_of!(RgbImage, pixels) == 48);
    assert!(std::mem::offset_of!(RgbImage, row_bytes) == 56);
    assert!(size_of::<CropRect>() == 16 && size_of::<Diagnostics>() == 256);
};

functions! {
    Avif {
        fn avifVersion() -> *const c_char;
        fn avifResultToString(result: c_int) -> *const c_char;
        fn avifDecoderCreate() -> *mut Decoder;
        fn avifDecoderDestroy(decoder: *mut Decoder);
        fn avifDecoderSetIOMemory(decoder: *mut Decoder, data: *const u8, size: usize) -> c_int;
        fn avifDecoderParse(decoder: *mut Decoder) -> c_int;
        fn avifDecoderNextImage(decoder: *mut Decoder) -> c_int;
        fn avifRGBImageSetDefaults(rgb: *mut RgbImage, image: *const AvifImage);
        fn avifImageYUVToRGB(image: *const AvifImage, rgb: *mut RgbImage) -> c_int;
        fn avifCropRectFromCleanApertureBox(
            rect: *mut CropRect,
            clap: *const [u32; 8],
            width: u32,
            height: u32,
            diagnostics: *mut Diagnostics,
        ) -> u32;
    }
}

fn load() -> Result<Avif, String> {
    let lib = Library::open(c"libavif.so.16")?;
    // SAFETY: the declarations above are those of avif.h. The function that
    // arrived last, in 1.2, is among them, so older versions fail here.
    let api = unsafe { Avif::load(&lib)? };
    // SAFETY: returns a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr((api.avifVersion)()) }.to_string_lossy();
    if !version.starts_with("1.") {
        return Err(format!("libavif {version} is not version 1"));
    }
    Ok(api)
}

fn api() -> Result<&'static Avif, DecodeError> {
    static API: OnceLock<Result<Avif, String>> = OnceLock::new();
    API.get_or_init(load)
        .as_ref()
        .map_err(|why| DecodeError::Unavailable(Format::Avif, why.clone()))
}

fn corrupt(why: &str) -> DecodeError {
    DecodeError::Corrupt(Format::Avif, why.into())
}

fn check(api: &Avif, result: c_int) -> Result<(), DecodeError> {
    match result {
        RESULT_OK => Ok(()),
        RESULT_OUT_OF_MEMORY => Err(DecodeError::OutOfMemory),
        // SAFETY: returns a static NUL-terminated string for any value.
        _ => Err(corrupt(
            &unsafe { CStr::from_ptr((api.avifResultToString)(result)) }.to_string_lossy(),
        )),
    }
}

struct Handle<'a>(&'a Avif, *mut Decoder);

impl Drop for Handle<'_> {
    fn drop(&mut self) {
        // SAFETY: a non-null decoder, destroyed once.
        unsafe { (self.0.avifDecoderDestroy)(self.1) }
    }
}

/// A decoder that has parsed `data`. It keeps pointers into `data`, which the
/// caller must keep unchanged while it lives.
fn create<'a>(api: &'a Avif, data: &[u8], threads: c_int) -> Result<Handle<'a>, DecodeError> {
    // SAFETY: no arguments.
    let decoder = unsafe { (api.avifDecoderCreate)() };
    if decoder.is_null() {
        return Err(DecodeError::OutOfMemory);
    }
    let decoder = Handle(api, decoder);
    // SAFETY: a live decoder, whose settings may be changed before parsing.
    unsafe {
        let d = &mut *decoder.1;
        d.max_threads = threads;
        d.ignore_exif = 1; // irot and imir are authoritative
        d.ignore_xmp = 1;
        d.image_size_limit = MAX_PIXELS as u32;
        d.strict_flags = STRICT_CLAP_VALID;
    }
    // SAFETY: the decoder does not copy `data`; see above.
    unsafe {
        check(
            api,
            (api.avifDecoderSetIOMemory)(decoder.1, data.as_ptr(), data.len()),
        )?;
        check(api, (api.avifDecoderParse)(decoder.1))?;
    }
    Ok(decoder)
}

/// The stored size and the peak bytes per pixel, from a parse alone.
pub(super) fn probe(data: &[u8]) -> Result<(u32, u32, u64), DecodeError> {
    let api = api()?;
    // `data` outlives the decoder, which is dropped on return.
    let decoder = create(api, data, 1)?;
    // SAFETY: after a successful parse the image exists.
    let image = unsafe { &*(*decoder.1).image };
    let decoding = if image.depth > 8 {
        STILL_BYTES_PER_DEEP_PIXEL
    } else {
        STILL_BYTES_PER_PIXEL
    };
    Ok((image.width, image.height, decoding))
}

pub(super) fn decode(data: &[u8], parallel: bool) -> Result<Image, DecodeError> {
    let api = api()?;
    let share = parallel.then(threads::share);
    let threads = share.as_ref().map_or(1, |s| s.threads) as c_int;
    // `data` outlives the decoder, which is dropped on return.
    let decoder = create(api, data, threads)?;
    // Refuse a large image before decoding it.
    // SAFETY: after a successful parse the image exists.
    let image = unsafe { &*(*decoder.1).image };
    pixel_count(Format::Avif, image.width, image.height)?;
    // SAFETY: a parsed decoder.
    check(api, unsafe { (api.avifDecoderNextImage)(decoder.1) })?;
    // SAFETY: still the decoder's image, unchanged until the next call.
    let image = unsafe { &*(*decoder.1).image };
    convert(api, image, threads)
}

/// Converts the current frame to upright premultiplied pixels.
fn convert(api: &Avif, image: &AvifImage, threads: c_int) -> Result<Image, DecodeError> {
    let (width, height) = (image.width, image.height);
    let len = pixel_count(Format::Avif, width, height)?;
    let mut pixels = zeroed(len)?;
    // SAFETY: integers and a pointer; all zeroes is a valid value.
    let mut rgb: RgbImage = unsafe { std::mem::zeroed() };
    // SAFETY: the struct is at least as large as the library's.
    unsafe { (api.avifRGBImageSetDefaults)(&mut rgb, image) };
    let has_alpha = !image.alpha_plane.is_null();
    rgb.depth = 8;
    rgb.format = RGB_FORMAT_BGRA;
    rgb.alpha_premultiplied = has_alpha.into();
    rgb.max_threads = threads;
    rgb.pixels = pixels.as_mut_ptr().cast();
    rgb.row_bytes = width.checked_mul(4).ok_or(DecodeError::TooLarge)?;
    // SAFETY: `pixels` holds `height` rows of `row_bytes`, and the dimensions
    // were taken from this image.
    check(api, unsafe { (api.avifImageYUVToRGB)(image, &mut rgb) })?;

    if has_alpha && image.alpha_premultiplied != 0 {
        clamp_to_alpha(&mut pixels);
    }

    let mut out = Image {
        width,
        height,
        pixels,
        opaque: true,
    };
    // In the order that MIAF prescribes: crop, rotate, mirror.
    if image.transform_flags & TRANSFORM_CLAP != 0 {
        out = crop(api, out, &image.clap)?;
    }
    if image.transform_flags & TRANSFORM_IROT != 0 {
        // Quarter turns anticlockwise, as the EXIF orientation doing the same.
        out = exif::orient(
            out,
            [1, 8, 3, 6][usize::from(image.irot_angle & 3)],
            threads > 1,
        )?;
    }
    if image.transform_flags & TRANSFORM_IMIR != 0 {
        // Axis 0 exchanges top and bottom, 1 left and right.
        out = exif::orient(out, if image.imir_axis == 0 { 4 } else { 2 }, threads > 1)?;
    }
    out.opaque = !has_alpha || is_opaque(&out.pixels);
    Ok(out)
}

fn crop(api: &Avif, mut image: Image, clap: &[u32; 8]) -> Result<Image, DecodeError> {
    let mut rect = CropRect::default();
    // SAFETY: integers; all zeroes is an empty message.
    let mut diagnostics: Diagnostics = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers to types matching the C ones.
    let ok = unsafe {
        (api.avifCropRectFromCleanApertureBox)(
            &mut rect,
            clap,
            image.width,
            image.height,
            &mut diagnostics,
        )
    };
    // avifBool is an int; compare the whole of it.
    if ok == 0
        || rect.width == 0
        || rect.height == 0
        || rect
            .x
            .checked_add(rect.width)
            .is_none_or(|r| r > image.width)
        || rect
            .y
            .checked_add(rect.height)
            .is_none_or(|b| b > image.height)
    {
        return Err(corrupt("invalid clean aperture"));
    }
    // Move the rows to the front, where they never overtake their sources.
    let (stride, w) = (image.width as usize, rect.width as usize);
    for row in 0..rect.height as usize {
        let from = (rect.y as usize + row) * stride + rect.x as usize;
        image.pixels.copy_within(from..from + w, row * w);
    }
    image.pixels.truncate(w * rect.height as usize);
    image.pixels.shrink_to_fit();
    image.width = rect.width;
    image.height = rect.height;
    Ok(image)
}
