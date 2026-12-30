//! The Unix socket to the compositor, including file descriptor passing.

use std::collections::VecDeque;
use std::env;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use super::wire::{self, Header, Malformed, Message};

/// libwayland never puts more than this in one `sendmsg`.
const MAX_FDS: usize = 28;
/// Room for the control message carrying `MAX_FDS`, aligned for `cmsghdr`.
type Control = [u64; 20];

pub struct Event {
    pub header: Header,
    /// The arguments.
    pub body: Vec<u8>,
    pub fd: Option<OwnedFd>,
}

pub struct Conn {
    sock: UnixStream,
    out: Vec<u8>,
    out_fds: Vec<OwnedFd>,
    input: Vec<u8>,
    /// Bytes of `input` already handed out.
    consumed: usize,
    input_fds: VecDeque<OwnedFd>,
}

/// Connects as described by `WAYLAND_SOCKET`, or `WAYLAND_DISPLAY` and
/// `XDG_RUNTIME_DIR`.
pub fn connect() -> io::Result<Conn> {
    if let Some(value) = env::var_os("WAYLAND_SOCKET") {
        let fd: RawFd = value
            .to_str()
            .and_then(|v| v.parse().ok())
            .filter(|&fd| fd > 2)
            .ok_or_else(|| io::Error::other("invalid WAYLAND_SOCKET"))?;
        // SAFETY: only changes a flag, and fails if the fd is not open.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the variable hands the ownership of this fd to us.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        return Ok(Conn::new(UnixStream::from(fd)));
    }
    let name = env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
    let mut path = PathBuf::from(name);
    if path.is_relative() {
        let dir = env::var_os("XDG_RUNTIME_DIR")
            .ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR is not set"))?;
        path = PathBuf::from(dir).join(path);
    }
    UnixStream::connect(&path)
        .map(Conn::new)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

impl Conn {
    pub fn new(sock: UnixStream) -> Self {
        Self {
            sock,
            out: Vec::new(),
            out_fds: Vec::new(),
            input: Vec::new(),
            consumed: 0,
            input_fds: VecDeque::new(),
        }
    }

    pub fn fd(&self) -> RawFd {
        self.sock.as_raw_fd()
    }

    /// Queues a request; nothing is sent before `flush`.
    pub fn request(&mut self, object: u32, opcode: u16) -> Message<'_> {
        Message::new(&mut self.out, object, opcode)
    }

    /// Queues a descriptor to go with the queued requests.
    pub fn send_fd(&mut self, fd: BorrowedFd<'_>) -> io::Result<()> {
        self.out_fds.push(fd.try_clone_to_owned()?);
        Ok(())
    }

    /// Writes everything queued, blocking if the socket is full.
    pub fn flush(&mut self) -> io::Result<()> {
        let mut sent = 0;
        while sent < self.out.len() {
            let fds = self.out_fds.len().min(MAX_FDS);
            let n = send(&self.sock, &self.out[sent..], &self.out_fds[..fds])?;
            sent += n;
            // They went with the first byte.
            self.out_fds.drain(..fds);
        }
        self.out.clear();
        Ok(())
    }

    /// Reads all that is available without blocking. Returns false at the end
    /// of the stream.
    pub fn fill(&mut self) -> io::Result<bool> {
        self.input.drain(..self.consumed);
        self.consumed = 0;
        // Bounds the memory a flooding compositor can make us use at once.
        while self.input.len() < 1 << 20 {
            let mut chunk = [0u8; 4096];
            match recv(&self.sock, &mut chunk, &mut self.input_fds) {
                Ok(0) => return Ok(false),
                Ok(n) => self.input.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(false),
                Err(e) => return Err(e),
            }
            if self.input_fds.len() > MAX_FDS * 2 {
                return Err(io::Error::other("too many file descriptors received"));
            }
        }
        Ok(true)
    }

    /// The next complete event. `takes_fd` says whether an event carries a
    /// descriptor; such an event is held back until the descriptor is here.
    pub fn next_event(
        &mut self,
        takes_fd: impl FnOnce(&Header) -> bool,
    ) -> Result<Option<Event>, Malformed> {
        let data = &self.input[self.consumed..];
        let Some(header) = wire::header(data)? else {
            return Ok(None);
        };
        let Some(body) = data.get(wire::HEADER_LEN..header.size) else {
            return Ok(None);
        };
        let fd = if takes_fd(&header) {
            if self.input_fds.is_empty() {
                return Ok(None);
            }
            self.input_fds.pop_front()
        } else {
            None
        };
        let body = body.to_vec();
        self.consumed += header.size;
        Ok(Some(Event { header, body, fd }))
    }
}

