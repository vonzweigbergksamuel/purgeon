//! The jobs of the walker that delete: one directory each.

use std::ffi::CString;
use std::io;
use std::os::fd::OwnedFd;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};

use crate::dirfd::{open_dir, unlink_at, Loc, AT_REMOVEDIR};
use crate::event::Event;
use crate::lister::{self, Want};
use crate::walk::{Job, Shared};

/// One directory being deleted. It is removed (rmdir) once all of its children are gone.
pub struct RmNode {
    /// fd of the directory that contains this one, and this one's name in it.
    pub parent_fd: Arc<OwnedFd>,
    pub name: CString,
    /// children still being deleted + 1 for "my own files are not unlinked yet"
    pub pending: AtomicUsize,
    pub up: Option<Arc<RmNode>>,
    pub tree: Arc<RmTree>,
}

pub struct RmTree {
    pub id: usize,
    pub error: Mutex<Option<String>>,
    pub how: RmMode,
}

#[derive(Clone, Copy)]
pub struct RmMode {
    /// Something already being gone is fine (trash: another purgeon may be helping).
    pub gone_ok: bool,
    /// Report the bytes of the files that were deleted (`Event::Freed`).
    pub count: bool,
}

impl RmTree {
    fn fail(&self, what: &[u8], e: io::Error) {
        if self.how.gone_ok && e.kind() == io::ErrorKind::NotFound {
            return;
        }
        self.error
            .lock()
            .unwrap()
            .get_or_insert_with(|| format!("{}: {e}", String::from_utf8_lossy(what)));
    }
}

/// Files at least this big go first when the trash is emptied.
const BIG_FILE: u64 = 256 * 1024;

/// Unlink the big files of one directory and queue its subdirectories. In real installs
/// half of the bytes sit in well under 1 % of the files, so this gives most of the space
/// back long before every small file is unlinked. Errors are left to the full pass.
/// Same safety as `remove`: opened with O_NOFOLLOW relative to the parent, links not followed.
pub fn remove_big(sh: &Shared, id: usize, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let Ok(fd) = open_dir(&loc) else {
        return;
    };
    drop(loc);
    let mut big: Vec<(CString, u64)> = Vec::new();
    let mut dirs: Vec<Vec<u8>> = Vec::new();
    let _ = lister::list_fd(&fd, buf, Want::Sizes, |name, is_dir, alloc, _| {
        if is_dir {
            dirs.push(name.to_vec());
        } else if alloc >= BIG_FILE {
            big.extend(CString::new(name).map(|c| (c, alloc)));
        }
    });
    for (f, bytes) in &big {
        if unlink_at(&fd, f, 0).is_ok() {
            let _ = sh.tx.send(Event::Freed(id, *bytes));
        }
    }
    if !dirs.is_empty() {
        let fd = Arc::new(fd);
        for d in dirs {
            sh.spawn(Job::Big(id, Loc::child(&fd, &d)), local);
        }
    }
}

/// Delete one directory: unlink its files, queue its subdirectories, rmdir when they are done.
/// Opening uses O_NOFOLLOW relative to the parent fd, and symlinks are unlinked, never followed.
pub fn remove(sh: &Shared, node: Arc<RmNode>, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let loc = Loc {
        parent: Some(node.parent_fd.clone()),
        name: node.name.clone(),
    };
    match open_dir(&loc) {
        Err(e) => node.tree.fail(node.name.as_bytes(), e),
        Ok(fd) => {
            let count = node.tree.how.count;
            let mut files: Vec<(CString, u64)> = Vec::new();
            let mut dirs: Vec<CString> = Vec::new();
            let want = if count { Want::Sizes } else { Want::Names };
            if let Err(e) = lister::list_fd(&fd, buf, want, |name, is_dir, alloc, _| {
                if let Ok(c) = CString::new(name) {
                    if is_dir {
                        dirs.push(c)
                    } else {
                        files.push((c, alloc))
                    }
                }
            }) {
                node.tree.fail(node.name.as_bytes(), e);
            }
            let mut freed = 0;
            for (f, bytes) in &files {
                match unlink_at(&fd, f, 0) {
                    Ok(()) => freed += bytes,
                    Err(e) => node.tree.fail(f.as_bytes(), e),
                }
            }
            if count && freed > 0 {
                let _ = sh.tx.send(Event::Freed(node.tree.id, freed));
            }
            if !dirs.is_empty() {
                let fd = Arc::new(fd);
                node.pending.fetch_add(dirs.len(), SeqCst);
                for d in dirs {
                    let child = Arc::new(RmNode {
                        parent_fd: fd.clone(),
                        name: d,
                        pending: AtomicUsize::new(1),
                        up: Some(node.clone()),
                        tree: node.tree.clone(),
                    });
                    sh.spawn(Job::Remove(child), local);
                }
            }
        }
    }
    rm_finish(sh, node);
}

fn rm_finish(sh: &Shared, node: Arc<RmNode>) {
    let mut node = node;
    loop {
        if node.pending.fetch_sub(1, SeqCst) != 1 {
            return;
        }
        if let Err(e) = unlink_at(&node.parent_fd, &node.name, AT_REMOVEDIR) {
            node.tree.fail(node.name.as_bytes(), e);
        }
        match &node.up {
            Some(up) => {
                let up = up.clone();
                node = up;
            }
            None => {
                let err = node.tree.error.lock().unwrap().take();
                let _ = sh
                    .tx
                    .send(Event::Deleted(node.tree.id, err.map_or(Ok(()), Err)));
                return;
            }
        }
    }
}
