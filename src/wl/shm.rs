//! Memory mappings: the buffers shared with the compositor and its keymap.

use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;

pub struct Mapping {
    ptr: NonNull<c_void>,
    len: usize,
}

impl Mapping {
    fn new(fd: &OwnedFd, len: usize, prot: i32, flags: i32) -> io::Result<Self> {
        // SAFETY: a new mapping at an address chosen by the kernel.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd.as_raw_fd(), 0) };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(ptr).ok_or_else(|| io::Error::other("mmap returned null"))?;
        Ok(Self { ptr, len })
    }

    /// Creates an anonymous shared memory file of `len` bytes and maps it.
    pub fn shared(len: usize) -> io::Result<(OwnedFd, Self)> {
        // SAFETY: the name is a NUL-terminated string.
        let fd = unsafe { libc::memfd_create(c"rivvc".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let size = libc::off_t::try_from(len).map_err(io::Error::other)?;
        // SAFETY: plain system call on our own descriptor.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let map = Self::new(&fd, len, prot, libc::MAP_SHARED)?;
        Ok((fd, map))
    }

    /// Maps the first `len` bytes of a file from the compositor, privately.
    pub fn private(fd: &OwnedFd, len: usize) -> io::Result<Self> {
        // SAFETY: all-zero is a valid stat.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `stat` is a valid place for the result.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // Reading past the end of the file would raise SIGBUS.
        if len == 0 || u64::try_from(stat.st_size).map_or(true, |size| size < len as u64) {
            return Err(io::Error::other("file is shorter than announced"));
        }
        Self::new(fd, len, libc::PROT_READ, libc::MAP_PRIVATE)
    }

    pub fn bytes(&self) -> &[u8] {
        // SAFETY: `len` readable bytes stay mapped as long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr().cast(), self.len) }
    }

    /// For mappings made by `shared` only. The caller must not use it while
    /// the compositor holds the buffer.
    pub fn pixels_mut(&mut self) -> &mut [u32] {
        // SAFETY: the mapping is writable, page aligned and lives as long as
        // `self`. The compositor only reads it, and by the protocol not between
        // wl_buffer.release and our next commit.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr().cast(), self.len / 4) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly the region mapped in `new`, with no borrows left.
        unsafe { libc::munmap(self.ptr.as_ptr(), self.len) };
    }
}
