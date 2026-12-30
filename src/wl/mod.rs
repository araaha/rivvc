//! The parts of the Wayland client protocol rivvc needs, spoken directly over
//! the socket. Opcodes and versions are from the protocol XML files.

pub mod conn;
pub mod shm;
pub mod wire;

/// The display object always has id 1.
pub const DISPLAY: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interface {
    Display,
    Registry,
    Callback,
    Compositor,
    Shm,
    ShmPool,
    Buffer,
    Surface,
    Seat,
    Keyboard,
    Pointer,
    Output,
    WmBase,
    XdgSurface,
    Toplevel,
    DecorationManager,
    ToplevelDecoration,
    Viewporter,
    Viewport,
    FractionalScaleManager,
    FractionalScale,
    CursorShapeManager,
    CursorShapeDevice,
}

impl Interface {
    /// The name in the protocol.
    pub fn name(self) -> &'static str {
        match self {
            Self::Display => "wl_display",
            Self::Registry => "wl_registry",
            Self::Callback => "wl_callback",
            Self::Compositor => "wl_compositor",
            Self::Shm => "wl_shm",
            Self::ShmPool => "wl_shm_pool",
            Self::Buffer => "wl_buffer",
            Self::Surface => "wl_surface",
            Self::Seat => "wl_seat",
            Self::Keyboard => "wl_keyboard",
            Self::Pointer => "wl_pointer",
            Self::Output => "wl_output",
            Self::WmBase => "xdg_wm_base",
            Self::XdgSurface => "xdg_surface",
            Self::Toplevel => "xdg_toplevel",
            Self::DecorationManager => "zxdg_decoration_manager_v1",
            Self::ToplevelDecoration => "zxdg_toplevel_decoration_v1",
            Self::Viewporter => "wp_viewporter",
            Self::Viewport => "wp_viewport",
            Self::FractionalScaleManager => "wp_fractional_scale_manager_v1",
            Self::FractionalScale => "wp_fractional_scale_v1",
            Self::CursorShapeManager => "wp_cursor_shape_manager_v1",
            Self::CursorShapeDevice => "wp_cursor_shape_device_v1",
        }
    }
}

/// Request opcodes.
pub mod request {
    pub const DISPLAY_SYNC: u16 = 0;
    pub const DISPLAY_GET_REGISTRY: u16 = 1;
    pub const REGISTRY_BIND: u16 = 0;
    pub const COMPOSITOR_CREATE_SURFACE: u16 = 0;
    pub const SHM_CREATE_POOL: u16 = 0;
    pub const SHM_POOL_CREATE_BUFFER: u16 = 0;
    pub const SHM_POOL_DESTROY: u16 = 1;
    pub const BUFFER_DESTROY: u16 = 0;
    pub const SURFACE_ATTACH: u16 = 1;
    pub const SURFACE_DAMAGE: u16 = 2;
    pub const SURFACE_FRAME: u16 = 3;
    pub const SURFACE_COMMIT: u16 = 6;
    pub const SURFACE_SET_BUFFER_SCALE: u16 = 8;
    pub const SURFACE_DAMAGE_BUFFER: u16 = 9;
    pub const SEAT_GET_POINTER: u16 = 0;
    pub const SEAT_GET_KEYBOARD: u16 = 1;
    pub const POINTER_RELEASE: u16 = 1;
    pub const KEYBOARD_RELEASE: u16 = 0;
    pub const OUTPUT_RELEASE: u16 = 0;
    pub const WM_BASE_GET_XDG_SURFACE: u16 = 2;
    pub const WM_BASE_PONG: u16 = 3;
    pub const XDG_SURFACE_GET_TOPLEVEL: u16 = 1;
    pub const XDG_SURFACE_ACK_CONFIGURE: u16 = 4;
    pub const TOPLEVEL_SET_TITLE: u16 = 2;
    pub const TOPLEVEL_SET_APP_ID: u16 = 3;
    pub const TOPLEVEL_SET_FULLSCREEN: u16 = 11;
    pub const TOPLEVEL_UNSET_FULLSCREEN: u16 = 12;
    pub const DECORATION_MANAGER_GET_TOPLEVEL_DECORATION: u16 = 1;
    pub const TOPLEVEL_DECORATION_SET_MODE: u16 = 1;
    pub const VIEWPORTER_GET_VIEWPORT: u16 = 1;
    pub const VIEWPORT_SET_DESTINATION: u16 = 2;
    pub const FRACTIONAL_SCALE_MANAGER_GET_FRACTIONAL_SCALE: u16 = 1;
    pub const CURSOR_SHAPE_MANAGER_GET_POINTER: u16 = 1;
    pub const CURSOR_SHAPE_DEVICE_DESTROY: u16 = 0;
    pub const CURSOR_SHAPE_DEVICE_SET_SHAPE: u16 = 1;
}

/// Event opcodes.
pub mod event {
    pub const DISPLAY_ERROR: u16 = 0;
    pub const DISPLAY_DELETE_ID: u16 = 1;
    pub const REGISTRY_GLOBAL: u16 = 0;
    pub const REGISTRY_GLOBAL_REMOVE: u16 = 1;
    pub const CALLBACK_DONE: u16 = 0;
    pub const BUFFER_RELEASE: u16 = 0;
    pub const SURFACE_ENTER: u16 = 0;
    pub const SURFACE_LEAVE: u16 = 1;
    pub const SURFACE_PREFERRED_BUFFER_SCALE: u16 = 2;
    pub const SEAT_CAPABILITIES: u16 = 0;
    pub const KEYBOARD_KEYMAP: u16 = 0;
    pub const KEYBOARD_LEAVE: u16 = 2;
    pub const KEYBOARD_KEY: u16 = 3;
    pub const KEYBOARD_MODIFIERS: u16 = 4;
    pub const KEYBOARD_REPEAT_INFO: u16 = 5;
    pub const POINTER_ENTER: u16 = 0;
    pub const POINTER_LEAVE: u16 = 1;
    pub const POINTER_MOTION: u16 = 2;
    pub const POINTER_BUTTON: u16 = 3;
    pub const POINTER_AXIS: u16 = 4;
    pub const POINTER_FRAME: u16 = 5;
    pub const POINTER_AXIS_STOP: u16 = 7;
    pub const POINTER_AXIS_DISCRETE: u16 = 8;
    pub const POINTER_AXIS_VALUE120: u16 = 9;
    pub const OUTPUT_SCALE: u16 = 3;
    pub const WM_BASE_PING: u16 = 0;
    pub const XDG_SURFACE_CONFIGURE: u16 = 0;
    pub const TOPLEVEL_CONFIGURE: u16 = 0;
    pub const TOPLEVEL_CLOSE: u16 = 1;
    pub const TOPLEVEL_CONFIGURE_BOUNDS: u16 = 2;
    pub const FRACTIONAL_SCALE_PREFERRED_SCALE: u16 = 0;
}
