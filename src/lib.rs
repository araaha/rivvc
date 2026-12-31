//! Image pipeline of rivvc: file collection, decoding and rendering.

/// `eprintln!` that does not panic if stderr is gone.
#[macro_export]
macro_rules! errln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod action;
pub mod bar;
pub mod browse;
mod cache;
pub mod config;
pub mod decode;
pub mod files;
pub mod gallery;
pub mod keymap;
pub mod order;
mod par;
pub mod render;
pub mod repeat;
pub mod text;
pub mod thumb;
pub mod toml;
pub mod view;
pub mod watch;
