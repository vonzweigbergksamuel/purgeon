//! Process and terminal limits from libc, declared by hand.

use std::os::raw::{c_int, c_ulong};

extern "C" {
    fn isatty(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
}

#[repr(C)]
struct Rlimit {
    cur: u64,
    max: u64,
}

extern "C" {
    fn getrlimit(res: c_int, rl: *mut Rlimit) -> c_int;
    fn setrlimit(res: c_int, rl: *const Rlimit) -> c_int;
}

#[cfg(target_os = "macos")]
const RLIMIT_NOFILE: c_int = 8;

#[cfg(not(target_os = "macos"))]
const RLIMIT_NOFILE: c_int = 7;

/// The walker keeps parent directories open; make sure we may hold plenty of fds.
pub fn raise_fd_limit() {
    let mut rl = Rlimit { cur: 0, max: 0 };
    if unsafe { getrlimit(RLIMIT_NOFILE, &mut rl) } != 0 {
        return;
    }
    for want in [65536u64, 24576, 10240, 4096] {
        if rl.cur >= want {
            return;
        }
        let new = Rlimit {
            cur: want.min(rl.max),
            max: rl.max,
        };
        if unsafe { setrlimit(RLIMIT_NOFILE, &new) } == 0 {
            return;
        }
    }
}

pub fn is_tty(fd: c_int) -> bool {
    unsafe { isatty(fd) == 1 }
}

#[repr(C)]
#[derive(Default)]
struct Winsize {
    row: u16,
    col: u16,
    xpix: u16,
    ypix: u16,
}

#[cfg(target_os = "macos")]
const TIOCGWINSZ: c_ulong = 0x4008_7468;

#[cfg(not(target_os = "macos"))]
const TIOCGWINSZ: c_ulong = 0x5413;

pub fn term_size() -> (usize, usize) {
    let mut ws = Winsize::default();
    let ok = unsafe { ioctl(1, TIOCGWINSZ, &mut ws as *mut Winsize) } == 0;
    if ok && ws.row > 0 && ws.col > 0 {
        (ws.row as usize, ws.col as usize)
    } else {
        (24, 80)
    }
}
