//! Everywhere else: `std::fs` and one `lstat` per file.

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::{fs, io};

use crate::lister::Want;

pub struct Buf;

impl Buf {
    pub fn new() -> Self {
        Buf
    }
}

pub fn list_fd(
    dir: &OwnedFd,
    _buf: &mut Buf,
    want: Want,
    mut f: impl FnMut(&[u8], bool, u64, u64),
) -> io::Result<()> {
    for e in fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        let Ok(e) = e else { continue };
        let Ok(ft) = e.file_type() else { continue };
        let is_dir = ft.is_dir();
        let (alloc, mtime) = match want {
            Want::Names => (0, 0),
            _ if is_dir => (0, 0),
            _ => e
                .metadata()
                .map(|m| (m.blocks() * 512, m.mtime() as u64))
                .unwrap_or((0, 0)),
        };
        f(e.file_name().as_bytes(), is_dir, alloc, mtime);
    }
    Ok(())
}
