//! Libraries that are loaded on first use, so that they cost nothing at startup
//! and are optional on the system.

use std::ffi::{CStr, c_void};

/// A loaded library. It is never unloaded.
#[derive(Clone, Copy)]
pub(super) struct Library {
    handle: *mut c_void,
    name: &'static CStr,
}

impl Library {
    pub(super) fn open(name: &'static CStr) -> Result<Self, String> {
        // SAFETY: a NUL-terminated name. Loading runs the library's
        // initialisers; we only name well-known system libraries.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(format!("cannot load {}", name.to_string_lossy()));
        }
        Ok(Self { handle, name })
    }

    /// The address of a symbol of this library or of its dependencies, as a
    /// function pointer or a pointer to a variable.
    ///
    /// # Safety
    /// `T` must match the symbol's C declaration.
    pub(super) unsafe fn symbol<T: Copy>(&self, symbol: &str) -> Result<T, String> {
        const { assert!(size_of::<T>() == size_of::<*mut c_void>()) };
        let missing = || {
            format!(
                "{} has no symbol {}",
                self.name.to_string_lossy(),
                symbol.trim_end_matches('\0')
            )
        };
        let name = CStr::from_bytes_with_nul(symbol.as_bytes()).map_err(|_| missing())?;
        // SAFETY: a live handle and a NUL-terminated name.
        let address = unsafe { libc::dlsym(self.handle, name.as_ptr()) };
        if address.is_null() {
            return Err(missing());
        }
        // SAFETY: `T` has the size of a pointer, and the caller vouches for
        // its type.
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&address) })
    }
}

/// Declares a table of functions and how to resolve it from a `Library`.
macro_rules! functions {
    ($table:ident { $(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?;)* }) => {
        #[allow(non_snake_case)]
        struct $table {
            $($name: unsafe extern "C" fn($($ty),*) $(-> $ret)?,)*
        }

        impl $table {
            /// # Safety
            /// The declarations above must match the library's.
            unsafe fn load(lib: &crate::decode::dl::Library) -> Result<Self, String> {
                Ok(Self {
                    // SAFETY: passed on to the caller.
                    $($name: unsafe { lib.symbol(concat!(stringify!($name), "\0"))? },)*
                })
            }
        }
    };
}

pub(super) use functions;
