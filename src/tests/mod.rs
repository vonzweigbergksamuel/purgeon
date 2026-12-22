//! Unit tests that need more than one module, and what they share. They run on every OS.

mod ages;
mod deletion;
mod planner;
mod worktrees;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::channel;
use std::sync::Arc;

use crate::batch::grounds;
use crate::cache;
use crate::delete::{check_deletable, NotDeletable, Request};
use crate::event::Event;
use crate::index::Entry;
use crate::options::{base_opts, Opts, DEFAULT_IGNORED};
use crate::project::project_mtime;
use crate::targets::{add_target, profile_targets};
use crate::walk::{start_search, Start};

/// A throwaway tree under $TMPDIR/purgeon-tests, removed on drop.
struct Tmp(PathBuf);

static N: AtomicUsize = AtomicUsize::new(0);

impl Tmp {
    fn new(name: &str) -> Tmp {
        let d = std::env::temp_dir().join("purgeon-tests").join(format!(
            "unit-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, SeqCst)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(".purgeon-fixture"), "safe to delete").unwrap();
        Tmp(fs::canonicalize(d).unwrap())
    }
    /// A path inside the tree; anything that could leave it is a test bug.
    fn p(&self, rel: &str) -> PathBuf {
        let rel = Path::new(rel.trim_start_matches("./"));
        assert!(
            rel.components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "fixture path must stay inside the tree: {rel:?}"
        );
        self.0.join(rel)
    }
    fn file(&self, rel: &str, size: usize) -> PathBuf {
        let p = self.p(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![b'x'; size]).unwrap();
        p
    }
    /// A fake npm project in `rel` ("." = the tree itself).
    fn project(&self, rel: &str, pkgs: usize) -> PathBuf {
        self.file(&format!("{rel}/package.json"), 20);
        for i in 0..pkgs {
            self.file(
                &format!("{rel}/node_modules/pkg{i}/index.js"),
                1000 + i * 4096,
            );
        }
        self.file(&format!("{rel}/node_modules/.package-lock.json"), 50);
        self.p(&format!("{rel}/node_modules"))
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn opts(t: &Tmp, profiles: &str) -> Arc<Opts> {
    let mut o = base_opts(false);
    o.root = t.0.clone();
    o.targets = Vec::new();
    for p in profiles.split(',') {
        for x in profile_targets(p).unwrap() {
            add_target(&mut o.targets, x);
        }
    }
    o.ignored = DEFAULT_IGNORED
        .iter()
        .map(|d| d.as_bytes().to_vec())
        .collect();
    o.home_library = None;
    o.threads = 2;
    Arc::new(o)
}

type Result = BTreeMap<PathBuf, (u64, Option<u64>)>;

fn run(o: &Arc<Opts>, start: Start) -> Result {
    let (tx, rx) = channel();
    start_search(o.clone(), tx, start);
    let mut paths: HashMap<usize, PathBuf> = HashMap::new();
    let mut out = Result::new();
    for ev in rx {
        match ev {
            Event::Found(id, p, _) => {
                assert!(paths.insert(id, p).is_none(), "id reported twice");
            }
            Event::Sized(id, b) => {
                let p = paths[&id].clone();
                let m = project_mtime(&p);
                assert!(out.insert(p, (b, m)).is_none(), "path reported twice");
            }
            Event::Known(_, p, _, b, m) => {
                assert!(out.insert(p, (b, m)).is_none(), "path reported twice");
            }
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    out
}

/// May `p` go, as a build folder or as any folder?
fn allowed<'a>(
    o: &'a Arc<Opts>,
    p: &Path,
    any_dir: bool,
) -> std::result::Result<(), NotDeletable<'a>> {
    let request = Request {
        path: p.to_path_buf(),
        grounds: grounds(any_dir),
    };
    check_deletable(o, &request).map(drop)
}

fn full(o: &Arc<Opts>) -> Result {
    run(o, Start::Scan(o.root.clone()))
}

fn index_of(o: &Arc<Opts>) -> HashMap<PathBuf, Entry> {
    full(o)
        .into_iter()
        .map(|(p, (bytes, mtime))| {
            let sig = cache::signature(&p);
            (p, Entry { bytes, mtime, sig })
        })
        .collect()
}

fn ev(p: &Path, f: u32) -> (PathBuf, u32) {
    (p.to_path_buf(), f)
}

/// How many threads are in unlink_at right now, and the most there ever were.
pub struct Unlinking;

static UNLINKING: AtomicUsize = AtomicUsize::new(0);
static MOST_UNLINKING: AtomicUsize = AtomicUsize::new(0);

impl Unlinking {
    pub fn start() -> Unlinking {
        MOST_UNLINKING.fetch_max(UNLINKING.fetch_add(1, SeqCst) + 1, SeqCst);
        Unlinking
    }
}

impl Drop for Unlinking {
    fn drop(&mut self) {
        UNLINKING.fetch_sub(1, SeqCst);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-C",
        ])
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
}
