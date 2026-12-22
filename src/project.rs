//! How long ago somebody worked in a project.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::walk::is_checkout;
use crate::worktree;

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// When the project owning `nm` was last touched: newest mtime of the project
/// folder itself and its package.json / lockfiles (cheap: a handful of stats).
pub fn project_mtime(nm: &Path) -> Option<u64> {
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

/// Safe leaves projects alone that were changed this recently.
pub const RECENT_SECS: u64 = 7 * 86400;

/// When projects were really changed. `project_mtime` only looks at a few files, which is
/// cheap and what npkill's age is about, but it does not notice that somebody edited
/// `src/main.rs`. The TUI promises not to touch projects in use, so it also asks:
/// did the walk see a file below the project that was changed lately, and has anything
/// happened in the git repository it belongs to?
pub struct Ages {
    /// folder -> its newest file, only of folders where that was lately
    changed: BTreeMap<PathBuf, u64>,
    /// repository -> its last change
    repos: HashMap<PathBuf, u64>,
    /// folder -> the repository it is in
    repo_of: HashMap<PathBuf, Option<PathBuf>>,
}

impl Ages {
    pub fn new(changed: BTreeMap<PathBuf, u64>) -> Ages {
        let mut a = Ages {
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

    /// The nearest folder with a `.git`, from `dir` upwards.
    fn repo_of(&mut self, dir: &Path) -> Option<PathBuf> {
        if let Some(known) = self.repo_of.get(dir) {
            return known.clone();
        }
        let repo = match is_checkout(dir) {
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
