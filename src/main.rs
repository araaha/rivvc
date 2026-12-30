//! rivvc, a Wayland image viewer.

mod app;
mod trace;
mod wl;
mod xkb;

use std::ffi::OsString;
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::thread;

use rivvc::{decode, files};

use crate::app::{Error, Picture};
use crate::trace::trace;

fn main() -> ExitCode {
    trace::init();
    trace!("main");
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: rivvc <file|directory>...");
        return ExitCode::from(2);
    }
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::NoImage) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("rivvc: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<OsString>) -> Result<(), Error> {
    // The image is decoded while we talk to the compositor. The thread's end of
    // the pair closes when it is done, which wakes the event loop.
    let (decoded, done) =
        UnixStream::pair().map_err(|e| Error::Io("cannot create a socket pair", e))?;
    let decoder = thread::Builder::new()
        .name("rivvc-decode".into())
        .spawn(move || {
            let _done = done;
            let picture = first_image(&args);
            trace!("decode done");
            picture
        })
        .map_err(|e| Error::Io("cannot start a thread", e))?;
    let conn = match wl::conn::connect() {
        Ok(conn) => conn,
        Err(e) => return Err(Error::Io("cannot connect to Wayland", e)),
    };
    trace!("wayland connected");
    app::run(conn, decoder, decoded)
}

/// The first of the files that decodes; the others are reported.
fn first_image(args: &[OsString]) -> Option<Picture> {
    let (paths, errors) = files::collect(args);
    for e in errors {
        eprintln!("rivvc: {e}");
    }
    for path in &paths {
        match decode::decode_file(path) {
            Ok(image) => {
                let name = path.file_name().unwrap_or(path.as_os_str());
                // Keeps the title within a protocol message and free of NULs.
                let name: String = name.to_string_lossy().chars().take(200).collect();
                return Some(Picture {
                    title: format!("{name} - rivvc"),
                    image,
                });
            }
            Err(e) => eprintln!("rivvc: {}: {e}", path.display()),
        }
    }
    eprintln!("rivvc: no image could be decoded");
    None
}
