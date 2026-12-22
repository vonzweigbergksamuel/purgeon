//! The walker: one shared work queue, depth-first, on all cores. It searches, measures and
//! runs the deletes of `delete::unlink`.

use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use std::{fs, io, thread};

use crate::delete::turns::Turns;
use crate::delete::unlink::{remove, remove_big, RmMode, RmNode, RmTree};
use crate::delete::{trash, Doomed};
use crate::dirfd::{open_dir, Loc};
use crate::event::Event;
use crate::lister::Want;
use crate::options::Opts;
use crate::risk::{library_store, sensitive_dir};
use crate::{cache, index, lister};

pub struct Found {
    id: usize,
    bytes: AtomicU64,
    pending: AtomicUsize,
}

pub enum Job {
    Scan(PathBuf, Loc),
    /// Only see how new the newest file in this directory is.
    Look(PathBuf, Loc),
    Size(Arc<Found>, Loc),
    Remove(Arc<RmNode>),
    /// First pass of the reaper: unlink only the big files below this directory.
    Big(usize, Loc),
}

pub struct Shared {
    queue: Mutex<VecDeque<Job>>,
    cv: Condvar,
    outstanding: AtomicUsize,
    idle: AtomicUsize,
    next_id: AtomicUsize,
    pub tx: Sender<Event>,
    opts: Arc<Opts>,
    /// Folders already reported by an incremental scan: the walker skips them.
    known: HashSet<PathBuf>,
    /// per folder that is being deleted (by id): the turns of its disk
    turns: Vec<Arc<Turns>>,
}

impl Shared {
    fn push(&self, job: Job) {
        self.outstanding.fetch_add(1, SeqCst);
        self.queue.lock().unwrap().push_back(job);
        self.cv.notify_one();
    }

    fn finish_one(&self) {
        if self.outstanding.fetch_sub(1, SeqCst) == 1 {
            let _g = self.queue.lock().unwrap();
            self.cv.notify_all();
        }
    }

    /// New work goes on the worker's private stack (no locking);
    /// it is shared only when some other worker is idle.
    pub fn spawn(&self, job: Job, local: &mut Vec<Job>) {
        self.outstanding.fetch_add(1, SeqCst);
        local.push(job);
    }

    /// Give away the oldest half of the local stack (the biggest subtrees) if anyone is starving.
    fn share(&self, local: &mut Vec<Job>) {
        if local.len() > 1 && self.idle.load(Relaxed) > 0 {
            let n = local.len() / 2;
            let mut q = self.queue.lock().unwrap();
            q.extend(local.drain(..n));
            drop(q);
            self.cv.notify_all();
        }
    }
}

fn worker(sh: Arc<Shared>) {
    let mut buf = lister::Buf::new();
    let mut local: Vec<Job> = Vec::new();
    loop {
        let job = match local.pop() {
            Some(j) => j,
            None => {
                let mut q = sh.queue.lock().unwrap();
                loop {
                    if let Some(j) = q.pop_back() {
                        break j;
                    }
                    if sh.outstanding.load(SeqCst) == 0 {
                        return;
                    }
                    sh.idle.fetch_add(1, SeqCst);
                    q = sh.cv.wait(q).unwrap();
                    sh.idle.fetch_sub(1, SeqCst);
                }
            }
        };
        match job {
            Job::Scan(dir, loc) => scan(&sh, &dir, loc, &mut buf, &mut local),
            Job::Look(dir, loc) => {
                let mut newest = 0;
                if let Ok(fd) = open_dir(&loc) {
                    let _ = lister::list_fd(&fd, &mut buf, Want::Times, |name, is_dir, _, t| {
                        newest = newest.max(file_time(name, is_dir, t));
                    });
                }
                report_change(&sh, &dir, newest);
            }
            Job::Size(found, loc) => size(&sh, found, loc, &mut buf, &mut local),
            Job::Remove(node) => {
                let _turn = sh.turns[node.tree.id].take();
                remove(&sh, node, &mut buf, &mut local)
            }
            Job::Big(id, loc) => {
                let _turn = sh.turns[id].take();
                remove_big(&sh, id, loc, &mut buf, &mut local)
            }
        }
        sh.finish_one();
        sh.share(&mut local);
    }
}

/// When an entry says that somebody worked here. Finder writes a .DS_Store just for looking.
fn file_time(name: &[u8], is_dir: bool, mtime: u64) -> u64 {
    match is_dir || name == b".DS_Store" {
        true => 0,
        false => mtime,
    }
}

fn report_change(sh: &Shared, dir: &Path, newest: u64) {
    if sh.opts.ages && newest > 0 {
        let _ = sh.tx.send(Event::Changed(dir.to_path_buf(), newest));
    }
}

