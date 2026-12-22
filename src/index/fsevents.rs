//! FSEvents through hand-declared CoreServices / CoreFoundation / libdispatch symbols.

use std::ffi::c_void;
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::cache;
use crate::index::{Stamp, DATA_VOLUME, HISTORY_DONE};

type CFRef = *const c_void;
type Stream = *mut c_void;

type Callback = extern "C" fn(Stream, *mut c_void, usize, *mut c_void, *const u32, *const u64);

#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

#[repr(C)]
struct CFArrayCallBacks {
    version: isize,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
}

const UTF8: u32 = 0x0800_0100;
const NO_DEFER: u32 = 0x2;
const WATCH_ROOT: u32 = 0x4;
const FILE_EVENTS: u32 = 0x10;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeArrayCallBacks: CFArrayCallBacks;
    fn CFStringCreateWithCString(alloc: CFRef, s: *const c_char, enc: u32) -> CFRef;
    fn CFArrayCreate(alloc: CFRef, v: *const CFRef, n: isize, cb: *const CFArrayCallBacks)
        -> CFRef;
    fn CFRelease(x: CFRef);
    fn CFUUIDCreateString(alloc: CFRef, uuid: CFRef) -> CFRef;
    fn CFStringGetCString(s: CFRef, buf: *mut c_char, size: isize, enc: u32) -> u8;
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn FSEventsGetCurrentEventId() -> u64;
    fn FSEventsCopyUUIDForDevice(dev: i32) -> CFRef;
    fn FSEventStreamCreate(
        alloc: CFRef,
        cb: Callback,
        ctx: *mut Context,
        paths: CFRef,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> Stream;
    fn FSEventStreamSetDispatchQueue(s: Stream, q: *mut c_void);
    fn FSEventStreamSetExclusionPaths(s: Stream, paths: CFRef) -> u8;
    fn FSEventStreamStart(s: Stream) -> u8;
    fn FSEventStreamFlushSync(s: Stream);
    fn FSEventStreamStop(s: Stream);
    fn FSEventStreamInvalidate(s: Stream);
    fn FSEventStreamRelease(s: Stream);
}

extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(q: *mut c_void, ctx: *mut c_void, f: extern "C" fn(*mut c_void));
    fn dispatch_release(o: *mut c_void);
    #[cfg_attr(target_arch = "x86_64", link_name = "getfsstat$INODE64")]
    fn getfsstat(buf: *mut StatFs, size: c_int, flags: c_int) -> c_int;
}

/// `struct statfs` (sys/mount.h).
#[repr(C)]
#[derive(Clone, Copy)]
struct StatFs {
    _sizes: [u32; 2],
    _counts: [u64; 5],
    _ids: [u32; 6],
    _type: [u8; 16],
    mounted_on: [c_char; 1024],
    _from: [u8; 1024],
    _rest: [u32; 8],
}

const _: () = assert!(std::mem::size_of::<StatFs>() == 2168);

/// The mount points below `root`, sorted. None if they cannot be read.
fn mounts_below(root: &Path) -> Option<Vec<PathBuf>> {
    const MNT_NOWAIT: c_int = 2;
    let n = unsafe { getfsstat(std::ptr::null_mut(), 0, MNT_NOWAIT) };
    let mut all: Vec<StatFs> = Vec::with_capacity(usize::try_from(n).ok()? + 16);
    let size = all.capacity() * std::mem::size_of::<StatFs>();
    let n = unsafe { getfsstat(all.as_mut_ptr(), size as c_int, MNT_NOWAIT) };
    unsafe { all.set_len(usize::try_from(n).ok()?.min(all.capacity())) };
    let mut v: Vec<PathBuf> = all
        .iter()
        .map(|s| unsafe { CStr::from_ptr(s.mounted_on.as_ptr()) })
        .map(|c| PathBuf::from(OsStr::from_bytes(c.to_bytes())))
        .filter(|p| p.starts_with(root) && p != root)
        .collect();
    v.sort();
    Some(v)
}

pub fn stamp(root: &Path) -> Option<Stamp> {
    let dev = fs::metadata(root).ok()?.dev() as i32;
    let event_id = unsafe { FSEventsGetCurrentEventId() };
    let mounts = mounts_below(root)?;
    let uuid = unsafe { FSEventsCopyUUIDForDevice(dev) };
    if uuid.is_null() {
        return None; // this volume keeps no journal
    }
    let s = unsafe { CFUUIDCreateString(std::ptr::null(), uuid) };
    unsafe { CFRelease(uuid) };
    if s.is_null() {
        return None;
    }
    let mut buf = [0 as c_char; 64];
    let ok = unsafe { CFStringGetCString(s, buf.as_mut_ptr(), 64, UTF8) } != 0;
    unsafe { CFRelease(s) };
    let uuid = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().ok()?;
    (ok && !uuid.is_empty()).then(|| Stamp {
        uuid: uuid.to_string(),
        event_id,
        mounts,
    })
}

/// Most events one replay may collect before giving up (memory bound).
const MAX_EVENTS: usize = 500_000;

#[derive(Default)]
struct State {
    events: Vec<(PathBuf, u32)>,
    history_done: bool,
    synced: bool,
    overflow: bool,
}

