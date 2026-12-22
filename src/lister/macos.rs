//! `getattrlistbulk(2)`: a whole directory per system call.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::raw::c_int;
use std::os::raw::c_void;

use crate::lister::Want;

#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

extern "C" {
    fn getattrlistbulk(
        dirfd: c_int,
        alist: *mut AttrList,
        buf: *mut c_void,
        size: usize,
        opts: u64,
    ) -> c_int;
}

const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
const VDIR: u32 = 2;

pub struct Buf(Vec<u64>);

impl Buf {
    pub fn new() -> Self {
        Buf(vec![0u64; 256 * 1024 / 8])
    }
}

#[inline]
fn rd_u32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

#[inline]
fn rd_i32(b: &[u8], at: usize) -> i32 {
    i32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

#[inline]
fn rd_u64(b: &[u8], at: usize) -> u64 {
    u64::from_ne_bytes(b[at..at + 8].try_into().unwrap())
}

pub fn list_fd(
    dir: &OwnedFd,
    buf: &mut Buf,
    want: Want,
    mut f: impl FnMut(&[u8], bool, u64, u64),
) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    let times = match want {
        Want::Times => ATTR_CMN_MODTIME,
        _ => 0,
    };
    let mut al = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_ERROR
            | ATTR_CMN_OBJTYPE
            | times,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_ALLOCSIZE,
        forkattr: 0,
    };
    let cap = buf.0.len() * 8;
    loop {
        let n = unsafe { getattrlistbulk(fd, &mut al, buf.0.as_mut_ptr() as *mut c_void, cap, 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            return Ok(());
        }
        let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.0.as_ptr() as *const u8, cap) };
        let mut p = 0usize;
        for _ in 0..n {
            let base = p;
            let len = rd_u32(b, base) as usize;
            if len == 0 {
                break;
            }
            p = base + len;
            let mut q = base + 4;
            let ret_common = rd_u32(b, q);
            let ret_file = rd_u32(b, q + 12);
            q += 20; // attribute_set_t
            if ret_common & ATTR_CMN_ERROR != 0 {
                let err = rd_u32(b, q);
                q += 4;
                if err != 0 {
                    continue;
                }
            }
            let mut name: &[u8] = &[];
            if ret_common & ATTR_CMN_NAME != 0 {
                let off = rd_i32(b, q) as isize;
                let nlen = rd_u32(b, q + 4) as usize; // includes trailing NUL
                let start = (q as isize + off) as usize;
                name = &b[start..start + nlen.saturating_sub(1)];
                q += 8;
            }
            let mut objtype = 0;
            if ret_common & ATTR_CMN_OBJTYPE != 0 {
                objtype = rd_u32(b, q);
                q += 4;
            }
            let mut mtime = 0;
            if ret_common & ATTR_CMN_MODTIME != 0 {
                mtime = rd_u64(b, q); // a timespec: seconds, then nanoseconds
                q += 16;
            }
            let alloc = if ret_file & ATTR_FILE_ALLOCSIZE != 0 {
                rd_u64(b, q)
            } else {
                0
            };
            f(name, objtype == VDIR, alloc, mtime);
        }
    }
}
