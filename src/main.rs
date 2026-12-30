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
    let (args, gallery) = parse(std::env::args_os().skip(1));
    if args.is_empty() {
        rivvc::errln!("usage: rivvc [-g|--gallery] [--] <file|directory>...");
        return ExitCode::from(2);
    }
    match run(args, gallery) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::NoImage) => ExitCode::FAILURE,
        Err(e) => {
            rivvc::errln!("rivvc: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Splits the files from the flags; after `--` there are only files. Returns
/// whether the gallery was asked for.
fn parse(args: impl Iterator<Item = OsString>) -> (Vec<OsString>, bool) {
    let (mut files, mut gallery, mut literal) = (Vec::new(), false, false);
    for arg in args {
        match arg.to_str() {
            Some("-g" | "--gallery") if !literal => gallery = true,
            Some("--") if !literal => literal = true,
            _ => files.push(arg),
        }
    }
    (files, gallery)
}

fn run(args: Vec<OsString>, gallery: bool) -> Result<(), Error> {
    // A small file at most, so read before anything depends on it.
    let (mut config, warnings) = Config::load();
    for warning in warnings {
        rivvc::errln!("rivvc: {warning}");
    }
    trace!("config loaded");
    config.gallery.start |= gallery;
    let (adjacent, load) = (config.viewer.adjacent, !config.gallery.start);
    // The image is decoded while we talk to the compositor. The thread's end of
    // the pair closes when it is done, which wakes the event loop.
    let (decoded, done) =
        UnixStream::pair().map_err(|e| Error::Io("cannot create a socket pair", e))?;
    let decoder = thread::Builder::new()
        .name("rivvc-decode".into())
        .spawn(move || {
            let _done = done;
            let opened = browse::open(&args, adjacent, load);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_end_at_a_double_dash() {
        let split = |args: &[&str]| parse(args.iter().map(OsString::from));
        assert_eq!(split(&["a", "-g"]), (vec!["a".into()], true));
        assert_eq!(
            split(&["--", "-g", "--"]),
            (vec!["-g".into(), "--".into()], false)
        );
        assert_eq!(split(&["--gallery"]), (Vec::new(), true));
    }
}
