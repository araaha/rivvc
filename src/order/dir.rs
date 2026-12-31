//! Operations on the names of one opened directory. Every filesystem step of a
//! rename goes through here, so that tests can make each of them fail.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// What `lstat` tells about a name.
#[derive(Clone, Copy)]
pub(super) struct Stat {
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    mode: libc::mode_t,
}

impl Stat {
    pub fn is_dir(self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    pub fn is_file(self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn check(ret: libc::c_long) -> io::Result<()> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn list(path: &Path) -> io::Result<Vec<OsString>> {
    std::fs::read_dir(path)?
        .map(|e| Ok(e?.file_name()))
        .collect()
}

pub(super) struct Dir {
    file: File,
    path: PathBuf,
    unstable_inodes: bool,
}

impl Drop for Dir {
    fn drop(&mut self) {
        // Closing alone would leave the lock to a child that has forked but
        // not yet replaced itself.
        // SAFETY: flock only reads the descriptor, which `self` keeps open.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Dir> {
        step()?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)?;
        let unstable_inodes = forced_unstable_inodes() || has_unstable_inodes(&file);
        Ok(Dir {
            file,
            path: path.to_path_buf(),
            unstable_inodes,
        })
    }

    /// Whether a file may have another inode number after a remount.
    pub fn unstable_inodes(&self) -> bool {
        self.unstable_inodes
    }

    /// Takes the lock held while renaming; `false` if someone else has it. It
    /// is released on drop, also if the process dies.
    pub fn lock(&self) -> io::Result<bool> {
        step()?;
        // SAFETY: flock only reads the descriptor, which `self` keeps open.
        let ret = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        match check(ret.into()) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Stats a name without following symlinks; `None` if there is none.
    pub fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        step()?;
        let name = cstr(name)?;
        // SAFETY: a zeroed stat is a valid value, the name is NUL terminated
        // and fstatat writes only into `st`.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            libc::fstatat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        match check(ret.into()) {
            Ok(()) => Ok(Some(Stat {
                ino: st.st_ino,
                size: st.st_size as u64,
                mtime_ns: st
                    .st_mtime
                    .wrapping_mul(1_000_000_000)
                    .wrapping_add(st.st_mtime_nsec),
                mode: st.st_mode,
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// All names in the directory.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        step()?;
        list(&self.path)
    }

    fn openat(&self, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
        let name = cstr(name)?;
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: the name is NUL terminated; the mode is used with O_CREAT.
        let fd = unsafe { libc::openat(self.file.as_raw_fd(), name.as_ptr(), flags, 0o600) };
        check(fd.into())?;
        // SAFETY: openat just returned this descriptor and nothing else owns it.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Opens without following a symlink or blocking on a FIFO.
    pub fn open_read(&self, name: &OsStr) -> io::Result<File> {
        step()?;
        self.openat(name, libc::O_RDONLY | libc::O_NONBLOCK)
    }

    /// Opens to read and overwrite, without creating or truncating.
    pub fn open_update(&self, name: &OsStr) -> io::Result<File> {
        step()?;
        self.openat(name, libc::O_RDWR | libc::O_NONBLOCK)
    }

    pub fn create_new(&self, name: &OsStr) -> io::Result<File> {
        step_alloc()?;
        self.openat(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
    }

    /// Renames, failing with `EEXIST` instead of replacing anything.
    pub fn rename_noreplace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        step()?;
        let (c_from, c_to) = (cstr(from)?, cstr(to)?);
        let fd = self.file.as_raw_fd();
        let result = if no_renameat2() {
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        } else {
            // SAFETY: both names are NUL terminated and outlive the call.
            check(unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    fd,
                    c_from.as_ptr(),
                    fd,
                    c_to.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            })
        };
        match result {
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
                ) =>
            {
                // The filesystem cannot do it atomically: check, then rename.
                // A file that another program creates at `to` between the two
                // is replaced; there is no way to prevent that here.
                if self.stat(to)?.is_some() {
                    return Err(io::Error::from_raw_os_error(libc::EEXIST));
                }
                self.renameat(&c_from, &c_to)
            }
            other => other,
        }
    }

    fn renameat(&self, from: &CString, to: &CString) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        // SAFETY: both names are NUL terminated and outlive the call.
        check(unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) }.into())
    }

    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        step()?;
        let name = cstr(name)?;
        // SAFETY: the name is NUL terminated and outlives the call.
        check(unsafe { libc::unlinkat(self.file.as_raw_fd(), name.as_ptr(), 0) }.into())
    }

    pub fn sync(&self) -> io::Result<()> {
        step()?;
        self.file.sync_all()
    }

    /// Longest name the filesystem takes.
    pub fn name_max(&self) -> usize {
        // SAFETY: fpathconf only reads the descriptor.
        let max = unsafe { libc::fpathconf(self.file.as_raw_fd(), libc::_PC_NAME_MAX) };
        usize::try_from(max).map_or(255, |m| m.min(255))
    }
}

/// FAT and exFAT make inode numbers up as files are looked up.
fn has_unstable_inodes(dir: &File) -> bool {
    matches!(filesystem(dir), Some(MSDOS | EXFAT))
}

const MSDOS: u32 = 0x4d44;
const EXFAT: u32 = 0x2011_bab0;

/// The magic number of the filesystem.
fn filesystem(dir: &File) -> Option<u32> {
    // SAFETY: a zeroed statfs is a valid value and fstatfs writes only into it.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::fstatfs(dir.as_raw_fd(), &mut st) };
    (ret == 0).then_some(st.f_type as u32)
}

