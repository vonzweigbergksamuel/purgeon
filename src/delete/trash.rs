//! Trash folders are named `.purgeon-trash` and hold a marker file of the same name.
//! The reaper only ever deletes entries of a folder that has both.

use std::ffi::{CStr, CString, OsStr};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::raw::{c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::{fs, io, thread};

use crate::delete::unlink::RmMode;
use crate::delete::{run_removal, Doomed, Ended};
use crate::dirfd::{
    device, flags, open_dir, open_file_at, unlink_at, Loc, AT_REMOVEDIR, O_RDONLY, O_WRONLY,
};
use crate::event::Event;
use crate::lister::Want;
use crate::options::Opts;
use crate::walk::Start;
use crate::{cache, lister};

pub const MARK: &str = ".purgeon-trash";

static SEQ: AtomicUsize = AtomicUsize::new(0);

extern "C" {
    fn setsid() -> c_int;
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn mkdirat(fd: c_int, path: *const c_char, mode: flags::ModeT) -> c_int;
    fn renameat(from: c_int, a: *const c_char, to: c_int, b: *const c_char) -> c_int;
    fn fchmodat(fd: c_int, path: *const c_char, mode: flags::ModeT, flag: c_int) -> c_int;
}

const LOCK_EX: c_int = 2;
const LOCK_NB: c_int = 4;
const LOCK_UN: c_int = 8;

/// 0 = fine, like most system calls.
fn sys(result: c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn home_trash() -> Option<PathBuf> {
    cache::dir().map(|d| d.join(MARK))
}

const NOTE: &str = "purgeon: everything else in this folder is being deleted\n";

/// Second line of the marker file when the reaper had to give up.
const STUCK: &str = "stuck: ";

/// A trash folder, held open. Only a real directory (not a symlink) named MARK that
/// holds a regular marker file (not a symlink) is one; anything else is never touched.
///
/// It is checked once, on the open directory, and everything after that happens
/// relative to it: whoever swaps the path for something else changes nothing here.
struct TrashDir {
    path: PathBuf,
    fd: Arc<OwnedFd>,
}

impl TrashDir {
    fn open(path: &Path) -> io::Result<TrashDir> {
        if path.file_name() != Some(OsStr::new(MARK)) {
            return Err(io::Error::other("not a trash folder"));
        }
        let t = TrashDir {
            path: path.to_path_buf(),
            fd: Arc::new(open_dir(&Loc::root(path))?),
        };
        t.marker(O_RDONLY)?;
        Ok(t)
    }

    /// Open `path` as a trash folder, making it one first if needed.
    fn ensure(path: &Path) -> io::Result<TrashDir> {
        fs::create_dir_all(path)?;
        let fd = open_dir(&Loc::root(path))?;
        // O_EXCL never follows or overwrites anything that is already there
        match open_file_at(&fd, &mark(), O_WRONLY | flags::O_CREAT | flags::O_EXCL) {
            Ok(mut f) => f.write_all(NOTE.as_bytes())?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        TrashDir::open(path)
    }

    /// The marker file, if it is a regular file.
    fn marker(&self, how: c_int) -> io::Result<fs::File> {
        let f = open_file_at(&self.fd, &mark(), how)?;
        if !f.metadata()?.is_file() {
            return Err(io::Error::other("not a trash folder"));
        }
        Ok(f)
    }

    fn note(&self) -> String {
        let mut s = String::new();
        if let Ok(mut f) = self.marker(O_RDONLY) {
            let _ = f.read_to_string(&mut s);
        }
        s
    }

    fn set_note(&self, note: &str) -> io::Result<()> {
        let mut f = self.marker(O_WRONLY)?;
        if f.metadata()?.nlink() != 1 {
            return Ok(()); // a hard link to some other file: not ours to change
        }
        f.set_len(0)?;
        f.write_all(note.as_bytes())
    }

    /// Everything in it but the marker and AppleDouble files: (name, is a directory).
    fn entries(&self) -> Vec<(CString, bool)> {
        self.list()
            .into_iter()
            .filter(|(n, _)| !n.as_bytes().starts_with(APPLE_DOUBLE))
            .collect()
    }

    fn list(&self) -> Vec<(CString, bool)> {
        let mut v = Vec::new();
        // Opened anew: listing a directory moves the position of its fd.
        if let Ok(fd) = open_dir(&Loc::child(&self.fd, b".")) {
            let mut buf = lister::Buf::new();
            let _ = lister::list_fd(&fd, &mut buf, Want::Names, |name, is_dir, _, _| {
                if name != MARK.as_bytes() {
                    v.extend(CString::new(name).map(|n| (n, is_dir)));
                }
            });
        }
        v
    }

    fn entry(&self, name: CString) -> Doomed {
        Doomed {
            path: self.path.join(OsStr::from_bytes(name.as_bytes())),
            dir: self.fd.clone(),
            name,
        }
    }
}

/// Where macOS keeps extended attributes on disks without them (exFAT, some network
/// disks): file `x` gets a companion `._x`. Entries of a trash folder never start so.
const APPLE_DOUBLE: &[u8] = b"._";

fn mark() -> CString {
    CString::new(MARK).unwrap_or_default()
}

/// Trash folders outside the cache folder are remembered, one small file each, so a
/// later run can finish them.
fn registered(t: &Path) -> io::Result<PathBuf> {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in t.as_os_str().as_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
    }
    let dir = cache::dir().ok_or_else(|| io::Error::other("no cache folder"))?;
    Ok(dir.join("trashes").join(format!("{h:016x}")))
}

fn register(t: &Path) -> io::Result<()> {
    let f = registered(t)?;
    if fs::read(&f).is_ok_and(|b| b == t.as_os_str().as_bytes()) {
        return Ok(());
    }
    if let Some(d) = f.parent() {
        fs::create_dir_all(d)?;
    }
    fs::write(f, t.as_os_str().as_bytes())
}

fn unregister(t: &Path) {
    if let Ok(f) = registered(t) {
        let _ = fs::remove_file(f);
    }
}

/// Whoever empties an entry holds a lock on it; the system releases it if they die.
/// `Err` = someone else has it.
fn claim(d: &Doomed) -> Result<Option<OwnedFd>, ()> {
    let Ok(f) = open_dir(&d.loc()) else {
        return Ok(None); // cannot be opened, so nobody else holds it either
    };
    if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        return Err(());
    }
    Ok(Some(f))
}

/// The folder in a trash folder that holds everything one delete moved there. It is
/// locked as a whole until this is dropped: one open file, however many folders.
pub struct Batch {
    pub trash: PathBuf,
    path: PathBuf,
    dir: Arc<OwnedFd>,
}

impl Batch {
    fn new(trash: TrashDir) -> io::Result<Batch> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let name = CString::new(format!("{pid}-{nanos}-{}", SEQ.fetch_add(1, SeqCst)))?;
        sys(unsafe { mkdirat(trash.fd.as_raw_fd(), name.as_ptr(), 0o700) })?;
        let entry = trash.entry(name);
        match claim(&entry) {
            Ok(Some(lock)) => Ok(Batch {
                trash: trash.path,
                path: entry.path,
                dir: Arc::new(lock),
            }),
            _ => {
                let _ = unlink_at(&entry.dir, &entry.name, AT_REMOVEDIR);
                Err(io::Error::other("cannot lock the trash folder"))
            }
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path); // only works once it is empty
                                            // Threads that are still deleting share this fd, so closing ours is not enough.
        unsafe { flock(self.dir.as_raw_fd(), LOCK_UN) };
    }
}

