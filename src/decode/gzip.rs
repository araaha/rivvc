//! Bounded gzip decompression with the system zlib (zlib.h), for SVGZ.

use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr;
use std::sync::OnceLock;

use super::DecodeError;
use super::Format;
use super::dl::{Library, functions};

const OK: c_int = 0;
const STREAM_END: c_int = 1;
const MEM_ERROR: c_int = -4;
const NO_FLUSH: c_int = 0;
/// MAX_WBITS, plus 16 to expect a gzip header.
const GZIP_WINDOW: c_int = 15 + 16;

#[repr(C)]
struct Stream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: *const c_void,
    zfree: *const c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

const _: () = assert!(size_of::<Stream>() == 112);

functions! {
    Zlib {
        fn zlibVersion() -> *const c_char;
        fn inflateInit2_(s: *mut Stream, bits: c_int, version: *const c_char, size: c_int) -> c_int;
        fn inflate(s: *mut Stream, flush: c_int) -> c_int;
        fn inflateEnd(s: *mut Stream) -> c_int;
    }
}

fn zlib() -> Result<&'static Zlib, DecodeError> {
    static ZLIB: OnceLock<Result<Zlib, String>> = OnceLock::new();
    ZLIB.get_or_init(|| {
        let lib = Library::open(c"libz.so.1")?;
        // SAFETY: the declarations above are those of zlib.h.
        let zlib = unsafe { Zlib::load(&lib)? };
        // SAFETY: returns a static NUL-terminated string.
        if unsafe { *(zlib.zlibVersion)() } != b'1' as c_char {
            return Err("zlib is not version 1".into());
        }
        Ok(zlib)
    })
    .as_ref()
    .map_err(|why| DecodeError::Unavailable(Format::Svg, why.clone()))
}

pub(super) struct Inflated {
    pub(super) data: Vec<u8>,
    /// The stream ended properly within the limit.
    pub(super) complete: bool,
}

/// Inflates the first member of a gzip file, up to `limit` bytes of output. A
/// truncated or damaged stream yields what preceded the problem.
pub(super) fn inflate(input: &[u8], limit: usize) -> Result<Inflated, DecodeError> {
    const STEP: usize = 64 << 10;
    let zlib = zlib()?;
    let avail_in = c_uint::try_from(input.len()).map_err(|_| DecodeError::TooLarge)?;
    // SAFETY: integers and pointers, all of which zlib allows to start as zero.
    let mut stream: Stream = unsafe { std::mem::zeroed() };
    stream.next_in = input.as_ptr();
    stream.avail_in = avail_in;
    // SAFETY: the stream matches the C layout, as its size tells zlib.
    let status = unsafe {
        (zlib.inflateInit2_)(
            &mut stream,
            GZIP_WINDOW,
            (zlib.zlibVersion)(),
            size_of::<Stream>() as c_int,
        )
    };
    if status != OK {
        return Err(DecodeError::OutOfMemory);
    }

    struct End<'a>(&'a Zlib, &'a mut Stream);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            // SAFETY: an initialised stream, ended once.
            unsafe { (self.0.inflateEnd)(self.1) };
        }
    }
    let end = End(zlib, &mut stream);

    let mut data = Vec::new();
    let complete = loop {
        let used = data.len();
        let room = STEP.min(limit - used);
        if room == 0 {
            break false;
        }
        data.try_reserve(room)
            .map_err(|_| DecodeError::OutOfMemory)?;
        data.resize(used + room, 0);
        end.1.next_out = data[used..].as_mut_ptr();
        end.1.avail_out = room as c_uint;
        // SAFETY: the input outlives the stream, and the output has room for
        // `avail_out` bytes.
        let status = unsafe { (zlib.inflate)(end.1, NO_FLUSH) };
        data.truncate(used + room - end.1.avail_out as usize);
        match status {
            STREAM_END => break true,
            MEM_ERROR => return Err(DecodeError::OutOfMemory),
            // Output space left over means that the input has run out.
            OK if end.1.avail_out == 0 => {}
            _ => break false,
        }
    };
    end.1.next_in = ptr::null();
    Ok(Inflated { data, complete })
}
