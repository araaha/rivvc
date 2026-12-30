//! rivvc, a Wayland image viewer.

mod app;
mod input;
mod trace;
mod wl;
mod xkb;

use std::ffi::OsString;
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::thread;

use rivvc::browse;
use rivvc::config::Config;

use crate::app::Error;
use crate::trace::trace;

fn main() -> ExitCode {
    trace::init();
    trace!("main");
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty() {
        rivvc::errln!("usage: rivvc <file|directory>...");
        return ExitCode::from(2);
    }
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::NoImage) => ExitCode::FAILURE,
        Err(e) => {
            rivvc::errln!("rivvc: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<OsString>) -> Result<(), Error> {
    // A small file at most, so read before anything depends on it.
    let (config, warnings) = Config::load();
    for warning in warnings {
        rivvc::errln!("rivvc: {warning}");
    }
    trace!("config loaded");
    let adjacent = config.viewer.adjacent;
    // The image is decoded while we talk to the compositor. The thread's end of
    // the pair closes when it is done, which wakes the event loop.
    let (decoded, done) =
        UnixStream::pair().map_err(|e| Error::Io("cannot create a socket pair", e))?;
    let decoder = thread::Builder::new()
        .name("rivvc-decode".into())
        .spawn(move || {
            let _done = done;
            let opened = browse::open(&args, adjacent);
            trace!("decode done");
            opened
        })
        .map_err(|e| Error::Io("cannot start a thread", e))?;
    let conn = match wl::conn::connect() {
        Ok(conn) => conn,
        Err(e) => return Err(Error::Io("cannot connect to Wayland", e)),
    };
    trace!("wayland connected");
    app::run(conn, config, decoder, decoded)
}