/// What about the drive of `path` makes it likely to go away.
pub(super) fn caution(path: &Path) -> Option<&'static str> {
    // NFS, SMB, CIFS, SMB2, 9P, Ceph, AFS and AFS in the kernel.
    const NETWORK: [u32; 8] = [
        0x6969,
        0x517b,
        0xff53_4d42,
        0xfe53_4d42,
        0x0102_1997,
        0x00c3_6400,
        0x5346_414f,
        0x6b41_4653,
    ];
    let dir = File::open(path).ok()?;
    let kind = filesystem(&dir)?;
    let device = dir.metadata().ok()?.dev();
    let mount = mount(device);
    // Such as sshfs.
    let remote = mount.as_ref().is_some_and(|(kind, _)| {
        ["fuse.sshfs", "fuse.rclone", "fuse.gvfsd-fuse", "fuse.davfs"].contains(&kind.as_str())
    });
    if remote || NETWORK.contains(&kind) {
        return Some("a network drive");
    }
    // Some filesystems, as Btrfs, have device numbers of their own.
    let device = match mount {
        Some((_, source)) if source.starts_with('/') => {
            std::fs::metadata(source).map_or(device, |m| m.rdev())
        }
        _ => device,
    };
    let (major, minor) = (libc::major(device), libc::minor(device));
    let device = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok();
    let removable = device.is_some_and(|d| {
        let flag = |d: &Path| std::fs::read(d.join("removable")).is_ok_and(|f| f == b"1\n");
        let usb = d
            .components()
            .any(|c| c.as_os_str().as_bytes().starts_with(b"usb"));
        // A partition has the flag on its disk.
        usb || flag(&d) || d.parent().is_some_and(flag)
    });
    (removable || matches!(kind, MSDOS | EXFAT)).then_some("a removable drive")
}

/// The filesystem type and source of the mount with this device number.
fn mount(device: u64) -> Option<(String, String)> {
    let wanted = format!("{}:{}", libc::major(device), libc::minor(device));
    let table = std::fs::read("/proc/self/mountinfo").ok()?;
    let table = String::from_utf8_lossy(&table);
    let line = table
        .lines()
        .find(|l| l.split(' ').nth(2) == Some(&wanted))?;
    let mut fields = line.split_once(" - ")?.1.split(' ');
    Some((fields.next()?.into(), fields.next()?.into()))
}

#[cfg(not(test))]
pub(super) fn step() -> io::Result<()> {
    Ok(())
}

/// A step that needs free space.
#[cfg(not(test))]
pub(super) fn step_alloc() -> io::Result<()> {
    Ok(())
}

/// A step that overwrites what is already allocated.
#[cfg(not(test))]
pub(super) fn step_in_place() -> io::Result<()> {
    Ok(())
}

#[cfg(not(test))]
fn no_renameat2() -> bool {
    false
}

#[cfg(not(test))]
fn forced_unstable_inodes() -> bool {
    false
}

#[cfg(test)]
pub(super) use fault::{forced_unstable_inodes, no_renameat2, step, step_alloc, step_in_place};

/// Injected failures, per thread.
#[cfg(test)]
pub(super) mod fault {
    use std::cell::RefCell;
    use std::io;

    /// Unwinds out of the operation like a killed process: nothing rolls back.
    pub struct Crash;

    #[derive(Default)]
    pub struct Plan {
        /// Steps taken so far, counted from 1.
        pub steps: usize,
        pub fail_at: Option<usize>,
        /// The process dies instead of taking this step.
        pub crash_at: Option<usize>,
        /// Runs before a step, as another program would.
        pub meddle: Option<(usize, Box<dyn FnOnce()>)>,
        pub no_renameat2: bool,
        /// From this step on the disk is full and stays so.
        pub full_from: Option<usize>,
        /// Overwriting fails too, as it can on copy-on-write filesystems.
        pub full_in_place: bool,
        /// Behave as on FAT.
        pub unstable_inodes: bool,
    }

    thread_local! {
        static PLAN: RefCell<Plan> = RefCell::default();
    }

    pub fn set(plan: Plan) {
        PLAN.set(plan);
    }

    /// Steps taken since `set`, and whether `fail_at` was reached.
    pub fn take() -> Plan {
        PLAN.take()
    }

    pub fn step() -> io::Result<()> {
        let (crash, fail, meddle) = PLAN.with_borrow_mut(|p| {
            p.steps += 1;
            let n = p.steps;
            let meddle = p.meddle.take_if(|m| m.0 == n);
            (p.crash_at == Some(n), p.fail_at == Some(n), meddle)
        });
        if let Some((_, run)) = meddle {
            run();
        }
        if crash {
            std::panic::resume_unwind(Box::new(Crash));
        }
        if fail {
            return Err(io::Error::other("injected failure"));
        }
        Ok(())
    }

    fn full(applies: impl FnOnce(&Plan) -> bool) -> io::Result<()> {
        step()?;
        let full = PLAN.with_borrow(|p| p.full_from.is_some_and(|n| p.steps >= n) && applies(p));
        if full {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        Ok(())
    }

    pub fn step_alloc() -> io::Result<()> {
        full(|_| true)
    }

    pub fn step_in_place() -> io::Result<()> {
        full(|p| p.full_in_place)
    }

    pub fn forced_unstable_inodes() -> bool {
        PLAN.with_borrow(|p| p.unstable_inodes)
    }

    pub fn no_renameat2() -> bool {
        PLAN.with_borrow(|p| p.no_renameat2)
    }
}
