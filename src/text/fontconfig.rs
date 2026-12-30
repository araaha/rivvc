//! Looks a font family up with fontconfig, loaded only when asked: it takes a
//! while to read its configuration, and a cached answer usually does.

use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

const MATCH_PATTERN: c_int = 0;
const RESULT_MATCH: c_int = 0;
const FAMILY: &CStr = c"family";
const FILE: &CStr = c"file";
const INDEX: &CStr = c"index";
/// Names that are aliases, so the matched family never equals them.
const GENERIC: [&str; 4] = ["monospace", "sans-serif", "sans", "serif"];

pub(super) fn is_generic(family: &str) -> bool {
    GENERIC.iter().any(|g| g.eq_ignore_ascii_case(family))
}

pub(super) struct Match {
    pub path: PathBuf,
    pub index: i32,
    /// The requested family was not found and this is "monospace".
    pub fallback: bool,
}

struct Api {
    load: unsafe extern "C" fn() -> *mut c_void,
    config_destroy: unsafe extern "C" fn(*mut c_void),
    create: unsafe extern "C" fn() -> *mut c_void,
    destroy: unsafe extern "C" fn(*mut c_void),
    add_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const u8) -> c_int,
    substitute: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
    default_substitute: unsafe extern "C" fn(*mut c_void),
    font_match: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_int) -> *mut c_void,
    get_string: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *const u8) -> c_int,
    get_integer: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_int) -> c_int,
}

impl Api {
    // Each transmute takes its type from the field it fills.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Result<Self, &'static str> {
        // SAFETY: the name is NUL-terminated. The library stays loaded, as
        // unloading fontconfig is not safe.
        let lib = unsafe { libc::dlopen(c"libfontconfig.so.1".as_ptr(), libc::RTLD_NOW) };
        if lib.is_null() {
            return Err("cannot load libfontconfig.so.1");
        }
        macro_rules! sym {
            ($name:literal) => {{
                // SAFETY: `lib` is loaded and the name NUL-terminated.
                let p = unsafe { libc::dlsym(lib, $name.as_ptr()) };
                if p.is_null() {
                    return Err("libfontconfig lacks a symbol");
                }
                // SAFETY: the field's type is the C prototype of this symbol.
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        Ok(Self {
            load: sym!(c"FcInitLoadConfigAndFonts"),
            config_destroy: sym!(c"FcConfigDestroy"),
            create: sym!(c"FcPatternCreate"),
            destroy: sym!(c"FcPatternDestroy"),
            add_string: sym!(c"FcPatternAddString"),
            substitute: sym!(c"FcConfigSubstitute"),
            default_substitute: sym!(c"FcDefaultSubstitute"),
            font_match: sym!(c"FcFontMatch"),
            get_string: sym!(c"FcPatternGetString"),
            get_integer: sym!(c"FcPatternGetInteger"),
        })
    }

    /// The `n`th string value of a property, copied.
    ///
    /// # Safety
    ///
    /// `pattern` must be live.
    unsafe fn string(&self, pattern: *mut c_void, name: &CStr, n: c_int) -> Option<Vec<u8>> {
        let mut value = ptr::null();
        // SAFETY: the caller's promise; a matched value is NUL-terminated and
        // lives as long as the pattern.
        unsafe {
            if (self.get_string)(pattern, name.as_ptr(), n, &mut value) != RESULT_MATCH
                || value.is_null()
            {
                return None;
            }
            Some(CStr::from_ptr(value.cast()).to_bytes().to_vec())
        }
    }

    /// The best font for `family`, and whether it really is of that family.
    ///
    /// # Safety
    ///
    /// `config` must be live.
    unsafe fn best(&self, config: *mut c_void, family: &str) -> Option<(PathBuf, i32, bool)> {
        let name = CString::new(family).ok()?;
        // SAFETY: the patterns are checked for null, used while live and
        // destroyed once; the strings are NUL-terminated.
        unsafe {
            let pattern = (self.create)();
            if pattern.is_null() {
                return None;
            }
            (self.add_string)(pattern, FAMILY.as_ptr(), name.as_ptr().cast());
            (self.substitute)(config, pattern, MATCH_PATTERN);
            (self.default_substitute)(pattern);
            let mut result = RESULT_MATCH;
            let found = (self.font_match)(config, pattern, &mut result);
            (self.destroy)(pattern);
            if found.is_null() {
                return None;
            }
            let file = self.string(found, FILE, 0);
            let mut index = 0;
            if (self.get_integer)(found, INDEX.as_ptr(), 0, &mut index) != RESULT_MATCH {
                index = 0;
            }
            let exact = (0..)
                .map_while(|n| self.string(found, FAMILY, n))
                .any(|got| same_family(&got, family));
            (self.destroy)(found);
            file.map(|f| (PathBuf::from(OsStr::from_bytes(&f)), index, exact))
        }
    }
}

/// Fontconfig ignores case and blanks in family names.
fn same_family(got: &[u8], wanted: &str) -> bool {
    let fold = |b: &u8| (*b != b' ').then(|| b.to_ascii_lowercase());
    got.iter()
        .filter_map(fold)
        .eq(wanted.as_bytes().iter().filter_map(fold))
}

pub(super) fn find(family: &str) -> Result<Match, &'static str> {
    let api = Api::load()?;
    // SAFETY: the config is checked for null, used while live and destroyed.
    unsafe {
        let config = (api.load)();
        if config.is_null() {
            return Err("fontconfig cannot load its configuration");
        }
        let generic = is_generic(family);
        let found = match api.best(config, family) {
            Some((path, index, exact)) if exact || generic => Some((path, index, false)),
            _ => api
                .best(config, "monospace")
                .map(|(path, index, _)| (path, index, true)),
        };
        (api.config_destroy)(config);
        found
            .map(|(path, index, fallback)| Match {
                path,
                index,
                fallback,
            })
            .ok_or("fontconfig found no font")
    }
}

#[cfg(test)]
mod tests {
    use super::same_family;

    #[test]
    fn family_names() {
        assert!(same_family(b"MesloLGS NF", "meslolgs nf"));
        assert!(same_family(b"DejaVu Sans Mono", "DejaVuSansMono"));
        assert!(!same_family(b"Noto Sans Mono", "Noto Sans"));
    }
}
