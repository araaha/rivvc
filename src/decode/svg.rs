//! SVG rendering with librsvg (librsvg/rsvg.h) into a cairo image surface.
//!
//! Documents are loaded from memory without a base URI, which makes librsvg
//! refuse every reference except `data:` URIs: neither local files nor the
//! network are reachable. Its limits on parsing stay enabled.

use std::ffi::{CStr, c_char, c_double, c_int, c_uint, c_void};
use std::ptr;
use std::sync::OnceLock;

use super::dl::{Library, functions};
use super::{DecodeError, Format, Image, MAX_PIXELS, gzip, is_opaque, pixel_count, sniff, zeroed};

/// Largest document, after decompression.
pub(super) const MAX_SVG_SIZE: usize = 64 << 20;
/// Largest side of a cairo image surface.
const MAX_SIDE: u32 = 32767;
/// Largest side of the whole image in `render_region`: cairo's coordinates are
/// 24.8 fixed point.
const MAX_FULL_SIDE: u32 = 1 << 22;
/// For documents that have neither a size nor a viewBox.
const DEFAULT_SIDE: f64 = 512.0;
/// CSS pixels per inch.
const DPI: f64 = 96.0;
const UNIT_PX: c_int = 1;
const FORMAT_ARGB32: c_int = 0;
const STATUS_SUCCESS: c_int = 0;
const STATUS_NO_MEMORY: c_int = 1;

#[repr(C)]
struct GError {
    domain: u32,
    code: c_int,
    message: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Length {
    length: c_double,
    unit: c_int,
}

#[repr(C)]
struct Rectangle {
    x: c_double,
    y: c_double,
    width: c_double,
    height: c_double,
}

const _: () = assert!(size_of::<GError>() == 16 && size_of::<Length>() == 16);
const _: () = assert!(size_of::<Rectangle>() == 32);

// The g_* functions come from GLib, a dependency of librsvg.
functions! {
    Rsvg {
        fn rsvg_handle_new_from_data(data: *const u8, len: usize, error: *mut *mut GError) -> *mut c_void;
        fn rsvg_handle_set_dpi(handle: *mut c_void, dpi: c_double);
        fn rsvg_handle_get_intrinsic_size_in_pixels(
            handle: *mut c_void,
            width: *mut c_double,
            height: *mut c_double,
        ) -> c_int;
        fn rsvg_handle_get_intrinsic_dimensions(
            handle: *mut c_void,
            has_width: *mut c_int,
            width: *mut Length,
            has_height: *mut c_int,
            height: *mut Length,
            has_viewbox: *mut c_int,
            viewbox: *mut Rectangle,
        );
        fn rsvg_handle_render_document(
            handle: *mut c_void,
            cr: *mut c_void,
            viewport: *const Rectangle,
            error: *mut *mut GError,
        ) -> c_int;
        fn g_object_unref(object: *mut c_void);
        fn g_error_free(error: *mut GError);
    }
}

functions! {
    Cairo {
        fn cairo_image_surface_create_for_data(
            data: *mut u8,
            format: c_int,
            width: c_int,
            height: c_int,
            stride: c_int,
        ) -> *mut c_void;
        fn cairo_surface_status(surface: *mut c_void) -> c_int;
        fn cairo_surface_flush(surface: *mut c_void);
        fn cairo_surface_destroy(surface: *mut c_void);
        fn cairo_create(surface: *mut c_void) -> *mut c_void;
        fn cairo_status(cr: *mut c_void) -> c_int;
        fn cairo_destroy(cr: *mut c_void);
    }
}

struct Api {
    rsvg: Rsvg,
    cairo: Cairo,
}

fn load() -> Result<Api, String> {
    let rsvg = Library::open(c"librsvg-2.so.2")?;
    let cairo = Library::open(c"libcairo.so.2")?;
    // SAFETY: both symbols are `const guint` variables.
    let (major, minor) = unsafe {
        (
            *rsvg.symbol::<*const c_uint>("rsvg_major_version\0")?,
            *rsvg.symbol::<*const c_uint>("rsvg_minor_version\0")?,
        )
    };
    if major != 2 || minor < 52 {
        return Err(format!("librsvg {major}.{minor} is older than 2.52"));
    }
    // SAFETY: the declarations above are those of rsvg.h and cairo.h.
    unsafe {
        Ok(Api {
            rsvg: Rsvg::load(&rsvg)?,
            cairo: Cairo::load(&cairo)?,
        })
    }
}

fn api() -> Result<&'static Api, DecodeError> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(load)
        .as_ref()
        .map_err(|why| DecodeError::Unavailable(Format::Svg, why.clone()))
}

