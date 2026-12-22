//! Linked git worktrees (`git worktree add`). Unlike a build folder, one can hold work that
//! is nowhere else, so each is checked with git, and again right before it is deleted.
//! Known by git's own link in both directions, never by name. The main checkout and locked
//! worktrees are never offered.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::{fs, thread};

use crate::event::Event;
use crate::options::{base_opts, Opts};
use crate::project::Ages;
use crate::targets::profile_targets;
use crate::walk::{start_search, Start};

#[derive(Clone, Debug, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    /// the repository it belongs to (its `.git` folder)
    pub repo: PathBuf,
    /// None = on no branch (detached)
    pub branch: Option<String>,
    /// when something was last committed, checked out or staged in it
    pub mtime: Option<u64>,
}

/// Would deleting a worktree lose work?
#[derive(Clone, Debug, PartialEq)]
pub enum Work {
    Checking,
    /// `unsaved` has found nothing
    Saved,
    /// what would be lost, or why nobody can tell
    Unsaved(String),
}

/// The path in a file such as `.git` ("gitdir: PATH"), relative to that file.
fn pointer(file: &Path, prefix: &str) -> Option<PathBuf> {
    if !fs::symlink_metadata(file).ok()?.is_file() {
        return None;
    }
    let bytes = fs::read(file).ok()?;
    let line = bytes.strip_prefix(prefix.as_bytes())?;
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    Some(file.parent()?.join(OsStr::from_bytes(line)))
}

/// The linked worktree at `dir`, if it is one that may be deleted.
pub fn at(dir: &Path) -> Option<Worktree> {
    if !fs::symlink_metadata(dir).ok()?.is_dir() {
        return None;
    }
    let link = dir.join(".git");
    let admin = fs::canonicalize(pointer(&link, "gitdir: ")?).ok()?;
    let all = admin.parent()?;
    let back = fs::canonicalize(pointer(&admin.join("gitdir"), "")?).ok()?;
    if all.file_name()? != "worktrees"
        || back != fs::canonicalize(&link).ok()?
        || fs::symlink_metadata(admin.join("locked")).is_ok()
    {
        return None;
    }
    // A locked one inside would go along.
    let real = back.parent()?;
    let inside = |w: &Linked| w.locked && w.dir != real && w.dir.starts_with(real);
    if linked(all.parent()?).iter().any(inside) {
        return None;
    }
    let head = fs::read_to_string(admin.join("HEAD")).ok()?;
    Some(Worktree {
        path: dir.to_path_buf(),
        repo: all.parent()?.to_path_buf(),
        branch: head
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(str::to_string),
        mtime: mtime(dir).max(activity(dir)),
    })
}

fn mtime(p: &Path) -> Option<u64> {
    let t = fs::metadata(p).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
}

/// When something was last committed, checked out or staged in the checkout at `dir`.
pub fn activity(dir: &Path) -> Option<u64> {
    let git = dir.join(".git");
    let git = pointer(&git, "gitdir: ").unwrap_or(git);
    let files = ["HEAD", "index", "logs/HEAD"];
    files.iter().filter_map(|f| mtime(&git.join(f))).max()
}

/// A worktree as its repository knows it.
struct Linked {
    dir: PathBuf,
    locked: bool,
}

/// The worktrees of the repository `git` (its `.git` folder) that exist.
fn linked(git: &Path) -> Vec<Linked> {
    let entries = fs::read_dir(git.join("worktrees"));
    let entries = entries.into_iter().flatten().flatten().map(|e| e.path());
    let known = |admin: PathBuf| {
        let link = pointer(&admin.join("gitdir"), "")?;
        Some(Linked {
            dir: fs::canonicalize(link.parent()?).ok()?,
            locked: fs::symlink_metadata(admin.join("locked")).is_ok(),
        })
    };
    entries.filter_map(known).collect()
}

