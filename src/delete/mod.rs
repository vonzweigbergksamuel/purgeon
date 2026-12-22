//! Deleting: the last check of what may go, then move to the trash and free the space.

pub mod trash;
pub mod turns;
pub mod unlink;

use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::os::fd::OwnedFd;
use std::os::raw::c_int;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use crate::delete::unlink::RmMode;
use crate::dirfd::{open_dir, Loc};
use crate::event::Event;
use crate::options::Opts;
use crate::targets::Target;
use crate::walk::{is_checkout, start_search, Start};
use crate::worktree;

/// A folder to delete: its name in an open directory. Everything that deletes goes through
/// this open directory, so swapping a folder on the way there cannot redirect it.
#[derive(Clone)]
pub struct Doomed {
    pub dir: Arc<OwnedFd>,
    pub name: CString,
    /// where it is, for messages
    path: PathBuf,
}

impl Doomed {
    /// A folder that is deleted where it is.
    fn at(path: &Path) -> io::Result<Doomed> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::other("not deletable"));
        };
        Ok(Doomed {
            dir: Arc::new(open_dir(&Loc::root(parent))?),
            name: CString::new(name.as_bytes())?,
            path: path.to_path_buf(),
        })
    }
    pub fn loc(&self) -> Loc {
        Loc::child(&self.dir, self.name.as_bytes())
    }
}

/// Set when the user wants to leave (Ctrl-C, closed terminal, `q` in the TUI): stop
/// waiting and hand what is in the trash over to the background reaper.
pub static LEAVE: AtomicBool = AtomicBool::new(false);

/// Ctrl-C / SIGTERM / SIGHUP set `LEAVE`. A second Ctrl-C ends the program right away. The
/// others may arrive twice for one event (from the group and from a parent that passes them
/// on), so repeats do not interrupt the handover.
pub fn leave_on_signals() {
    extern "C" {
        fn signal(sig: c_int, handler: usize) -> usize;
    }
    const SIG_DFL: usize = 0;
    const SIG_IGN: usize = 1;
    const SIGINT: c_int = 2;
    extern "C" fn on_signal(sig: c_int) {
        LEAVE.store(true, SeqCst);
        if sig == SIGINT {
            unsafe { signal(sig, SIG_DFL) };
        }
    }
    for sig in [1, SIGINT, 15] {
        let h: extern "C" fn(c_int) = on_signal;
        unsafe {
            if signal(sig, h as usize) == SIG_IGN {
                signal(sig, SIG_IGN); // e.g. started with nohup
            }
        }
    }
}

#[derive(PartialEq)]
pub enum Ended {
    Finished,
    /// The user left first: some of it is not done.
    UserLeft,
}

