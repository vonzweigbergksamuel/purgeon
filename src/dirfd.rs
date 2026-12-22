//! Files and folders relative to an open directory, so that swapping a folder on the way
//! there cannot redirect anything. Symlinks are never followed.

use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::{fs, io};

extern "C" {
    fn openat(fd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
}

#[cfg(target_os = "macos")]
pub mod flags {
    pub const AT_FDCWD: i32 = -2;
    pub const O_DIRECTORY: i32 = 0x0010_0000;
    pub const O_NOFOLLOW: i32 = 0x0100;
    pub const O_CLOEXEC: i32 = 0x0100_0000;
    pub const O_NONBLOCK: i32 = 0x4;
    pub const O_CREAT: i32 = 0x200;
    pub const O_EXCL: i32 = 0x800;
    pub const AT_SYMLINK_NOFOLLOW: i32 = 0x20;
    pub type ModeT = u16;
}

#[cfg(not(target_os = "macos"))]
pub mod flags {
    pub const AT_FDCWD: i32 = -100;
    // Linux numbers these two differently per architecture.
    const ARM_LIKE: bool = cfg!(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc",
        target_arch = "powerpc64"
    ));
    pub const O_DIRECTORY: i32 = if ARM_LIKE { 0x4000 } else { 0x1_0000 };
    pub const O_NOFOLLOW: i32 = if ARM_LIKE { 0x8000 } else { 0x2_0000 };
    pub const O_CLOEXEC: i32 = 0x8_0000;
    pub const O_NONBLOCK: i32 = 0x800;
    pub const O_CREAT: i32 = 0x40;
    pub const O_EXCL: i32 = 0x80;
    pub const AT_SYMLINK_NOFOLLOW: i32 = 0x100;
    pub type ModeT = u32;
}

pub const O_RDONLY: c_int = 0;
pub const O_WRONLY: c_int = 1;

/// Open a directory relative to its parent's fd (no full-path lookup in the kernel).
/// "Is it a real directory, not a symlink?" and the open are one system call, so nothing
/// can be swapped in between.
pub fn open_dir(loc: &Loc) -> io::Result<OwnedFd> {
    let pfd = loc
        .parent
        .as_ref()
        .map(|p| p.as_raw_fd())
        .unwrap_or(flags::AT_FDCWD);
    let how = flags::O_DIRECTORY | flags::O_NOFOLLOW | flags::O_CLOEXEC;
    let fd = unsafe { openat(pfd, loc.name.as_ptr(), how) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open (or, with O_CREAT, create) file `name` in an open directory. Never follows a
/// symlink and never blocks on a fifo.
pub fn open_file_at(dir: &OwnedFd, name: &CStr, how: c_int) -> io::Result<fs::File> {
    let how = how | flags::O_NOFOLLOW | flags::O_NONBLOCK | flags::O_CLOEXEC;
    let fd = unsafe { openat(dir.as_raw_fd(), name.as_ptr(), how, 0o644 as c_int) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// The number of the disk that an open directory is on.
pub fn device(fd: &OwnedFd) -> io::Result<u64> {
    Ok(fs::File::from(fd.try_clone()?).metadata()?.dev())
}

/// Where a directory is: a name relative to an open parent dir (or an absolute path).
pub struct Loc {
    pub parent: Option<Arc<OwnedFd>>,
    pub name: CString,
}

impl Loc {
    pub fn root(p: &Path) -> Loc {
        Loc {
            parent: None,
            name: CString::new(p.as_os_str().as_bytes()).unwrap_or_default(),
        }
    }
    pub fn child(parent: &Arc<OwnedFd>, name: &[u8]) -> Loc {
        Loc {
            parent: Some(parent.clone()),
            name: CString::new(name).unwrap_or_default(),
        }
    }
}

extern "C" {
    fn unlinkat(fd: c_int, path: *const c_char, flags: c_int) -> c_int;
}

#[cfg(target_os = "macos")]
pub const AT_REMOVEDIR: c_int = 0x80;

#[cfg(not(target_os = "macos"))]
pub const AT_REMOVEDIR: c_int = 0x200;

pub fn unlink_at(fd: &OwnedFd, name: &CStr, flags: c_int) -> io::Result<()> {
    #[cfg(test)]
    let _now = crate::tests::Unlinking::start();
    if unsafe { unlinkat(fd.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
