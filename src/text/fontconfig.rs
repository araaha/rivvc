//! Looks a font family up with fontconfig, loaded only when asked: it takes a
//! while to read its configuration, and a cached answer usually does.

use std::ffi::{CStr, CString, OsStr, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

const MATCH_PATTERN: c_int = 0;
const RESULT_MATCH: c_int = 0;
const FAMILY: &CStr = c"family";
const FILE: &CStr = c"file";
const INDEX: &CStr = c"index";
const CHARSET: &CStr = c"charset";
const COLOR: &CStr = c"color";
const SCALABLE: &CStr = c"scalable";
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

/// `FcFontSet`.
#[repr(C)]
struct FontSet {
    nfont: c_int,
    sfont: c_int,
    fonts: *mut *mut c_void,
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
    get_bool: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_int) -> c_int,
    get_charset: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void) -> c_int,
    has_char: unsafe extern "C" fn(*const c_void, u32) -> c_int,
    sort: unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        c_int,
        *mut *mut c_void,
        *mut c_int,
    ) -> *mut FontSet,
    set_destroy: unsafe extern "C" fn(*mut FontSet),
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
            get_bool: sym!(c"FcPatternGetBool"),
            get_charset: sym!(c"FcPatternGetCharSet"),
            has_char: sym!(c"FcCharSetHasChar"),
            sort: sym!(c"FcFontSort"),
            set_destroy: sym!(c"FcFontSetDestroy"),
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

/// A font file and the index of a face in it.
pub(super) type FontId = (Arc<Path>, i32);

/// Every installed font in order of preference, for finding the glyphs that
/// the chosen one lacks. Its configuration is private to it, so it can be used
/// while another thread looks a family up.
pub(super) struct Sorted {
    api: Api,
    config: *mut c_void,
    set: *mut FontSet,
}

impl Sorted {
    /// Takes long if fontconfig's own caches are out of date.
    pub fn load() -> Option<Self> {
        let api = Api::load().ok()?;
        // SAFETY: the config and pattern are checked for null and used while
        // live; `Drop` releases what is kept.
        unsafe {
            let config = (api.load)();
            if config.is_null() {
                return None;
            }
            let mut sorted = Self {
                api,
                config,
                set: ptr::null_mut(),
            };
            let api = &sorted.api;
            let pattern = (api.create)();
            if pattern.is_null() {
                return None;
            }
            (api.add_string)(pattern, FAMILY.as_ptr(), c"monospace".as_ptr().cast());
            (api.substitute)(config, pattern, MATCH_PATTERN);
            (api.default_substitute)(pattern);
            let mut result = RESULT_MATCH;
            // Untrimmed: trimming could leave only a colour font, which is
            // skipped below, for characters that a later font also has.
            sorted.set = (api.sort)(config, pattern, 0, ptr::null_mut(), &mut result);
            (api.destroy)(pattern);
            (!sorted.set.is_null()).then_some(sorted)
        }
    }

    /// The most preferred font that has each character. Bitmap-only and colour
    /// fonts are passed over, as they cannot be drawn at the right size.
    pub fn find(&self, chars: &[char]) -> Vec<(char, Option<FontId>)> {
        let mut found: Vec<(char, Option<FontId>)> = chars.iter().map(|&c| (c, None)).collect();
        let mut left = found.len();
        // SAFETY: `set` is a live FontSet holding `nfont` patterns.
        let fonts = unsafe {
            let set = &*self.set;
            match usize::try_from(set.nfont) {
                Ok(n) if !set.fonts.is_null() => std::slice::from_raw_parts(set.fonts, n),
                _ => &[],
            }
        };
        for &font in fonts {
            if left == 0 {
                break;
            }
            let api = &self.api;
            let flag = |name: &CStr, default| {
                let mut value = 0;
                // SAFETY: the pattern lives as long as the set.
                let result = unsafe { (api.get_bool)(font, name.as_ptr(), 0, &mut value) };
                if result == RESULT_MATCH {
                    value != 0
                } else {
                    default
                }
            };
            if flag(COLOR, false) || !flag(SCALABLE, true) {
                continue;
            }
            let mut charset = ptr::null_mut();
            // SAFETY: as above; the charset belongs to the pattern.
            if unsafe { (api.get_charset)(font, CHARSET.as_ptr(), 0, &mut charset) } != RESULT_MATCH
            {
                continue;
            }
            let mut id: Option<FontId> = None;
            for (c, slot) in found.iter_mut().filter(|(_, slot)| slot.is_none()) {
                // SAFETY: the charset is live.
                if unsafe { (api.has_char)(charset, u32::from(*c)) } == 0 {
                    continue;
                }
                if id.is_none() {
                    // SAFETY: the pattern is live.
                    let Some(file) = (unsafe { api.string(font, FILE, 0) }) else {
                        break;
                    };
                    let mut index = 0;
                    // SAFETY: as above.
                    if unsafe { (api.get_integer)(font, INDEX.as_ptr(), 0, &mut index) }
                        != RESULT_MATCH
                    {
                        index = 0;
                    }
                    id = Some((Path::new(OsStr::from_bytes(&file)).into(), index));
                }
                *slot = id.clone();
                left -= 1;
            }
        }
        found
    }
}

impl Drop for Sorted {
    fn drop(&mut self) {
        // SAFETY: each is null or live, and released once.
        unsafe {
            if !self.set.is_null() {
                (self.api.set_destroy)(self.set);
            }
            (self.api.config_destroy)(self.config);
        }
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