fn corrupt(why: &str) -> DecodeError {
    DecodeError::Corrupt(Format::Svg, why.into())
}

/// Takes ownership of an error set by a failed call.
fn take_error(api: &Api, error: *mut GError) -> DecodeError {
    if error.is_null() {
        return corrupt("librsvg failed");
    }
    // SAFETY: a GError we own, with a NUL-terminated message; freed once.
    unsafe {
        let why = if (*error).message.is_null() {
            "librsvg failed".into()
        } else {
            CStr::from_ptr((*error).message)
                .to_string_lossy()
                .into_owned()
        };
        (api.rsvg.g_error_free)(error);
        DecodeError::Corrupt(Format::Svg, why)
    }
}

/// A parsed SVG or SVGZ document that can be rendered at any size.
pub struct SvgDocument {
    api: &'static Api,
    handle: *mut c_void,
    width: f64,
    height: f64,
}

// SAFETY: the handle is owned by this value alone, and librsvg ties it to no
// thread. It is not Sync: rendering mutates internal state.
unsafe impl Send for SvgDocument {}

impl Drop for SvgDocument {
    fn drop(&mut self) {
        // SAFETY: a non-null GObject that we hold the only reference to.
        unsafe { (self.api.rsvg.g_object_unref)(self.handle) }
    }
}

impl SvgDocument {
    pub fn open(data: &[u8]) -> Result<Self, DecodeError> {
        let inflated;
        let data = if data.starts_with(&[0x1f, 0x8b]) {
            let out = gzip::inflate(data, MAX_SVG_SIZE + 1)?;
            if out.data.len() > MAX_SVG_SIZE {
                return Err(DecodeError::TooLarge);
            }
            if !out.complete {
                return Err(corrupt("truncated or damaged gzip stream"));
            }
            inflated = out.data;
            &inflated[..]
        } else {
            data
        };
        if data.len() > MAX_SVG_SIZE {
            return Err(DecodeError::TooLarge);
        }
        if !sniff::is_svg(data) {
            return Err(corrupt("not an SVG document"));
        }
        let api = api()?;
        let mut error = ptr::null_mut();
        // SAFETY: pointer and length come from a slice, which librsvg parses
        // completely before returning.
        let handle =
            unsafe { (api.rsvg.rsvg_handle_new_from_data)(data.as_ptr(), data.len(), &mut error) };
        if handle.is_null() {
            return Err(take_error(api, error));
        }
        let mut document = Self {
            api,
            handle,
            width: DEFAULT_SIDE,
            height: DEFAULT_SIDE,
        };
        // SAFETY: a valid handle.
        unsafe { (api.rsvg.rsvg_handle_set_dpi)(handle, DPI) };
        (document.width, document.height) = document.measure();
        Ok(document)
    }

    fn measure(&self) -> (f64, f64) {
        let valid = |v: f64| v.is_finite() && v > 0.0;
        let (mut w, mut h) = (0.0, 0.0);
        // SAFETY: a valid handle and two out parameters.
        let known = unsafe {
            (self.api.rsvg.rsvg_handle_get_intrinsic_size_in_pixels)(self.handle, &mut w, &mut h)
        };
        if known != 0 && valid(w) && valid(h) {
            return (w, h);
        }
        let zero = Length {
            length: 0.0,
            unit: 0,
        };
        let (mut has_w, mut width, mut has_h, mut height) = (0, zero, 0, zero);
        let mut has_box = 0;
        let mut view = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
        // SAFETY: a valid handle; the out parameters match the C types.
        unsafe {
            (self.api.rsvg.rsvg_handle_get_intrinsic_dimensions)(
                self.handle,
                &mut has_w,
                &mut width,
                &mut has_h,
                &mut height,
                &mut has_box,
                &mut view,
            );
        }
        let pixels =
            |has: c_int, l: Length| (has != 0 && l.unit == UNIT_PX && valid(l.length)).then_some(l);
        let width = pixels(has_w, width).map(|l| l.length);
        let height = pixels(has_h, height).map(|l| l.length);
        if has_box != 0 && valid(view.width) && valid(view.height) {
            let aspect = view.width / view.height;
            return match (width, height) {
                (Some(w), None) => (w, w / aspect),
                (None, Some(h)) => (h * aspect, h),
                _ => (view.width, view.height),
            };
        }
        (
            width.unwrap_or(DEFAULT_SIDE),
            height.unwrap_or(DEFAULT_SIDE),
        )
    }

    /// The size the document asks to be shown at, in pixels; possibly
    /// fractional, and possibly far too large to render.
    pub fn intrinsic_size(&self) -> (f64, f64) {
        (self.width, self.height)
    }

