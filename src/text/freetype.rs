//! The little of FreeType that renders single glyphs.
//!
//! The structs are prefixes of the public records in `freetype/freetype.h`,
//! only ever read through pointers that FreeType hands out. Their offsets were
//! checked against the headers and are asserted below.

// `c_long` is narrower than `i64` on 32-bit targets only.
#![allow(clippy::unnecessary_cast)]

use std::ffi::{CString, c_char, c_int, c_long, c_short, c_uint, c_ushort, c_void};
use std::mem::{offset_of, size_of};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

const FACE_FLAG_KERNING: c_long = 1 << 6;
const LOAD_RENDER: i32 = 1 << 2;
/// `FT_LOAD_TARGET_LIGHT`: hints only vertically.
const LOAD_TARGET_LIGHT: i32 = 1 << 16;
const KERNING_DEFAULT: c_uint = 0;
const PIXEL_MODE_MONO: u8 = 1;
const PIXEL_MODE_GRAY: u8 = 2;
/// Larger glyph bitmaps come from a broken font and are not drawn.
const MAX_GLYPH_SIDE: u32 = 2048;

#[repr(C)]
struct Generic {
    data: *mut c_void,
    finalizer: *mut c_void,
}

#[repr(C)]
struct Vector {
    x: c_long,
    y: c_long,
}

#[repr(C)]
struct BitmapSize {
    height: c_short,
    width: c_short,
    size: c_long,
    x_ppem: c_long,
    y_ppem: c_long,
}

#[repr(C)]
struct FaceRec {
    num_faces: c_long,
    face_index: c_long,
    face_flags: c_long,
    style_flags: c_long,
    num_glyphs: c_long,
    family_name: *const c_char,
    style_name: *const c_char,
    num_fixed_sizes: c_int,
    available_sizes: *const BitmapSize,
    num_charmaps: c_int,
    charmaps: *mut c_void,
    generic: Generic,
    bbox: [c_long; 4],
    units_per_em: c_ushort,
    ascender: c_short,
    descender: c_short,
    height: c_short,
    max_advance_width: c_short,
    max_advance_height: c_short,
    underline_position: c_short,
    underline_thickness: c_short,
    glyph: *const GlyphSlotRec,
    size: *const SizeRec,
}

#[repr(C)]
struct SizeMetrics {
    x_ppem: c_ushort,
    y_ppem: c_ushort,
    x_scale: c_long,
    y_scale: c_long,
    ascender: c_long,
    descender: c_long,
    height: c_long,
    max_advance: c_long,
}

#[repr(C)]
struct SizeRec {
    face: *mut c_void,
    generic: Generic,
    metrics: SizeMetrics,
}

#[repr(C)]
struct Bitmap {
    rows: c_uint,
    width: c_uint,
    pitch: c_int,
    buffer: *const u8,
    num_grays: c_ushort,
    pixel_mode: u8,
    palette_mode: u8,
    palette: *mut c_void,
}

#[repr(C)]
struct GlyphSlotRec {
    library: *mut c_void,
    face: *mut c_void,
    next: *mut c_void,
    glyph_index: c_uint,
    generic: Generic,
    metrics: [c_long; 8],
    linear_hori_advance: c_long,
    linear_vert_advance: c_long,
    advance: Vector,
    format: c_uint,
    bitmap: Bitmap,
    bitmap_left: c_int,
    bitmap_top: c_int,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(offset_of!(FaceRec, face_flags) == 16);
    assert!(offset_of!(FaceRec, num_fixed_sizes) == 56);
    assert!(offset_of!(FaceRec, available_sizes) == 64);
    assert!(offset_of!(FaceRec, glyph) == 152);
    assert!(offset_of!(FaceRec, size) == 160);
    assert!(offset_of!(SizeRec, metrics) == 24);
    assert!(offset_of!(SizeMetrics, ascender) == 24);
    assert!(offset_of!(SizeMetrics, height) == 40);
    assert!(offset_of!(GlyphSlotRec, advance) == 128);
    assert!(offset_of!(GlyphSlotRec, bitmap) == 152);
    assert!(offset_of!(GlyphSlotRec, bitmap_left) == 192);
    assert!(offset_of!(GlyphSlotRec, bitmap_top) == 196);
    assert!(offset_of!(Bitmap, buffer) == 16);
    assert!(offset_of!(Bitmap, pixel_mode) == 26);
    assert!(size_of::<Bitmap>() == 40);
    assert!(size_of::<BitmapSize>() == 32);
};

