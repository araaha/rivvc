//! The little of libxkbcommon that turns key codes into key symbols.

use std::ffi::{c_char, c_int, c_void};
use std::ptr::NonNull;

const KEYMAP_FORMAT_TEXT_V1: c_int = 1;

/// Bits of the real modifiers, the same in every keymap.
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

    pub fn control(self) -> bool {
        self.effective() & CONTROL != 0
    }

    pub fn alt_or_super(self) -> bool {
        self.effective() & (MOD1 | MOD4) != 0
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