    /// The intrinsic size in whole pixels, scaled down to what can be rendered.
    pub fn default_size(&self) -> (u32, u32) {
        let (w, h) = (self.width, self.height);
        let scale = 1f64
            .min(f64::from(MAX_SIDE) / w.max(h))
            .min((MAX_PIXELS as f64 / w / h).sqrt());
        let side = |v: f64| ((v * scale).round() as u32).clamp(1, MAX_SIDE);
        let (w, mut h) = (side(w), side(h));
        // Rounding up must not take us over the limit.
        h = h.min((MAX_PIXELS / w as usize) as u32);
        (w, h)
    }

    /// Renders the whole document into `width` x `height` pixels, keeping its
    /// aspect ratio (and centred) if that differs.
    pub fn render(&self, width: u32, height: u32) -> Result<Image, DecodeError> {
        self.render_region(width, height, 0, 0, width, height)
    }

    /// Renders the `width` x `height` part at (`x`, `y`) of the document as if
    /// it were `full_width` x `full_height` pixels, without allocating the full
    /// raster. librsvg may still need larger temporary surfaces for groups with
    /// opacity, masks or filters, and fails if it cannot make them.
    pub fn render_region(
        &self,
        full_width: u32,
        full_height: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> Result<Image, DecodeError> {
        if width > MAX_SIDE
            || height > MAX_SIDE
            || full_width > MAX_FULL_SIDE
            || full_height > MAX_FULL_SIDE
        {
            return Err(DecodeError::TooLarge);
        }
        let len = pixel_count(Format::Svg, width, height)?;
        if full_width == 0 || full_height == 0 {
            return Err(corrupt("zero size"));
        }
        let mut pixels = zeroed(len)?;
        self.draw(
            &mut pixels,
            width,
            height,
            &Rectangle {
                x: -f64::from(x),
                y: -f64::from(y),
                width: f64::from(full_width),
                height: f64::from(full_height),
            },
        )?;
        let opaque = is_opaque(&pixels);
        Ok(Image {
            width,
            height,
            pixels,
            opaque,
        })
    }

    fn draw(
        &self,
        pixels: &mut [u32],
        width: u32,
        height: u32,
        viewport: &Rectangle,
    ) -> Result<(), DecodeError> {
        assert_eq!(pixels.len(), width as usize * height as usize);
        let cairo = &self.api.cairo;
        let failed = |status| match status {
            STATUS_NO_MEMORY => DecodeError::OutOfMemory,
            _ => corrupt("cairo cannot draw this document"),
        };

        struct Surface<'a>(&'a Cairo, *mut c_void);
        impl Drop for Surface<'_> {
            fn drop(&mut self) {
                // SAFETY: cairo returns a destroyable object even on failure.
                unsafe { (self.0.cairo_surface_destroy)(self.1) }
            }
        }
        struct Context<'a>(&'a Cairo, *mut c_void);
        impl Drop for Context<'_> {
            fn drop(&mut self) {
                // SAFETY: as for the surface.
                unsafe { (self.0.cairo_destroy)(self.1) }
            }
        }

        // SAFETY: the buffer holds `height` rows of `width` ARGB32 pixels and
        // outlives the surface. MAX_SIDE keeps the stride within c_int.
        let surface = Surface(cairo, unsafe {
            (cairo.cairo_image_surface_create_for_data)(
                pixels.as_mut_ptr().cast(),
                FORMAT_ARGB32,
                width as c_int,
                height as c_int,
                width as c_int * 4,
            )
        });
        // SAFETY: a surface object.
        let status = unsafe { (cairo.cairo_surface_status)(surface.1) };
        if status != STATUS_SUCCESS {
            return Err(failed(status));
        }
        // SAFETY: a valid surface.
        let context = Context(cairo, unsafe { (cairo.cairo_create)(surface.1) });
        let mut error = ptr::null_mut();
        // SAFETY: valid handle, context and viewport.
        let ok = unsafe {
            (self.api.rsvg.rsvg_handle_render_document)(
                self.handle,
                context.1,
                viewport,
                &mut error,
            )
        };
        if ok == 0 {
            return Err(take_error(self.api, error));
        }
        // SAFETY: valid context and surface.
        let status = unsafe {
            (cairo.cairo_surface_flush)(surface.1);
            (cairo.cairo_status)(context.1)
        };
        if status != STATUS_SUCCESS {
            return Err(failed(status));
        }
        Ok(())
    }
}

pub(super) fn decode(data: &[u8]) -> Result<Image, DecodeError> {
    let document = SvgDocument::open(data)?;
    let (width, height) = document.default_size();
    document.render(width, height)
}