pub fn scan(sh: &Shared, dir: &Path, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let o = &sh.opts;
    let fd = match open_dir(&loc) {
        Ok(fd) => fd,
        Err(e) => {
            if o.worktrees && e.kind() == io::ErrorKind::PermissionDenied {
                let _ = sh.tx.send(Event::Closed);
            }
            return;
        }
    };
    drop(loc);
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut repo = false;
    let mut newest = 0;
    let want = match o.ages {
        true => Want::Times,
        false => Want::Names,
    };
    let _ = lister::list_fd(&fd, buf, want, |name, is_dir, _, t| {
        repo |= name == b".git";
        newest = newest.max(file_time(name, is_dir, t));
        if is_dir {
            names.push(name.to_vec());
        }
    });
    report_change(sh, dir, newest);
    if repo && (o.worktrees || o.ages) {
        let _ = sh.tx.send(Event::Repo(dir.to_path_buf()));
    }
    // Classified after the listing: rules may have to look at the disk.
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    let mut hits: Vec<Vec<u8>> = Vec::new();
    for name in names {
        match classify(o, dir, &name) {
            Class::Skip => {}
            Class::Found => hits.push(name),
            Class::Enter => subdirs.push(name),
        }
    }
    if hits.is_empty() && subdirs.is_empty() {
        return;
    }
    let fd = Arc::new(fd);
    for name in hits {
        let path = dir.join(OsStr::from_bytes(&name));
        if !sh.known.is_empty() && sh.known.contains(&path) {
            continue; // reported by the incremental scan already
        }
        let id = sh.next_id.fetch_add(1, SeqCst);
        let found = Arc::new(Found {
            id,
            bytes: AtomicU64::new(0),
            pending: AtomicUsize::new(1),
        });
        let sig = if o.no_size {
            0
        } else {
            cache::signature(&path)
        };
        let cached = o
            .cache
            .get(&path)
            .filter(|(s, _)| *s == sig && sig != 0)
            .map(|c| c.1);
        let _ = sh.tx.send(Event::Found(id, path, sig));
        if o.no_size {
            let _ = sh.tx.send(Event::Sized(id, 0));
        } else if let Some(bytes) = cached {
            let _ = sh.tx.send(Event::Sized(id, bytes));
        } else {
            sh.push(Job::Size(found, Loc::child(&fd, &name)));
        }
    }
    for name in subdirs {
        sh.spawn(
            Job::Scan(dir.join(OsStr::from_bytes(&name)), Loc::child(&fd, &name)),
            local,
        );
    }
}

#[derive(PartialEq)]
pub enum Class {
    /// neither reported nor entered
    Skip,
    /// a TARGET whose rules hold: reported, never entered
    Found,
    /// a normal folder: searched
    Enter,
}

/// What a scan does with directory `name` inside `parent`. The walker and the incremental
/// planner both ask this, so they cannot disagree. Every option used here must be part of
/// `index::fingerprint`.
pub fn classify(o: &Opts, parent: &Path, name: &[u8]) -> Class {
    if name == trash::MARK.as_bytes() || o.excludes.iter().any(|e| e == name) {
        return Class::Skip;
    }
    // A target whose rules fail is just a normal folder (npkill R21). So is a git checkout
    // that happens to be named like one: it is somebody's work, not the output of a build.
    if let Some(t) = o.targets.iter().find(|t| t.name == name) {
        let dir = parent.join(OsStr::from_bytes(name));
        if t.matches(&dir) && !is_checkout(&dir) {
            return Class::Found;
        }
    }
    let skip = (o.exclude_hidden && name.first() == Some(&b'.'))
        || o.ignored.iter().any(|e| e == name)
        || (!o.include_sensitive && sensitive_dir(o, parent, name));
    match skip {
        true => Class::Skip,
        false => Class::Enter,
    }
}