/// Run a removal to its end, passing on every event. With `can_leave` it stops when the
/// user leaves, and does not even start when they already have.
fn run_removal(
    opts: &Arc<Opts>,
    start: Start,
    can_leave: bool,
    mut on: impl FnMut(Event),
) -> Ended {
    let left = || can_leave && LEAVE.load(SeqCst);
    if left() {
        return Ended::UserLeft;
    }
    let (tx, rx) = channel();
    start_search(opts.clone(), tx, start);
    loop {
        if left() {
            return Ended::UserLeft;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::ScanDone(_)) | Err(RecvTimeoutError::Disconnected) => return Ended::Finished,
            Ok(ev) => on(ev),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Why a folder may be deleted, and so what must still hold right before it goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Grounds {
    /// a build folder: named like a TARGET whose rules hold, and not a git checkout
    Target,
    /// `delete --force`: any real directory
    AnyDir,
    /// A linked git worktree. `agreed`: the unsaved work that the user was told about, and
    /// agreed to lose. Any other unsaved work keeps it.
    Worktree { agreed: Option<String> },
}

/// A folder to delete. It carries its own grounds, so no caller can forget to check it.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub path: PathBuf,
    pub grounds: Grounds,
}

/// Delete the folders of `requests`. Each folder is first renamed into a trash folder on the same
/// filesystem: all or nothing, so a project never ends up with half a folder. Then its
/// space is freed, here (reporting progress) or by a detached background process
/// (`--background`, or when the user leaves). Folders that cannot be moved are deleted
/// in place. `on` gets any number of `Freed`, then one `Deleted` or `Pending` per request.
///
/// `stop_in_place`: Ctrl-C also stops deletes in place, which nothing can take over. (In the
/// TUI, `q` waits for them instead.)
pub fn delete_paths(
    opts: &Arc<Opts>,
    requests: &[Request],
    stop_in_place: bool,
    on: &mut dyn FnMut(Event),
) {
    let mut in_place: Vec<usize> = Vec::new();
    let mut in_place_trees: HashMap<usize, worktree::Worktree> = HashMap::new();
    let mut ids: Vec<usize> = Vec::new();
    let mut entries: Vec<Doomed> = Vec::new();
    let mut batches: Vec<trash::Batch> = Vec::new();
    for (i, r) in requests.iter().enumerate() {
        let p = &r.path;
        // Results may come from an index or a scan that ran a while ago (TUI): check each
        // folder again right before it goes.
        let checked = match LEAVE.load(SeqCst) {
            true => Err("interrupted, not deleted".to_string()),
            false => check_deletable(opts, r).map_err(|e| e.changed()),
        };
        let tree = match checked {
            Ok(tree) => tree,
            Err(why) => {
                on(Event::Deleted(i, Err(format!("{}: {why}", p.display()))));
                continue;
            }
        };
        match trash::move_in(p, &mut batches) {
            Ok(entry) => {
                ids.push(i);
                entries.push(entry);
                tree.iter().for_each(worktree::forget);
            }
            Err(_) => {
                in_place.push(i);
                in_place_trees.extend(tree.map(|w| (i, w)));
            }
        }
    }
    let trash_dirs: Vec<PathBuf> = batches.iter().map(|b| b.trash.clone()).collect();
    let mut open: BTreeSet<usize> = ids.iter().copied().collect();
    let mut hand_over = opts.background;
    if !hand_over {
        let ended = trash::free(opts, &entries, true, |ev| match ev {
            Event::Freed(k, b) => on(Event::Freed(ids[k], b)),
            Event::Deleted(k, r) => {
                open.remove(&ids[k]);
                let r = r.map_err(|e| {
                    format!(
                        "{}: moved to {}, but its space could not be freed: {e}",
                        requests[ids[k]].path.display(),
                        entries[k].path.display()
                    )
                });
                on(Event::Deleted(ids[k], r));
            }
            _ => {}
        });
        hand_over = ended == Ended::UserLeft;
    }
    drop(batches); // releases the locks, so a background reaper may take the entries
    if hand_over && !open.is_empty() {
        match trash::spawn_reaper(opts, &trash_dirs) {
            Ok(()) => open.iter().for_each(|&i| on(Event::Pending(i))),
            Err(e) => open.iter().for_each(|&i| {
                let why = format!(
                    "{}: moved to the trash, but the background process that frees its space \
                     could not start ({e}); the next purgeon run tries again",
                    requests[i].path.display()
                );
                on(Event::Deleted(i, Err(why)));
            }),
        }
    } else {
        trash_dirs.iter().for_each(|d| trash::tidy(d));
    }
    let mut slow: Vec<Doomed> = Vec::new();
    in_place.retain(|&i| match Doomed::at(&requests[i].path) {
        Ok(d) => {
            slow.push(d);
            true
        }
        Err(e) => {
            on(Event::Deleted(
                i,
                Err(format!("{}: {e}", requests[i].path.display())),
            ));
            false
        }
    });
    if in_place.is_empty() {
        return;
    }
    let mut open: BTreeSet<usize> = in_place.iter().copied().collect();
    let how = RmMode {
        gone_ok: false,
        count: true,
    };
    let start = Start::Remove(slow, how);
    let started = !(stop_in_place && LEAVE.load(SeqCst));
    run_removal(opts, start, stop_in_place, |ev| match ev {
        Event::Freed(k, b) => on(Event::Freed(in_place[k], b)),
        Event::Deleted(k, r) => {
            let i = in_place[k];
            open.remove(&i);
            in_place_trees
                .get(&i)
                .iter()
                .for_each(|w| worktree::forget(w));
            on(Event::Deleted(
                i,
                r.map_err(|e| format!("{}: {e}", requests[i].path.display())),
            ));
        }
        _ => {}
    });
    for i in open {
        let what = match started {
            true => "interrupted while deleting",
            false => "interrupted, not deleted",
        };
        let why = format!("{}: {what}", requests[i].path.display());
        on(Event::Deleted(i, Err(why)));
    }
}

/// Why a folder may not be deleted.
pub enum NotDeletable<'a> {
    Missing(io::Error),
    Symlink,
    NotDir,
    NotTarget,
    RulesFail(&'a Target),
    Checkout,
    /// a git worktree that must stay
    Kept(String),
}

impl NotDeletable<'_> {
    /// For the last check before deleting, of a folder that was fine earlier.
    pub fn changed(&self) -> String {
        match self {
            Self::NotTarget | Self::RulesFail(_) => "no longer looks like a build folder".into(),
            _ => self.to_string(),
        }
    }
}

impl std::fmt::Display for NotDeletable<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Missing(e) => write!(f, "cannot access: {e}"),
            Self::Symlink => write!(f, "is a symlink"),
            Self::NotDir => write!(f, "not a directory"),
            Self::NotTarget => write!(f, "not one of the targets"),
            Self::RulesFail(t) => {
                write!(
                    f,
                    "does not look like a build folder: needs {}",
                    t.describe()
                )
            }
            Self::Checkout => write!(f, "is a git checkout, not a build folder"),
            Self::Kept(why) => write!(f, "{why}"),
        }
    }
}

/// The one check of what may be deleted: a real directory (never a symlink) whose
/// grounds still hold. A worktree is returned, for git to be told that it is gone.
pub fn check_deletable<'a>(
    opts: &'a Arc<Opts>,
    r: &Request,
) -> Result<Option<worktree::Worktree>, NotDeletable<'a>> {
    let p = &r.path;
    let m = fs::symlink_metadata(p).map_err(NotDeletable::Missing)?;
    if m.file_type().is_symlink() {
        return Err(NotDeletable::Symlink);
    }
    if !m.is_dir() {
        return Err(NotDeletable::NotDir);
    }
    match &r.grounds {
        Grounds::AnyDir => Ok(None),
        Grounds::Worktree { agreed } => worktree::check(opts, p, agreed.as_deref())
            .map(Some)
            .map_err(NotDeletable::Kept),
        Grounds::Target => {
            let name = p.file_name().map(|n| n.as_bytes()).unwrap_or_default();
            match opts.targets.iter().find(|t| t.name == name) {
                None => Err(NotDeletable::NotTarget),
                Some(t) if !t.matches(p) => Err(NotDeletable::RulesFail(t)),
                Some(_) if is_checkout(p) => Err(NotDeletable::Checkout),
                Some(_) => Ok(None),
            }
        }
    }
}