/// FreeType, loaded when a font is first opened: linking it would slow every
/// start by the time it takes to map it and its dependencies.
pub(super) struct Api {
    init: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
    done: unsafe extern "C" fn(*mut c_void) -> c_int,
    new_face: unsafe extern "C" fn(*mut c_void, *const c_char, c_long, *mut *mut FaceRec) -> c_int,
    done_face: unsafe extern "C" fn(*mut FaceRec) -> c_int,
    set_pixel_sizes: unsafe extern "C" fn(*mut FaceRec, c_uint, c_uint) -> c_int,
    select_size: unsafe extern "C" fn(*mut FaceRec, c_int) -> c_int,
    get_char_index: unsafe extern "C" fn(*mut FaceRec, libc::c_ulong) -> c_uint,
    load_glyph: unsafe extern "C" fn(*mut FaceRec, c_uint, i32) -> c_int,
    get_kerning: unsafe extern "C" fn(*mut FaceRec, c_uint, c_uint, c_uint, *mut Vector) -> c_int,
}

impl Api {
    // Each transmute takes its type from the field it fills.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Result<Self, &'static str> {
        // SAFETY: the name is NUL-terminated. The library stays loaded.
        let lib = unsafe { libc::dlopen(c"libfreetype.so.6".as_ptr(), libc::RTLD_NOW) };
        if lib.is_null() {
            return Err("cannot load libfreetype.so.6");
        }
        macro_rules! sym {
            ($name:literal) => {{
                // SAFETY: `lib` is loaded and the name NUL-terminated.
                let p = unsafe { libc::dlsym(lib, $name.as_ptr()) };
                if p.is_null() {
                    return Err("libfreetype lacks a symbol");
                }
                // SAFETY: the field's type is the C prototype of this symbol.
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        Ok(Self {
            init: sym!(c"FT_Init_FreeType"),
            done: sym!(c"FT_Done_FreeType"),
            new_face: sym!(c"FT_New_Face"),
            done_face: sym!(c"FT_Done_Face"),
            set_pixel_sizes: sym!(c"FT_Set_Pixel_Sizes"),
            select_size: sym!(c"FT_Select_Size"),
            get_char_index: sym!(c"FT_Get_Char_Index"),
            load_glyph: sym!(c"FT_Load_Glyph"),
            get_kerning: sym!(c"FT_Get_Kerning"),
        })
    }

    pub fn get() -> Result<&'static Self, &'static str> {
        static API: OnceLock<Result<Api, &'static str>> = OnceLock::new();
        API.get_or_init(Self::load).as_ref().map_err(|&why| why)
    }
}

/// A rendered glyph. Lengths without a unit are pixels.
pub(super) struct Glyph {
    /// Which face rendered it: 0 for the chosen font, else a fallback.
    pub face: u8,
    pub index: u32,
    /// From the pen position to the left column.
    pub left: i32,
    /// From the baseline up to the top row.
    pub top: i32,
    pub width: usize,
    pub height: usize,
    /// In 1/64 pixel.
    pub advance: i32,
    /// `width * height` coverage values, top row first.
    pub coverage: Vec<u8>,
}

/// Vertical metrics of the current size, in 1/64 pixel.
pub(super) struct SizeInfo {
    pub ascender: i64,
    pub descender: i64,
    pub height: i64,
}

/// One face and the library instance that owns it.
pub(super) struct Face {
    api: &'static Api,
    library: NonNull<c_void>,
    face: NonNull<FaceRec>,
}

// SAFETY: the library instance is used by this face only, and FreeType objects
// are not tied to the thread that created them.
unsafe impl Send for Face {}

impl Face {
    /// The error is FreeType's code.
    pub fn open(api: &'static Api, path: &Path, index: i32) -> Result<Self, i32> {
        // FT_Err_Cannot_Open_Resource
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| 1)?;
        let mut library = ptr::null_mut();
        // SAFETY: `library` is a valid place for the result.
        let error = unsafe { (api.init)(&mut library) };
        let library = NonNull::new(library).filter(|_| error == 0).ok_or(error)?;
        let mut face = ptr::null_mut();
        // SAFETY: the library is live and the path NUL-terminated.
        let error =
            unsafe { (api.new_face)(library.as_ptr(), path.as_ptr(), index.into(), &mut face) };
        match NonNull::new(face).filter(|_| error == 0) {
            Some(face) => Ok(Self { api, library, face }),
            None => {
                // SAFETY: the library is live and nothing else refers to it.
                unsafe { (api.done)(library.as_ptr()) };
                Err(error)
            }
        }
    }

    fn rec(&self) -> &FaceRec {
        // SAFETY: the record lives as long as the face, and FreeType only
        // changes it in calls that take `&mut self` here.
        unsafe { self.face.as_ref() }
    }

    /// Selects the size, or for a bitmap font the closest one it has.
    pub fn set_size(&mut self, px: u32) -> Result<(), i32> {
        let face = self.face.as_ptr();
        // SAFETY: the face is live.
        let error = unsafe { (self.api.set_pixel_sizes)(face, 0, px) };
        if error == 0 {
            return Ok(());
        }
        let rec = self.rec();
        let count = usize::try_from(rec.num_fixed_sizes).unwrap_or(0);
        if count == 0 || rec.available_sizes.is_null() {
            return Err(error);
        }
        // SAFETY: FreeType gives `num_fixed_sizes` entries.
        let sizes = unsafe { std::slice::from_raw_parts(rec.available_sizes, count) };
        let best = (0..count)
            .min_by_key(|&i| i64::from(sizes[i].height).abs_diff(px.into()))
            .unwrap_or(0);
        // SAFETY: the face is live and `best` is in range.
        match unsafe { (self.api.select_size)(face, best as c_int) } {
            0 => Ok(()),
            error => Err(error),
        }
    }

    pub fn size_info(&self) -> Option<SizeInfo> {
        // SAFETY: `size` is null or the face's active size record.
        let size = unsafe { self.rec().size.as_ref() }?;
        Some(SizeInfo {
            ascender: size.metrics.ascender as i64,
            descender: size.metrics.descender as i64,
            height: size.metrics.height as i64,
        })
    }

    /// Whether the font has a glyph for `c`.
    pub fn has(&self, c: char) -> bool {
        // SAFETY: the face is live and any code point is allowed.
        unsafe { (self.api.get_char_index)(self.face.as_ptr(), u32::from(c).into()) != 0 }
    }

    /// Renders `c` at the current size. A character the font lacks gives its
    /// "missing glyph".
    pub fn render(&mut self, c: char) -> Option<Glyph> {
        let face = self.face.as_ptr();
        // SAFETY: the face is live; any code point and glyph index is allowed.
        let index = unsafe { (self.api.get_char_index)(face, u32::from(c).into()) };
        // SAFETY: as above.
        if unsafe { (self.api.load_glyph)(face, index, LOAD_RENDER | LOAD_TARGET_LIGHT) } != 0 {
            return None;
        }
        // SAFETY: `glyph` is null or the face's slot, filled by the load above.
        let slot = unsafe { self.rec().glyph.as_ref() }?;
        // SAFETY: the bitmap describes the slot's buffer until the next load.
        let (width, height, coverage) = unsafe { coverage(&slot.bitmap) };
        Some(Glyph {
            face: 0,
            index,
            left: slot.bitmap_left,
            top: slot.bitmap_top,
            width,
            height,
            advance: (slot.advance.x as i64).clamp(-(1 << 20), 1 << 20) as i32,
            coverage,
        })
    }

    /// The adjustment between two glyph indices, in 1/64 pixel.
    pub fn kerning(&mut self, left: u32, right: u32) -> i32 {
        if self.rec().face_flags & FACE_FLAG_KERNING == 0 {
            return 0;
        }
        let mut delta = Vector { x: 0, y: 0 };
        // SAFETY: the face is live and `delta` a valid place for the result.
        let face = self.face.as_ptr();
        // SAFETY: as above.
        let error =
            unsafe { (self.api.get_kerning)(face, left, right, KERNING_DEFAULT, &mut delta) };
        if error != 0 {
            return 0;
        }
        (delta.x as i64).clamp(-(1 << 20), 1 << 20) as i32
    }
}

impl Drop for Face {
    fn drop(&mut self) {
        // SAFETY: both are live and released once, the face first.
        unsafe {
            (self.api.done_face)(self.face.as_ptr());
            (self.api.done)(self.library.as_ptr());
        }
    }
}

/// Unpacks a gray or monochrome bitmap. Other modes come out empty.
///
/// # Safety
///
/// `buffer` must be null or hold `rows * |pitch|` bytes.
unsafe fn coverage(bitmap: &Bitmap) -> (usize, usize, Vec<u8>) {
    let empty = (0, 0, Vec::new());
    let (width, rows) = (bitmap.width, bitmap.rows);
    let row_bytes = match bitmap.pixel_mode {
        PIXEL_MODE_GRAY => width,
        PIXEL_MODE_MONO => width.div_ceil(8),
        _ => return empty,
    };
    let pitch = bitmap.pitch.unsigned_abs() as usize;
    if bitmap.buffer.is_null()
        || width == 0
        || rows == 0
        || width > MAX_GLYPH_SIDE
        || rows > MAX_GLYPH_SIDE
        || pitch < row_bytes as usize
    {
        return empty;
    }
    let (width, rows) = (width as usize, rows as usize);
    // SAFETY: the caller's promise.
    let data = unsafe { std::slice::from_raw_parts(bitmap.buffer, rows * pitch) };
    let mut out = Vec::with_capacity(width * rows);
    for y in 0..rows {
        // A negative pitch stores the bottom row first.
        let stored = if bitmap.pitch < 0 { rows - 1 - y } else { y };
        let row = &data[stored * pitch..][..row_bytes as usize];
        if bitmap.pixel_mode == PIXEL_MODE_GRAY {
            out.extend_from_slice(row);
        } else {
            out.extend((0..width).map(|x| {
                if row[x / 8] & (0x80 >> (x % 8)) != 0 {
                    255
                } else {
                    0
                }
            }));
        }
    }
    (width, rows, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpack(pixel_mode: u8, width: u32, pitch: i32, data: &[u8]) -> (usize, usize, Vec<u8>) {
        let bitmap = Bitmap {
            rows: data.len() as u32 / pitch.unsigned_abs(),
            width,
            pitch,
            buffer: data.as_ptr(),
            num_grays: 256,
            pixel_mode,
            palette_mode: 0,
            palette: ptr::null_mut(),
        };
        // SAFETY: `rows * |pitch|` is at most `data.len()`.
        unsafe { coverage(&bitmap) }
    }

    #[test]
    fn gray_pitch_of_either_sign() {
        let data = [1, 2, 9, 3, 4, 9];
        assert_eq!(unpack(PIXEL_MODE_GRAY, 2, 3, &data).2, [1, 2, 3, 4]);
        assert_eq!(unpack(PIXEL_MODE_GRAY, 2, -3, &data).2, [3, 4, 1, 2]);
    }

    #[test]
    fn mono_bits() {
        let data = [0b1010_0000, 0b1000_0000, 0, 0];
        let (w, h, out) = unpack(PIXEL_MODE_MONO, 9, 2, &data);
        assert_eq!((w, h), (9, 2));
        assert_eq!(out[..9], [255, 0, 255, 0, 0, 0, 0, 0, 255]);
        assert_eq!(out[9..], [0; 9]);
    }

    #[test]
    fn unsupported_or_short_rows_are_empty() {
        assert!(unpack(7, 1, 4, &[0; 4]).2.is_empty());
        assert!(unpack(PIXEL_MODE_GRAY, 8, 4, &[0; 4]).2.is_empty());
    }
}