/// The worktrees below the root that belong to `repos` (folders with a `.git` in them).
pub fn find(o: &Opts, repos: &BTreeSet<PathBuf>) -> Vec<Worktree> {
    let mut gits: BTreeSet<PathBuf> = BTreeSet::new();
    for dir in repos {
        let git = dir.join(".git");
        let git = pointer(&git, "gitdir: ").unwrap_or(git);
        let Ok(git) = fs::canonicalize(git) else {
            continue;
        };
        gits.insert(match git.parent() {
            // `dir` is a worktree itself
            Some(p) if p.file_name() == Some(OsStr::new("worktrees")) => {
                p.parent().unwrap_or(p).to_path_buf()
            }
            _ => git,
        });
    }
    let mut found: BTreeMap<PathBuf, Worktree> = BTreeMap::new();
    for git in &gits {
        for Linked { dir, .. } in linked(git) {
            let wanted = dir.strip_prefix(&o.root).is_ok_and(|rel| {
                let excluded = |c: &OsStr| {
                    let hidden = o.exclude_hidden && c.as_bytes().starts_with(b".");
                    hidden || o.excludes.iter().any(|e| e == c.as_bytes())
                };
                !rel.as_os_str().is_empty() && !rel.iter().any(excluded)
            });
            if let Some(w) = wanted.then(|| at(&dir)).flatten() {
                found.insert(dir, w);
            }
        }
    }
    found.into_values().collect()
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut c = Command::new("git");
    for (var, _) in std::env::vars_os() {
        if var.as_bytes().starts_with(b"GIT_") {
            c.env_remove(var); // it may point at another repository
        }
    }
    let out = c
        .arg("-C")
        .arg(dir)
        // Looking must not write to the repository, start its helpers, or fetch what a
        // partial clone lacks (see also `brings_commands`).
        .args(["-c", "core.fsmonitor=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Does the repository's own configuration define filters? `git status` runs those, and
/// the configuration may have come with an unpacked archive: looking at folders must not
/// run commands from them. The user's own filters (git-lfs) are fine. None = cannot tell.
fn brings_commands(dir: &Path) -> Option<bool> {
    let all = git(dir, &["config", "--show-scope", "-z", "--list"])?;
    let mut parts = all.split('\0');
    while let (Some(scope), Some(entry)) = (parts.next(), parts.next()) {
        let key = entry.split('\n').next().unwrap_or_default();
        let filter = key.starts_with("filter.")
            && [".clean", ".smudge", ".process"]
                .iter()
                .any(|e| key.ends_with(e));
        if filter && !matches!(scope, "system" | "global") {
            return Some(true);
        }
    }
    Some(false)
}

/// Other repositories and worktrees inside `w`. git says nothing about those in ignored
/// folders, where agents like to put worktrees, so this looks everywhere, whatever the
/// scan was told to leave out. Only build folders are skipped: some package managers keep
/// checkouts in them. None = a folder cannot be read.
fn repos_inside(w: &Worktree) -> Option<usize> {
    let dir = fs::canonicalize(&w.path).ok()?;
    let mut o = base_opts(false);
    o.root = dir.clone();
    // whatever is searched for now, so that every command gives the same answer
    o.targets = profile_targets("all").unwrap();
    o.include_sensitive = true;
    o.no_size = true;
    o.worktrees = true;
    o.threads = 2;
    let (tx, rx) = channel();
    start_search(Arc::new(o), tx, Start::Scan(dir.clone()));
    let mut found: BTreeSet<PathBuf> = linked(&w.repo)
        .into_iter()
        .map(|l| l.dir)
        .filter(|d| d.starts_with(&dir))
        .collect();
    for ev in rx {
        match ev {
            Event::Repo(d) => drop(found.insert(d)),
            Event::Closed => return None,
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    found.remove(&dir);
    Some(found.len())
}

/// What deleting `w` would lose. Anything unclear counts. None = nothing. The scan and
/// the last check both ask this, so they cannot disagree.
pub fn unsaved(w: &Worktree) -> Option<String> {
    let dir = &w.path;
    let mut lost: Vec<String> = Vec::new();
    let mut count = |n: usize, one: &str, many: &str| match n {
        0 => {}
        1 => lost.push(format!("1 {one}")),
        _ => lost.push(format!("{n} {many}")),
    };
    match repos_inside(w) {
        Some(n) => count(
            n,
            "other git repository inside",
            "other git repositories inside",
        ),
        None => return Some("a folder in it cannot be read".into()),
    }
    let admin = pointer(&dir.join(".git"), "gitdir: ");
    let busy = [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
    ];
    let busy = |admin: &PathBuf| busy.iter().any(|f| admin.join(f).exists());
    match brings_commands(dir) {
        Some(false) => {}
        Some(true) => {
            return Some("not checked: its repository has filter commands of its own".into())
        }
        None => return Some("git could not check it".into()),
    }
    let status = [
        "status",
        "--porcelain",
        "--untracked-files=all",
        // A submodule that is checked out was counted above. git would start another
        // git in it, with the configuration found there.
        "--ignore-submodules=dirty",
    ];
    // A branch stays in the repository. Commits on no branch go with the worktree.
    let alone = [
        "rev-list",
        "--count",
        "HEAD",
        "--not",
        "--branches",
        "--remotes",
        "--tags",
    ];
    let changes = git(dir, &status).map(|s| s.lines().count());
    let alone = git(dir, &alone).and_then(|n| n.trim().parse::<usize>().ok());
    let (Some(changes), Some(alone)) = (changes, alone) else {
        return Some("git could not check it".into());
    };
    count(changes, "file not committed", "files not committed");
    count(alone, "commit on no branch", "commits on no branch");
    if admin.as_ref().is_none_or(busy) {
        lost.push("in the middle of a merge or rebase".into());
    }
    (!lost.is_empty()).then(|| lost.join(", "))
}

/// The last check, right before `dir` is deleted. `agreed`: see `Grounds::Worktree`.
pub fn check(dir: &Path, agreed: Option<&str>) -> Result<Worktree, String> {
    let w = at(dir).ok_or("no longer a worktree that can be deleted")?;
    match unsaved(&w) {
        None => Ok(w),
        Some(now) if agreed == Some(now.as_str()) => Ok(w),
        Some(now) => Err(format!("kept, it has unsaved work now: {now}")),
    }
}

/// Tell git that a deleted worktree is gone, so its branch can be checked out again.
/// Not important when it fails: `git worktree prune` does the same.
pub fn forget(w: &Worktree) {
    if fs::symlink_metadata(&w.path).is_ok() {
        return;
    }
    if let Some(path) = w.path.to_str() {
        git(&w.repo, &["worktree", "remove", "--force", path]);
    }
}

/// Find, measure and check worktrees, with ids from `first_id`. Sends `Worktree`, then
/// `Known` and `Checked` for each, and returns when all are done.
pub fn report(
    opts: &Arc<Opts>,
    repos: &BTreeSet<PathBuf>,
    ages: &mut Ages,
    first_id: usize,
    tx: &Sender<Event>,
) {
    let mut found = find(opts, repos);
    for w in &mut found {
        ages.add_repo(&w.path); // it may be in a folder that is not searched
        w.mtime = ages.of(&w.path, w.mtime);
    }
    for (i, w) in found.iter().enumerate() {
        let _ = tx.send(Event::Worktree(first_id + i, w.clone()));
    }
    let known = |i: usize, bytes| {
        let w = &found[i];
        let _ = tx.send(Event::Known(
            first_id + i,
            w.path.clone(),
            0,
            bytes,
            w.mtime,
        ));
    };
    let next = AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..found.len().min(4) {
            let (tx, found, next) = (tx.clone(), &found, &next);
            s.spawn(move || {
                while let Some((i, w)) = {
                    let i = next.fetch_add(1, SeqCst);
                    found.get(i).map(|w| (i, w))
                } {
                    let work = unsaved(w).map_or(Work::Saved, Work::Unsaved);
                    let _ = tx.send(Event::Checked(first_id + i, work));
                }
            });
        }
        if opts.no_size {
            (0..found.len()).for_each(|i| known(i, 0));
        } else if !found.is_empty() {
            let (mtx, mrx) = channel();
            let paths = found.iter().map(|w| w.path.clone()).collect();
            start_search(opts.clone(), mtx, Start::Measure(paths));
            for ev in mrx {
                match ev {
                    Event::Sized(i, bytes) => known(i, bytes),
                    Event::ScanDone(_) => break,
                    _ => {}
                }
            }
        }
    });
}