/// A trash folder on the same filesystem as `p` (rename cannot cross filesystems):
/// the one in purgeon's cache folder, or else one next to `p` (only if it can be
/// remembered: a trash folder that nobody finishes would hide the space).
fn dir_for(p: &Path) -> io::Result<TrashDir> {
    let parent = p.parent().ok_or_else(|| io::Error::other("no parent"))?;
    let dev = fs::symlink_metadata(parent)?.dev();
    if let Some(t) = home_trash() {
        if let Ok(t) = TrashDir::ensure(&t) {
            if device(&t.fd).ok() == Some(dev) {
                return Ok(t);
            }
        }
    }
    let t = parent.join(MARK);
    register(&t)?;
    TrashDir::ensure(&t).inspect_err(|_| unregister(&t))
}

/// Rename `p` into a trash folder, in this delete's batch there. Returns where it is now.
pub fn move_in(p: &Path, batches: &mut Vec<Batch>) -> io::Result<Doomed> {
    let from = CString::new(p.as_os_str().as_bytes())?;
    let t = dir_for(p)?;
    let path = t.path.clone();
    let b = match batches.iter().position(|b| b.trash == path) {
        Some(i) => i,
        None => match Batch::new(t) {
            Ok(b) => {
                batches.push(b);
                batches.len() - 1
            }
            Err(e) => {
                tidy(&path);
                return Err(e);
            }
        },
    };
    let b = &batches[b];
    let name = SEQ.fetch_add(1, SeqCst).to_string();
    let to = Doomed {
        path: b.path.join(&name),
        dir: b.dir.clone(),
        name: CString::new(name)?,
    };
    // rename(2) moves a symlink itself, never what it points to.
    let dir = to.dir.as_raw_fd();
    sys(unsafe { renameat(flags::AT_FDCWD, from.as_ptr(), dir, to.name.as_ptr()) })?;
    Ok(to)
}

