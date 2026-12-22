//! How long ago somebody worked in a project.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::targets::is_pnpm_store;
use crate::walk::is_checkout;
use crate::worktree;

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// When the project owning `nm` was last touched: newest mtime of the project
/// folder itself and its package.json / lockfiles (cheap: a handful of stats). A pnpm store
/// belongs to no project: when something was last added to it.
pub fn project_mtime(nm: &Path) -> Option<u64> {
    if is_pnpm_store(nm) {
        return store_mtime(nm);
    }
    let proj = nm.parent()?;
    [
        "",
        "package.json",
        "package-lock.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "bun.lockb",
        "bun.lock",
    ]
    .iter()
    .filter_map(|f| {
        fs::metadata(if f.is_empty() {
            proj.to_path_buf()
        } else {
            proj.join(f)
        })
        .ok()
    })
    .filter_map(|m| m.modified().ok())
    .filter_map(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|d| d.as_secs())
    .max()
}

/// pnpm adds files to `v10/files/<2 letters>`: the times of folders down to there tell.
fn store_mtime(store: &Path) -> Option<u64> {
    let below = |dirs: Vec<PathBuf>| -> Vec<PathBuf> {
        let lists = dirs.iter().filter_map(|d| fs::read_dir(d).ok());
        lists.flatten().flatten().map(|e| e.path()).collect()
    };
    let versions = below(vec![store.to_path_buf()]);
    let parts = below(versions);
    let folders = below(parts.clone());
    let time = |p: &PathBuf| {
        let t = fs::symlink_metadata(p).ok()?.modified().ok()?;
        Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
    };
    parts.iter().chain(&folders).filter_map(time).max()
}

/// Safe leaves projects alone that were changed this recently.
pub const RECENT_SECS: u64 = 7 * 86400;

/// When projects were really changed. `project_mtime` only looks at a few files, which is
/// cheap, but it does not notice that somebody edited `src/main.rs`. So this also asks: what
/// is the newest file the walk saw below the project, and has anything happened in the git
/// repository it belongs to?
pub struct Ages {
    root: PathBuf,
    /// folder -> its newest file
    changed: BTreeMap<PathBuf, u64>,
    /// the repositories below the root, as the walk saw them
    walked: BTreeSet<PathBuf>,
    /// repository -> its last change
    repos: HashMap<PathBuf, u64>,
    /// folder -> the repository it is in
    repo_of: HashMap<PathBuf, Option<PathBuf>>,
}

impl Ages {
    pub fn new(root: &Path, changed: BTreeMap<PathBuf, u64>, repos: &BTreeSet<PathBuf>) -> Ages {
        let mut a = Ages {
            root: root.to_path_buf(),
            walked: repos.clone(),
            changed: BTreeMap::new(),
            repos: HashMap::new(),
            repo_of: HashMap::new(),
        };
        for (dir, &newest) in &changed {
            if let Some(repo) = a.repo_of(dir) {
                let t = a.repos.entry(repo).or_default();
                *t = newest.max(*t);
            }
        }
        a.changed = changed;
        a
    }

    /// `dir` is a repository, or worktree, that the walk did not get to.
    pub fn add_repo(&mut self, dir: &Path) {
        if self.walked.insert(dir.to_path_buf()) {
            self.repo_of.remove(dir);
        }
    }

    /// The nearest folder with a `.git`, from `dir` upwards.
    fn repo_of(&mut self, dir: &Path) -> Option<PathBuf> {
        if let Some(known) = self.repo_of.get(dir) {
            return known.clone();
        }
        // The walk has seen everything below the root already: no need to look again.
        let below_root = dir.starts_with(&self.root);
        let is_repo = self.walked.contains(dir) || (!below_root && is_checkout(dir));
        let repo = match is_repo {
            true => {
                let t = self.repos.entry(dir.to_path_buf()).or_default();
                *t = worktree::activity(dir).unwrap_or(0).max(*t);
                Some(dir.to_path_buf())
            }
            false => dir.parent().and_then(|up| self.repo_of(up)),
        };
        self.repo_of.insert(dir.to_path_buf(), repo.clone());
        repo
    }

    /// The last change of the project in `dir`; `known` is what its own folder says.
    pub fn of(&mut self, dir: &Path, known: Option<u64>) -> Option<u64> {
        let below = (std::ops::Bound::Included(dir), std::ops::Bound::Unbounded);
        let below = self.changed.range::<Path, _>(below);
        let below = below.take_while(|c| c.0.starts_with(dir)).map(|c| *c.1);
        let below = below.max();
        let repo = self.repo_of(dir).and_then(|r| self.repos.get(&r).copied());
        [known, below, repo.filter(|&t| t > 0)]
            .into_iter()
            .flatten()
            .max()
    }
}
