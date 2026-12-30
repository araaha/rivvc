//! The little of libxkbcommon that turns key codes into key symbols.

use std::ffi::{c_char, c_int, c_void};
use std::ptr::NonNull;

use rivvc::keymap::{KeyInput, Mods};

const KEYMAP_FORMAT_TEXT_V1: c_int = 1;

/// Bits of the real modifiers, the same in every keymap.
const SHIFT: u32 = 1;
const LOCK: u32 = 1 << 1;
const CONTROL: u32 = 1 << 2;
const MOD1: u32 = 1 << 3;
const MOD4: u32 = 1 << 6;

#[link(name = "xkbcommon")]
unsafe extern "C" {
    fn xkb_context_new(flags: c_int) -> *mut c_void;
    fn xkb_context_unref(context: *mut c_void);
    fn xkb_keymap_new_from_buffer(
        context: *mut c_void,
        buffer: *const c_char,
        length: usize,
        format: c_int,
        flags: c_int,
    ) -> *mut c_void;
    fn xkb_keymap_unref(keymap: *mut c_void);
    fn xkb_state_new(keymap: *mut c_void) -> *mut c_void;
    fn xkb_state_unref(state: *mut c_void);
    fn xkb_state_update_mask(
        state: *mut c_void,
        depressed_mods: u32,
        latched_mods: u32,
        locked_mods: u32,
        depressed_layout: u32,
        latched_layout: u32,
        locked_layout: u32,
    ) -> c_int;
    fn xkb_state_key_get_one_sym(state: *mut c_void, key: u32) -> u32;
    fn xkb_state_key_get_utf32(state: *mut c_void, key: u32) -> u32;
    fn xkb_state_get_keymap(state: *mut c_void) -> *mut c_void;
    fn xkb_keymap_num_layouts_for_key(keymap: *mut c_void, key: u32) -> u32;
    fn xkb_state_key_get_level(state: *mut c_void, key: u32, layout: u32) -> u32;
    fn xkb_keymap_key_get_syms_by_level(
        keymap: *mut c_void,
        key: u32,
        layout: u32,
        level: u32,
        syms: *mut *const u32,
    ) -> c_int;
}

/// The arguments of `wl_keyboard.modifiers`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

impl Modifiers {
    fn effective(self) -> u32 {
        self.depressed | self.latched | self.locked
    }

    pub fn mods(self) -> Mods {
        let held = |bit| self.effective() & bit != 0;
        Mods {
            ctrl: held(CONTROL),
            alt: held(MOD1),
            shift: held(SHIFT),
            super_: held(MOD4),
        }
    }
}

/// A compiled keymap and its modifier state.
pub struct Keyboard {
    state: NonNull<c_void>,
}

impl Keyboard {
    /// `text` is an XKB keymap, possibly NUL-terminated.
    pub fn new(text: &[u8]) -> Option<Self> {
        let len = text.iter().position(|&b| b == 0).unwrap_or(text.len());
        // SAFETY: the buffer is valid for `len` bytes, null results are
        // checked, and each object holds its own reference to its parent, so
        // ours can be dropped at once. All unref functions accept null.
        unsafe {
            let context = xkb_context_new(0);
            if context.is_null() {
                return None;
            }
            let keymap = xkb_keymap_new_from_buffer(
                context,
                text.as_ptr().cast(),
                len,
                KEYMAP_FORMAT_TEXT_V1,
                0,
            );
            xkb_context_unref(context);
            if keymap.is_null() {
                return None;
            }
            let state = xkb_state_new(keymap);
            xkb_keymap_unref(keymap);
            NonNull::new(state).map(|state| Self { state })
        }
    }

    /// Caps Lock is left out: bindings tell `q` from `Q` by Shift alone.
    pub fn update(&mut self, m: Modifiers) {
        // SAFETY: `state` is live.
        unsafe {
            xkb_state_update_mask(
                self.state.as_ptr(),
                m.depressed & !LOCK,
                m.latched & !LOCK,
                m.locked & !LOCK,
                0,
                0,
                m.group,
            );
        }
    }

    /// The press of an evdev key code, as the key bindings want it. In a
    /// non-Latin layout, a key that has an ASCII symbol in another layout
    /// counts as that one.
    pub fn input(&self, key: u32, mods: Modifiers) -> KeyInput {
        let mut sym = self.sym(key);
        let mut text = None;
        // Function and modifier keys are at 0xfd00 to 0xffff.
        let latin = if sym >= 0x100 && !(0xfd00..=0xffff).contains(&sym) {
            self.ascii_sym(key)
        } else {
            None
        };
        match latin {
            Some(latin) => sym = latin,
            // SAFETY: `state` is live.
            None => {
                let c =
                    unsafe { xkb_state_key_get_utf32(self.state.as_ptr(), key.saturating_add(8)) };
                text = char::from_u32(c).filter(|&c| c != '\0');
            }
        }
        KeyInput {
            sym,
            text,
            mods: mods.mods(),
        }
    }

    /// The first ASCII symbol any layout has on this key at the current level.
    fn ascii_sym(&self, key: u32) -> Option<u32> {
        let key = key.saturating_add(8);
        // SAFETY: `state` is live and owns its keymap; the symbols returned are
        // the keymap's, and `count` of them are valid.
        unsafe {
            let state = self.state.as_ptr();
            let keymap = xkb_state_get_keymap(state);
            (0..xkb_keymap_num_layouts_for_key(keymap, key)).find_map(|layout| {
                let level = xkb_state_key_get_level(state, key, layout);
                let mut syms = std::ptr::null();
                let count = xkb_keymap_key_get_syms_by_level(keymap, key, layout, level, &mut syms);
                (count == 1 && !syms.is_null())
                    .then(|| *syms)
                    .filter(|s| (0x21..=0x7e).contains(s))
            })
        }
    }

    /// The key symbol for an evdev key code, or 0.
    pub fn sym(&self, key: u32) -> u32 {
        // XKB key codes are evdev codes plus 8.
        // SAFETY: `state` is live; unknown key codes give no symbol.
        unsafe { xkb_state_key_get_one_sym(self.state.as_ptr(), key.saturating_add(8)) }
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        // SAFETY: the reference taken by `xkb_state_new`.
        unsafe { xkb_state_unref(self.state.as_ptr()) };
    }
}