/// One `sendmsg`; `fds` must not exceed `MAX_FDS`.
fn send(sock: &UnixStream, data: &[u8], fds: &[OwnedFd]) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    let mut control: Control = [0; 20];
    // SAFETY: all-zero is a valid msghdr.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        let bytes = (fds.len() * size_of::<RawFd>()) as u32;
        msg.msg_control = control.as_mut_ptr().cast();
        // SAFETY: CMSG_SPACE only computes a size.
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(bytes) } as _;
        assert!(msg.msg_controllen as usize <= size_of::<Control>());
        // SAFETY: the control buffer is aligned and holds `msg_controllen`
        // bytes, enough for the header and all the descriptors.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(bytes) as _;
            let out = libc::CMSG_DATA(cmsg).cast::<RawFd>();
            for (i, fd) in fds.iter().enumerate() {
                out.add(i).write_unaligned(fd.as_raw_fd());
            }
        }
    }
    loop {
        // SAFETY: `msg` points to live buffers, which sendmsg only reads.
        let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// One non-blocking `recvmsg`; received descriptors are appended to `fds`.
fn recv(sock: &UnixStream, data: &mut [u8], fds: &mut VecDeque<OwnedFd>) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    let mut control: Control = [0; 20];
    // SAFETY: all-zero is a valid msghdr.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of::<Control>() as _;
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    let n = loop {
        // SAFETY: `msg` points to live, writable buffers of the given sizes.
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, flags) };
        if n >= 0 {
            break n as usize;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    // SAFETY: the kernel filled in the control buffer and `msg_controllen`, so
    // the CMSG macros stay inside it. Each SCM_RIGHTS descriptor is new and
    // ours to own.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let first = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..len / size_of::<RawFd>() {
                    fds.push_back(OwnedFd::from_raw_fd(first.add(i).read_unaligned()));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::other("file descriptors were lost in transit"));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::AsFd;

    fn pair() -> (Conn, Conn) {
        let (a, b) = UnixStream::pair().unwrap();
        (Conn::new(a), Conn::new(b))
    }

    #[test]
    fn passes_descriptors() {
        let (mut a, mut b) = pair();
        let (mut read, write) = UnixStream::pair().unwrap();
        a.request(5, 0).uint(1);
        a.send_fd(write.as_fd()).unwrap();
        a.flush().unwrap();
        drop(write);
        assert!(b.fill().unwrap());
        let event = b.next_event(|h| h.object == 5).unwrap().unwrap();
        assert_eq!(
            (event.header.object, &event.body[..]),
            (5, &1u32.to_ne_bytes()[..])
        );
        let mut file = File::from(event.fd.unwrap());
        file.write_all(b"ok").unwrap();
        drop(file);
        let mut got = Vec::new();
        read.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"ok");
    }

    #[test]
    fn waits_for_partial_messages_and_late_descriptors() {
        let (a, mut b) = pair();
        let mut bytes = Vec::new();
        Message::new(&mut bytes, 2, 3).string("keymap");
        for (i, byte) in bytes.iter().enumerate() {
            assert!(b.fill().unwrap());
            assert!(b.next_event(|_| true).unwrap().is_none(), "byte {i}");
            send(&a.sock, std::slice::from_ref(byte), &[]).unwrap();
        }
        // Complete, but the descriptor is still missing.
        assert!(b.fill().unwrap());
        assert!(b.next_event(|_| true).unwrap().is_none());
        let fd = a.sock.as_fd().try_clone_to_owned().unwrap();
        send(&a.sock, &[0], std::slice::from_ref(&fd)).unwrap();
        assert!(b.fill().unwrap());
        assert!(b.next_event(|_| true).unwrap().unwrap().fd.is_some());
        // A truncated message followed by the end of the stream.
        // A test forking meanwhile may hold a copy of the socket for a moment.
        a.sock.shutdown(std::net::Shutdown::Both).unwrap();
        drop((a, fd));
        assert!(!b.fill().unwrap());
        assert!(b.next_event(|_| false).unwrap().is_none());
    }
}