/// A git repository, worktree or submodule: a folder with a `.git` in it.
pub fn is_checkout(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// Would a full scan get into `dir`?
pub fn searched(o: &Opts, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(&o.root) else {
        return false;
    };
    let mut at = o.root.clone();
    rel.iter().all(|name| {
        let enter = classify(o, &at, name.as_bytes()) == Class::Enter;
        at.push(name);
        enter
    })
}

pub fn size(sh: &Shared, found: Arc<Found>, loc: Loc, buf: &mut lister::Buf, local: &mut Vec<Job>) {
    let mut sum = 0u64;
    let mut subdirs: Vec<Vec<u8>> = Vec::new();
    if let Ok(fd) = open_dir(&loc) {
        drop(loc);
        let _ = lister::list_fd(&fd, buf, Want::Sizes, |name, is_dir, alloc, _| {
            if is_dir {
                subdirs.push(name.to_vec());
            } else {
                sum += alloc;
            }
        });
        found.bytes.fetch_add(sum, Relaxed);
        if !subdirs.is_empty() {
            let fd = Arc::new(fd);
            found.pending.fetch_add(subdirs.len(), SeqCst);
            for name in subdirs {
                sh.spawn(Job::Size(found.clone(), Loc::child(&fd, &name)), local);
            }
        }
    }
    if found.pending.fetch_sub(1, SeqCst) == 1 {
        let _ = sh.tx.send(Event::Sized(found.id, found.bytes.load(SeqCst)));
    }
}

pub enum Start {
    /// Search below this directory for TARGET folders.
    Scan(PathBuf),
    /// Just measure these folders (ids = their index).
    Measure(Vec<PathBuf>),
    /// Delete these folders, all at once (ids = their index).
    Remove(Vec<Doomed>, RmMode),
    /// Unlink only the big files below these folders (the reaper's first pass).
    RemoveBig(Vec<Doomed>),
    /// Report what the change journal says is unchanged, and walk only what changed.
    Incremental(index::Plan),
}

/// Report a found folder (or queue its measurement), as `scan` does for a new hit.
fn report_hit(sh: &Shared, path: PathBuf, use_cache: bool) {
    let id = sh.next_id.fetch_add(1, SeqCst);
    let sig = cache::signature(&path);
    let cached = use_cache
        .then(|| sh.opts.cache.get(&path))
        .flatten()
        .filter(|(s, _)| *s == sig && sig != 0)
        .map(|c| c.1);
    let cached = if sh.opts.no_size { Some(0) } else { cached };
    let loc = Loc::root(&path);
    let _ = sh.tx.send(Event::Found(id, path, sig));
    match cached {
        Some(bytes) => {
            let _ = sh.tx.send(Event::Sized(id, bytes));
        }
        None => sh.push(Job::Size(
            Arc::new(Found {
                id,
                bytes: AtomicU64::new(0),
                pending: AtomicUsize::new(1),
            }),
            loc,
        )),
    }
}

pub fn start_search(opts: Arc<Opts>, tx: Sender<Event>, start: Start) {
    let (threads, turns) = match &start {
        Start::Remove(list, _) | Start::RemoveBig(list) => {
            let n = opts.delete_threads();
            let turns = list.iter().map(|d| Turns::on_disk_of(&d.dir, n));
            (n, turns.collect())
        }
        _ => (opts.threads, Vec::new()),
    };
    let known: HashSet<PathBuf> = match &start {
        Start::Incremental(p) => p
            .known
            .iter()
            .map(|k| k.0.clone())
            .chain(p.resize.iter().cloned())
            .chain(p.new_hits.iter().cloned())
            .collect(),
        _ => HashSet::new(),
    };
    let sh = Arc::new(Shared {
        queue: Mutex::new(VecDeque::new()),
        cv: Condvar::new(),
        outstanding: AtomicUsize::new(0),
        idle: AtomicUsize::new(0),
        next_id: AtomicUsize::new(0),
        tx: tx.clone(),
        opts: opts.clone(),
        known,
        turns,
    });
    if matches!(start, Start::Scan(_) | Start::Incremental(_)) {
        if let Some(store) = library_store(&opts) {
            report_hit(&sh, store, true);
        }
    }
    match start {
        Start::Incremental(plan) => {
            for (path, e) in plan.known {
                let id = sh.next_id.fetch_add(1, SeqCst);
                let _ = tx.send(Event::Found(id, path.clone(), e.sig));
                let _ = tx.send(Event::Known(id, path, e.sig, e.bytes, e.mtime));
            }
            // Something changed inside these: measure again, never from the size cache.
            for path in plan.resize {
                report_hit(&sh, path, false);
            }
            for path in plan.new_hits {
                report_hit(&sh, path, true);
            }
            for dir in plan.deep {
                let loc = Loc::root(&dir);
                sh.push(Job::Scan(dir, loc));
            }
            for dir in plan.look {
                let loc = Loc::root(&dir);
                sh.push(Job::Look(dir, loc));
            }
        }
        Start::Scan(root) => {
            let loc = Loc::root(&root);
            sh.push(Job::Scan(root, loc))
        }
        Start::Remove(list, how) => {
            for (id, d) in list.into_iter().enumerate() {
                let node = Arc::new(RmNode {
                    parent_fd: d.dir,
                    name: d.name,
                    pending: AtomicUsize::new(1),
                    up: None,
                    tree: Arc::new(RmTree {
                        id,
                        error: Mutex::new(None),
                        how,
                    }),
                });
                sh.push(Job::Remove(node));
            }
        }
        Start::RemoveBig(list) => {
            for (id, d) in list.iter().enumerate() {
                sh.push(Job::Big(id, d.loc()));
            }
        }
        Start::Measure(paths) => {
            sh.next_id.store(paths.len(), SeqCst);
            for (id, path) in paths.into_iter().enumerate() {
                let found = Arc::new(Found {
                    id,
                    bytes: AtomicU64::new(0),
                    pending: AtomicUsize::new(1),
                });
                sh.push(Job::Size(found, Loc::root(&path)));
            }
        }
    }
    let t0 = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let sh = sh.clone();
            thread::spawn(move || worker(sh))
        })
        .collect();
    thread::spawn(move || {
        for h in handles {
            let _ = h.join();
        }
        let _ = tx.send(Event::ScanDone(t0.elapsed()));
    });
}