/// Remove a trash folder next to a project once it is empty.
pub fn tidy(d: &Path) {
    if Some(d) == home_trash().as_deref() {
        return;
    }
    let Ok(t) = TrashDir::open(d) else { return };
    if !t.entries().is_empty() {
        return;
    }
    unregister(d);
    let _ = unlink_at(&t.fd, &mark(), 0);
    for (name, is_dir) in t.list() {
        if !is_dir && name.as_bytes().starts_with(APPLE_DOUBLE) {
            let _ = unlink_at(&t.fd, &name, 0);
        }
    }
    if fs::remove_dir(d).is_err() && fs::symlink_metadata(d).is_ok() {
        // something was moved in just now: keep it a trash folder
        let _ = register(d);
        let _ = TrashDir::ensure(d);
    }
}

/// Delete `list` (entries of trash folders), big files first, unlocking read-only
/// folders when needed. `on` gets `Freed` (with `count`) and one `Deleted` per entry.
pub fn free(opts: &Arc<Opts>, list: &[Doomed], count: bool, mut on: impl FnMut(Event)) -> Ended {
    let how = RmMode {
        gone_ok: true,
        count,
    };
    let mut open: Vec<(usize, String)> = (0..list.len()).map(|i| (i, String::new())).collect();
    for attempt in 0..3 {
        if open.is_empty() {
            return Ended::Finished;
        }
        let ids: Vec<usize> = open.iter().map(|o| o.0).collect();
        let todo: Vec<Doomed> = ids.iter().map(|&i| list[i].clone()).collect();
        if attempt > 0 {
            todo.iter().for_each(|d| unlock(&d.dir, &d.name));
        }
        let mut failed: Vec<(usize, String)> = Vec::new();
        let mut pass = |start| {
            run_removal(opts, start, true, |ev| match ev {
                Event::Freed(k, b) if count => on(Event::Freed(ids[k], b)),
                Event::Deleted(k, Ok(())) => on(Event::Deleted(ids[k], Ok(()))),
                Event::Deleted(k, Err(e)) => failed.push((ids[k], e)),
                _ => {}
            })
        };
        if attempt == 0 && pass(Start::RemoveBig(todo.clone())) == Ended::UserLeft {
            return Ended::UserLeft;
        }
        if pass(Start::Remove(todo, how)) == Ended::UserLeft {
            return Ended::UserLeft;
        }
        open = failed;
    }
    for (i, e) in open {
        on(Event::Deleted(i, Err(e)));
    }
    Ended::Finished
}

/// `purgeon __reap [-j N] DIR...`
pub fn reaper(opts: &Opts, dirs: &[PathBuf]) -> io::Result<Command> {
    let exe = opts
        .exe
        .as_ref()
        .ok_or_else(|| io::Error::other("cannot find the purgeon program"))?;
    let mut c = Command::new(exe);
    c.arg("__reap");
    if opts.threads_set {
        c.arg("-j").arg(opts.threads.to_string());
    }
    c.args(dirs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            setsid();
            Ok(())
        });
    }
    Ok(c)
}

/// Start a detached reaper that outlives this process.
pub fn spawn_reaper(opts: &Opts, dirs: &[PathBuf]) -> io::Result<()> {
    let mut child = reaper(opts, dirs)?.spawn()?;
    // Reap the zombie if we are still around when it finishes (TUI).
    thread::spawn(move || child.wait());
    Ok(())
}

/// Finish what an earlier run left (e.g. after a reboot), in every trash folder we
/// know of, and say so when an earlier attempt could not free some of it.
pub fn resume_leftovers(opts: &Opts) {
    let mut dirs: Vec<PathBuf> = home_trash().into_iter().collect();
    if let Some(rd) = cache::dir().and_then(|d| fs::read_dir(d.join("trashes")).ok()) {
        for f in rd.flatten() {
            let Ok(b) = fs::read(f.path()) else { continue };
            let d = PathBuf::from(OsStr::from_bytes(&b));
            // Forget it when it is gone, but not when its whole disk is not mounted.
            if !d.exists() && d.parent().is_some_and(Path::exists) {
                let _ = fs::remove_file(f.path());
                continue;
            }
            dirs.push(d);
        }
    }
    let mut left: Vec<TrashDir> = dirs.iter().filter_map(|d| TrashDir::open(d).ok()).collect();
    left.retain(|t| {
        let empty = t.entries().is_empty();
        if empty {
            tidy(&t.path);
        }
        !empty
    });
    for t in &left {
        if let Some(why) = t.note().lines().find_map(|l| l.strip_prefix(STUCK)) {
            eprintln!(
                "purgeon: some deleted folders in {} still take up space ({why}); trying again",
                t.path.display()
            );
        }
    }
    // One reaper per trash folder is enough.
    left.retain(|t| {
        t.marker(O_RDONLY)
            .is_ok_and(|f| unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0)
    });
    if left.is_empty() {
        return;
    }
    let dirs: Vec<PathBuf> = left.into_iter().map(|t| t.path).collect();
    if let Err(e) = spawn_reaper(opts, &dirs) {
        eprintln!("purgeon: could not start freeing the space of deleted folders: {e}");
    }
}