struct Ctx {
    state: Mutex<State>,
    cv: Condvar,
    sync_name: Vec<u8>,
}

extern "C" fn callback(
    _s: Stream,
    info: *mut c_void,
    n: usize,
    paths: *mut c_void,
    flags: *const u32,
    _ids: *const u64,
) {
    let ctx = unsafe { &*(info as *const Ctx) };
    let paths = paths as *const *const c_char;
    let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
    for i in 0..n {
        let f = unsafe { *flags.add(i) };
        let p = unsafe { CStr::from_ptr(*paths.add(i)) }.to_bytes();
        if f & HISTORY_DONE != 0 {
            st.history_done = true;
            continue;
        }
        if p.ends_with(&ctx.sync_name) {
            st.synced = st.history_done;
            continue;
        }
        if st.events.len() >= MAX_EVENTS {
            st.overflow = true;
            continue;
        }
        st.events.push((PathBuf::from(OsStr::from_bytes(p)), f));
    }
    ctx.cv.notify_all();
}

extern "C" fn noop(_: *mut c_void) {}

fn cf_paths(paths: &[&Path]) -> CFRef {
    let strs: Vec<CFRef> = paths
        .iter()
        .filter_map(|p| CString::new(p.as_os_str().as_bytes()).ok())
        .map(|c| unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
        .filter(|s| !s.is_null())
        .collect();
    let arr = unsafe {
        CFArrayCreate(
            std::ptr::null(),
            strs.as_ptr(),
            strs.len() as isize,
            &kCFTypeArrayCallBacks,
        )
    };
    for s in strs {
        unsafe { CFRelease(s) };
    }
    arr
}

/// The journal may name paths through the data volume; map them back.
fn normalize(p: PathBuf) -> PathBuf {
    match p.strip_prefix(DATA_VOLUME) {
        Ok(rest) if !rest.as_os_str().is_empty() => Path::new("/").join(rest),
        _ => p,
    }
}

/// Every event under `root` since `since`, ending with a barrier: a file created in
/// purgeon's cache folder after the history is done. Its event comes after every
/// change made before this call, so none of those can be missed.
pub fn replay(root: &Path, since: u64, exclude: &[PathBuf]) -> Option<Vec<(PathBuf, u32)>> {
    let sync_dir = cache::dir()?;
    fs::create_dir_all(&sync_dir).ok()?;
    let sync_dir = fs::canonicalize(&sync_dir).ok()?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sync_name = format!(".journal-sync-{}-{nanos}", std::process::id());
    let sync_file = sync_dir.join(&sync_name);
    let ctx = Arc::new(Ctx {
        state: Mutex::new(State::default()),
        cv: Condvar::new(),
        sync_name: format!("/{sync_name}").into_bytes(),
    });
    let mut cctx = Context {
        version: 0,
        info: Arc::as_ptr(&ctx) as *mut c_void,
        retain: std::ptr::null(),
        release: std::ptr::null(),
        copy_description: std::ptr::null(),
    };
    let watch = cf_paths(&[root, &sync_dir]);
    if watch.is_null() {
        return None;
    }
    let stream = unsafe {
        FSEventStreamCreate(
            std::ptr::null(),
            callback,
            &mut cctx,
            watch,
            since,
            0.01,
            NO_DEFER | WATCH_ROOT | FILE_EVENTS,
        )
    };
    unsafe { CFRelease(watch) };
    if stream.is_null() {
        return None;
    }
    if !exclude.is_empty() {
        let ex: Vec<&Path> = exclude.iter().take(8).map(PathBuf::as_path).collect();
        let arr = cf_paths(&ex);
        if !arr.is_null() {
            unsafe {
                FSEventStreamSetExclusionPaths(stream, arr);
                CFRelease(arr);
            }
        }
    }
    let label = CString::new("purgeon.fsevents").unwrap_or_default();
    let queue = unsafe { dispatch_queue_create(label.as_ptr(), std::ptr::null()) };
    unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
    let started = unsafe { FSEventStreamStart(stream) } != 0;
    let wait = |pred: &dyn Fn(&State) -> bool, secs: u64| -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut st = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        while !pred(&st) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = ctx
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    };
    let mut ok = started && wait(&|s| s.history_done || s.overflow, 10);
    if ok {
        ok = fs::write(&sync_file, b"").is_ok();
        if ok {
            unsafe { FSEventStreamFlushSync(stream) };
            ok = wait(&|s| s.synced || s.overflow, 5);
        }
        let _ = fs::remove_file(&sync_file);
    }
    unsafe {
        if started {
            FSEventStreamStop(stream);
        }
        FSEventStreamInvalidate(stream);
        FSEventStreamRelease(stream);
        // Wait for a callback that may still be running before `ctx` goes away.
        dispatch_sync_f(queue, std::ptr::null_mut(), noop);
        dispatch_release(queue);
    }
    let st = std::mem::take(&mut *ctx.state.lock().unwrap_or_else(|e| e.into_inner()));
    if !ok || st.overflow {
        return None;
    }
    Some(
        st.events
            .into_iter()
            .map(|(p, f)| (normalize(p), f))
            .collect(),
    )
}
