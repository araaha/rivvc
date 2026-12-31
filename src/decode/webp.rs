//! FFI to libwebp and libwebpdemux (webp/decode.h, webp/demux.h).

use std::ffi::{c_int, c_void};
use std::ptr;

use super::{DecodeError, Format, Image, is_opaque, pixel_count, zeroed};

pub(super) mod anim;

const DECODER_ABI: c_int = 0x0210;
const DEMUX_ABI: c_int = 0x0107;
const MODE_BGRA: c_int = 3;
/// Premultiplied BGRA: 0xAARRGGBB on little-endian machines.
const MODE_BGRA_PREMULTIPLIED: c_int = 8;
const STATUS_OK: c_int = 0;
const STATUS_OUT_OF_MEMORY: c_int = 1;
const FF_CANVAS_WIDTH: c_int = 1;
const FF_CANVAS_HEIGHT: c_int = 2;

#[repr(C)]
struct Features {
    width: c_int,
    height: c_int,
    has_alpha: c_int,
    has_animation: c_int,
    format: c_int,
    pad: [u32; 5],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RgbaBuffer {
    rgba: *mut u8,
    stride: c_int,
    size: usize,
}

#[repr(C)]
union Planes {
    rgba: RgbaBuffer,
    // The YUVA variant is the larger one: 4 pointers, 4 ints, 4 sizes.
    _yuva: [u64; 10],
}

#[repr(C)]
struct DecBuffer {
    colorspace: c_int,
    width: c_int,
    height: c_int,
    is_external_memory: c_int,
    u: Planes,
    pad: [u32; 4],
    private_memory: *mut u8,
}

#[repr(C)]
struct Options {
    bypass_filtering: c_int,
    no_fancy_upsampling: c_int,
    use_cropping: c_int,
    crop_left: c_int,
    crop_top: c_int,
    crop_width: c_int,
    crop_height: c_int,
    use_scaling: c_int,
    scaled_width: c_int,
    scaled_height: c_int,
    use_threads: c_int,
    dithering_strength: c_int,
    flip: c_int,
    alpha_dithering_strength: c_int,
    pad: [u32; 5],
}

#[repr(C)]
struct Config {
    input: Features,
    output: DecBuffer,
    options: Options,
}

#[repr(C)]
struct Data {
    bytes: *const u8,
    size: usize,
}

#[repr(C)]
struct Iter {
    frame_num: c_int,
    num_frames: c_int,
    x_offset: c_int,
    y_offset: c_int,
    width: c_int,
    height: c_int,
    duration: c_int,
    dispose_method: c_int,
    complete: c_int,
    fragment: Data,
    has_alpha: c_int,
    blend_method: c_int,
    pad: [u32; 2],
    private_: *mut c_void,
}

// Sizes as reported by the C compiler for libwebp 1.6.
const _: () = assert!(size_of::<Config>() == 240 && size_of::<DecBuffer>() == 120);
const _: () = assert!(size_of::<Iter>() == 80);

#[link(name = "webp")]
unsafe extern "C" {
    fn WebPInitDecoderConfigInternal(config: *mut Config, version: c_int) -> c_int;
    fn WebPGetFeaturesInternal(
        data: *const u8,
        size: usize,
        features: *mut Features,
        version: c_int,
    ) -> c_int;
    fn WebPDecode(data: *const u8, size: usize, config: *mut Config) -> c_int;
}

#[link(name = "webpdemux")]
unsafe extern "C" {
    fn WebPDemuxInternal(
        data: *const Data,
        allow_partial: c_int,
        state: *mut c_int,
        version: c_int,
    ) -> *mut c_void;
    fn WebPDemuxDelete(demux: *mut c_void);
    fn WebPDemuxGetI(demux: *const c_void, feature: c_int) -> u32;
    fn WebPDemuxGetFrame(demux: *const c_void, number: c_int, iter: *mut Iter) -> c_int;
    fn WebPDemuxReleaseIterator(iter: *mut Iter);
}

fn corrupt(why: &str) -> DecodeError {
    DecodeError::Corrupt(Format::Webp, why.into())
}

fn features(data: &[u8]) -> Result<Features, DecodeError> {
    // SAFETY: Features is plain integers; all zeroes is a valid value.
    let mut f: Features = unsafe { std::mem::zeroed() };
    // SAFETY: pointer and length come from a slice, `f` matches the C layout.
    let status = unsafe { WebPGetFeaturesInternal(data.as_ptr(), data.len(), &mut f, DECODER_ABI) };
    if status != STATUS_OK {
        return Err(corrupt("bad header"));
    }
    Ok(f)
}

/// The canvas size, for animations too.
pub(super) fn dimensions(data: &[u8]) -> Result<(u32, u32), DecodeError> {
    let f = features(data)?;
    Ok((f.width as u32, f.height as u32))
}

/// Decodes a still bitstream of `width` x `height` into `dst`, whose rows are
/// `stride` pixels apart.
fn decode_into(
    data: &[u8],
    dst: &mut [u32],
    stride: usize,
    width: u32,
    height: u32,
    has_alpha: bool,
) -> Result<(), DecodeError> {
    assert!(width > 0 && height > 0 && width as usize <= stride);
    assert!((height as usize - 1) * stride + width as usize <= dst.len());
    // SAFETY: Config is integers and raw pointers; all zeroes is valid.
    let mut config: Config = unsafe { std::mem::zeroed() };
    // SAFETY: `config` matches the C layout (size asserted above).
    if unsafe { WebPInitDecoderConfigInternal(&mut config, DECODER_ABI) } == 0 {
        return Err(DecodeError::Unsupported(
            Format::Webp,
            "libwebp version mismatch",
        ));
    }
    config.options.use_threads = 1;
    config.output.colorspace = if has_alpha {
        MODE_BGRA_PREMULTIPLIED
    } else {
        MODE_BGRA
    };
    config.output.is_external_memory = 1;
    config.output.u.rgba = RgbaBuffer {
        rgba: dst.as_mut_ptr().cast(),
        stride: c_int::try_from(stride * 4).map_err(|_| DecodeError::TooLarge)?,
        size: size_of_val(dst),
    };
    // SAFETY: the output buffer is valid for `size` bytes, and libwebp checks
    // that the bitstream's dimensions fit in it at this stride.
    match unsafe { WebPDecode(data.as_ptr(), data.len(), &mut config) } {
        STATUS_OK => {}
        STATUS_OUT_OF_MEMORY => return Err(DecodeError::OutOfMemory),
        _ => return Err(corrupt("truncated or damaged data")),
    }
    if !has_alpha {
        // Damaged files can carry alpha they did not declare.
        for row in dst.chunks_mut(stride).take(height as usize) {
            let row = &mut row[..width as usize];
            row.iter_mut().for_each(|p| *p |= 0xff00_0000);
        }
    }
    Ok(())
}

pub(super) fn decode(data: &[u8]) -> Result<Image, DecodeError> {
    let f = features(data)?;
    if f.has_animation != 0 {
        return decode_first_frame(data);
    }
    let (width, height) = (f.width as u32, f.height as u32);
    let len = pixel_count(Format::Webp, width, height)?;
    let mut pixels = zeroed(len)?;
    let has_alpha = f.has_alpha != 0;
    decode_into(data, &mut pixels, width as usize, width, height, has_alpha)?;
    let opaque = !has_alpha || is_opaque(&pixels);
    Ok(Image {
        width,
        height,
        pixels,
        opaque,
    })
}

/// The first frame of an animation, placed on its otherwise transparent canvas.
fn decode_first_frame(data: &[u8]) -> Result<Image, DecodeError> {
    struct Demux(*mut c_void);
    impl Drop for Demux {
        fn drop(&mut self) {
            // SAFETY: a non-null demuxer, deleted once.
            unsafe { WebPDemuxDelete(self.0) }
        }
    }
    struct Frame(Iter);
    impl Drop for Frame {
        fn drop(&mut self) {
            // SAFETY: filled by WebPDemuxGetFrame, released once.
            unsafe { WebPDemuxReleaseIterator(&mut self.0) }
        }
    }

    let input = Data {
        bytes: data.as_ptr(),
        size: data.len(),
    };
    // SAFETY: `data` outlives the demuxer, which keeps pointers into it.
    let demux = unsafe { WebPDemuxInternal(&input, 0, ptr::null_mut(), DEMUX_ABI) };
    if demux.is_null() {
        return Err(corrupt("bad animation container"));
    }
    let demux = Demux(demux);
    // SAFETY: valid demuxer.
    let (width, height) = unsafe {
        (
            WebPDemuxGetI(demux.0, FF_CANVAS_WIDTH),
            WebPDemuxGetI(demux.0, FF_CANVAS_HEIGHT),
        )
    };
    let len = pixel_count(Format::Webp, width, height)?;

    // SAFETY: Iter is integers and raw pointers; all zeroes is valid.
    let mut iter: Iter = unsafe { std::mem::zeroed() };
    // SAFETY: valid demuxer and iterator.
    if unsafe { WebPDemuxGetFrame(demux.0, 1, &mut iter) } == 0 {
        return Err(corrupt("no frames"));
    }
    let frame = Frame(iter);
    let it = &frame.0;
    if it.fragment.bytes.is_null() {
        return Err(corrupt("empty frame"));
    }
    // SAFETY: the fragment is a part of `data`, as reported by the demuxer.
    let fragment = unsafe { std::slice::from_raw_parts(it.fragment.bytes, it.fragment.size) };
    let f = features(fragment)?;
    let (x, y) = (it.x_offset as u32, it.y_offset as u32);
    let (w, h) = (f.width as u32, f.height as u32);
    if f.has_animation != 0
        || w == 0
        || h == 0
        || x.checked_add(w).is_none_or(|r| r > width)
        || y.checked_add(h).is_none_or(|b| b > height)
    {
        return Err(corrupt("frame outside the canvas"));
    }
    let mut pixels = zeroed(len)?;
    let start = y as usize * width as usize + x as usize;
    decode_into(
        fragment,
        &mut pixels[start..],
        width as usize,
        w,
        h,
        f.has_alpha != 0,
    )?;
    let opaque = is_opaque(&pixels);
    Ok(Image {
        width,
        height,
        pixels,
        opaque,
    })
}