/// Make directory `name` in `dir`, and every directory below it, writable again so its
/// entries can be unlinked. Only directories are touched (never files: they may have
/// other hard links), and symlinks are not followed.
fn unlock(dir: &Arc<OwnedFd>, name: &CStr) {
    let loc = Loc::child(dir, name.to_bytes());
    let fd = match open_dir(&loc) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // a directory we may not read (a file gives another error)
            let how = flags::AT_SYMLINK_NOFOLLOW;
            unsafe { fchmodat(dir.as_raw_fd(), name.as_ptr(), 0o700, how) };
            open_dir(&loc)
        }
        r => r,
    };
    let Ok(d) = fd.map(fs::File::from) else {
        return;
    };
    if let Ok(m) = d.metadata() {
        let mode = m.mode() & 0o7777 | 0o700;
        let _ = d.set_permissions(fs::Permissions::from_mode(mode));
    }
    let fd = Arc::new(OwnedFd::from(d));
    let mut dirs: Vec<CString> = Vec::new();
    {
        // freed before going deeper: it is big on macOS
        let mut buf = lister::Buf::new();
        let _ = lister::list_fd(&fd, &mut buf, Want::Names, |name, is_dir, _, _| {
            if is_dir {
                dirs.extend(CString::new(name));
            }
        });
    }
    dirs.iter().for_each(|n| unlock(&fd, n));
}

pub fn reap(opts: &Arc<Opts>) -> i32 {
    let mut code = 0;
    for d in &opts.paths {
        let Ok(lock) = TrashDir::open(d).and_then(|t| t.marker(O_RDONLY)) else {
            continue;
        };
        // One reaper at a time; it may be about to finish, so wait for our turn.
        unsafe { flock(lock.as_raw_fd(), LOCK_EX) };
        // It may have removed the folder, and a new one may be there by now.
        let Ok(t) = TrashDir::open(d) else { continue };
        let stuck = empty(opts, &t);
        // The next run tells the user when space could not be freed.
        let _ = t.set_note(&match &stuck {
            Some(why) => format!("{NOTE}{STUCK}{}\n", why.replace('\n', " ")),
            None => NOTE.to_string(),
        });
        if stuck.is_some() {
            code = 1;
        }
        tidy(d);
    }
    code
}

/// Delete everything in `t` until nothing is left that is ours to delete, or say what
/// is in the way.
fn empty(opts: &Arc<Opts>, t: &TrashDir) -> Option<String> {
    let mut stuck: Option<String> = None;
    while stuck.is_none() && t.marker(O_RDONLY).is_ok() {
        let mut mine: Vec<Doomed> = Vec::new();
        let mut locks: Vec<OwnedFd> = Vec::new();
        for (name, is_dir) in t.entries() {
            let e = t.entry(name);
            if !is_dir {
                match unlink_at(&e.dir, &e.name, 0) {
                    Err(err) if err.kind() != io::ErrorKind::NotFound => {
                        stuck.get_or_insert(format!("{}: {err}", e.path.display()));
                    }
                    _ => {}
                }
            } else if let Ok(lock) = claim(&e) {
                locks.extend(lock);
                mine.push(e); // otherwise another purgeon is emptying it
            }
        }
        if mine.is_empty() {
            break;
        }
        free(opts, &mine, false, |ev| {
            if let Event::Deleted(k, Err(e)) = ev {
                stuck.get_or_insert(format!("{}: {e}", mine[k].path.display()));
            }
        });
    }
    stuck
}

/// Runs `hook` between checking a trash folder and emptying it.
#[cfg(test)]
pub fn empty_after(opts: &Arc<Opts>, d: &Path, hook: impl FnOnce()) -> Option<String> {
    let t = TrashDir::open(d).unwrap();
    hook();
    let stuck = empty(opts, &t);
    let _ = t.set_note(NOTE);
    stuck
}
