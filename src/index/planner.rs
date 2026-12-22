//! From what the journal says has changed to what has to be walked or measured again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::cache;
use crate::index::{
    Entry, Plan, CREATED, FULL_SCAN, IS_DIR, MOUNT, MUST_SCAN_SUB_DIRS, REMOVED, RENAMED,
};
use crate::options::Opts;
use crate::project::project_mtime;
use crate::walk::{classify, Class};

/// Folders in which an entry has changed, without those inside found folders.
pub(super) fn touched(
    hits: &HashMap<PathBuf, Entry>,
    events: &[(PathBuf, u32)],
) -> BTreeSet<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for dir in events.iter().filter_map(|e| e.0.parent()) {
        if !dirs.contains(dir) {
            dirs.insert(dir.to_path_buf());
        }
    }
    dirs.retain(|d| !d.ancestors().any(|a| hits.contains_key(a)));
    dirs
}

/// What the index knows about the newest file of each folder, without what may no longer
/// hold: `look` and what `plan` walks is looked at again, and the rest is gone.
pub fn still_known(
    mut changed: BTreeMap<PathBuf, u64>,
    plan: &Plan,
    look: &BTreeSet<PathBuf>,
    events: &[(PathBuf, u32)],
) -> BTreeMap<PathBuf, u64> {
    let replaced = MUST_SCAN_SUB_DIRS | REMOVED | RENAMED;
    let replaced = events.iter().filter(|e| e.1 & replaced != 0).map(|e| &e.0);
    for top in replaced.chain(&plan.deep).chain(&plan.new_hits) {
        let from = (
            std::ops::Bound::Included(top.as_path()),
            std::ops::Bound::Unbounded,
        );
        let below = changed.range::<Path, _>(from).map(|c| c.0);
        let below: Vec<PathBuf> = below.take_while(|d| d.starts_with(top)).cloned().collect();
        for d in &below {
            changed.remove(d);
        }
    }
    changed.retain(|d, _| !look.contains(d));
    changed
}

/// Folders whose `.git` has changed: they may be repositories the index does not know.
pub fn changed_repos(
    hits: &HashMap<PathBuf, Entry>,
    events: &[(PathBuf, u32)],
) -> BTreeSet<PathBuf> {
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    for (p, _) in events {
        let git = p
            .ancestors()
            .filter(|a| a.file_name() == Some(OsStr::new(".git")));
        repos.extend(git.last().and_then(Path::parent).map(Path::to_path_buf));
    }
    // a walk never looks inside a found folder
    repos.retain(|r| !r.ancestors().any(|a| hits.contains_key(a)));
    repos
}

/// What a full scan would do with single paths (see `classify`).
struct Walk<'a> {
    o: &'a Opts,
    hits: &'a HashMap<PathBuf, Entry>,
    memo: HashMap<PathBuf, bool>,
    listed: HashMap<PathBuf, HashSet<OsString>>,
}

impl<'a> Walk<'a> {
    fn new(o: &'a Opts, hits: &'a HashMap<PathBuf, Entry>) -> Walk<'a> {
        Walk {
            o,
            hits,
            memo: HashMap::new(),
            listed: HashMap::new(),
        }
    }

    /// The real directories in `d` (no symlinks), as they are spelled on disk.
    fn dirs_in(&mut self, d: &Path) -> &HashSet<OsString> {
        self.listed.entry(d.to_path_buf()).or_insert_with(|| {
            fs::read_dir(d)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.file_name())
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    /// How a full scan classifies `p`, if it gets to its parent at all. The name must
    /// be listed exactly so: on a case-insensitive disk, `Proj` can still be opened
    /// after it was renamed to `proj`.
    fn class(&mut self, p: &Path) -> Class {
        let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
            return Class::Skip;
        };
        if !p.starts_with(&self.o.root) || p == self.o.root {
            return Class::Skip;
        }
        let class = classify(self.o, parent, name.as_bytes());
        if class == Class::Skip || !self.enters(parent) || !self.dirs_in(parent).contains(name) {
            return Class::Skip;
        }
        class
    }

    /// Would a full scan enter directory `p`?
    fn enters(&mut self, p: &Path) -> bool {
        if p == self.o.root {
            return true;
        }
        if let Some(&v) = self.memo.get(p) {
            return v;
        }
        let v = !self.hits.contains_key(p) && self.class(p) == Class::Enter;
        self.memo.insert(p.to_path_buf(), v);
        v
    }

    /// Would a full scan report `p` as a found folder?
    fn reports(&mut self, p: &Path) -> bool {
        self.class(p) == Class::Found
    }
}

/// The known folder `p` is inside of (or is), if any.
fn hit_of<'a>(
    hits: &'a HashMap<PathBuf, Entry>,
    root: &Path,
    p: &Path,
    last: &mut Option<&'a Path>,
) -> Option<&'a Path> {
    if let Some(l) = *last {
        if p.starts_with(l) {
            return Some(l);
        }
    }
    let mut a = Some(p);
    while let Some(d) = a {
        if d == root || !d.starts_with(root) {
            break;
        }
        if let Some((k, _)) = hits.get_key_value(d) {
            *last = Some(k.as_path());
            return Some(k.as_path());
        }
        a = d.parent();
    }
    None
}

/// Paths in `set` (sorted, component-wise) at or below `p`.
fn under<'a>(set: &'a BTreeSet<PathBuf>, p: &Path) -> Vec<&'a PathBuf> {
    set.range::<Path, _>((std::ops::Bound::Included(p), std::ops::Bound::Unbounded))
        .take_while(|k| k.starts_with(p))
        .collect()
}

/// What to check again about a known folder. Ordered: the second includes the first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    /// Is it still a found folder, and how old is its project? Its content has not
    /// changed, so its size holds.
    Identity,
    /// It may be another folder by now, or have other content: measure it too.
    IdentityAndSize,
}

#[derive(Default)]
struct Checks(HashMap<PathBuf, Check>);

impl Checks {
    fn need(&mut self, p: &Path, c: Check) {
        match self.0.get_mut(p) {
            Some(old) => *old = c.max(*old),
            None => {
                self.0.insert(p.to_path_buf(), c);
            }
        }
    }
    fn measures(&self, p: &Path) -> bool {
        self.0.get(p) == Some(&Check::IdentityAndSize)
    }
}

/// What the journal events mean for the tree.
#[derive(Default)]
struct Changes {
    checks: Checks,
    /// folders to walk, unless they turn out to be found folders
    deep: Vec<PathBuf>,
    /// folders whose direct children may have become (or stopped being) found folders
    shallow: BTreeSet<PathBuf>,
}

/// None = full walk.
fn classify_events(
    o: &Opts,
    hits: &HashMap<PathBuf, Entry>,
    sorted: &BTreeSet<PathBuf>,
    events: &[(PathBuf, u32)],
    mounts: &[PathBuf],
) -> Option<Changes> {
    let root = o.root.as_path();
    let mut c = Changes::default();
    // Rules may also look one folder further up: `vendor/bundle` belongs to a Gemfile.
    let rules = || o.targets.iter().flat_map(|t| &t.rules);
    let further = |p: &Path| -> Vec<PathBuf> {
        let named = |n: &String| {
            let up = n.strip_prefix("../").map(OsStr::new);
            up.is_some() && up == p.file_name()
        };
        let of = rules().filter(|r| r.next_to.iter().any(named));
        of.filter_map(|r| Some(p.parent()?.join(r.inside.as_ref()?)))
            .collect()
    };
    let mut gone: HashSet<&Path> = HashSet::new();
    let mut last: Option<&Path> = None;
    for (p, f) in events {
        let f = *f;
        // macOS may report a mount late, after a scan that already knew the disk. It
        // says nothing new then: the disk is always walked.
        if f & FULL_SCAN == MOUNT && mounts.contains(p) {
            continue;
        }
        if f & FULL_SCAN != 0 {
            return None;
        }
        if !p.starts_with(root) {
            if root.starts_with(p) && f & (MUST_SCAN_SUB_DIRS | REMOVED | RENAMED) != 0 {
                return None; // something above the root changed
            }
            continue;
        }
        if let Some(h) = hit_of(hits, root, p, &mut last) {
            c.checks.need(h, Check::IdentityAndSize);
            continue;
        }
        if f & MUST_SCAN_SUB_DIRS != 0 || (f & IS_DIR != 0 && f & (CREATED | RENAMED) != 0) {
            c.deep.push(p.clone());
        }
        if f & (MUST_SCAN_SUB_DIRS | REMOVED | RENAMED) != 0 {
            gone.insert(p);
        }
        c.shallow.extend(further(p));
        // A folder's rules look at its siblings (next_to) and its children
        // (contains): look at the parent and grandparent of every change again.
        if let Some(par) = p.parent().filter(|d| d.starts_with(root)) {
            c.shallow.insert(par.to_path_buf());
            if let Some(g) = par.parent().filter(|d| d.starts_with(root)) {
                c.shallow.insert(g.to_path_buf());
            }
        }
    }
    // Removed, renamed or unknown: what is there now may be something else entirely.
    for d in gone {
        for h in under(sorted, d) {
            c.checks.need(h, Check::IdentityAndSize);
        }
    }
    for d in &c.shallow {
        for h in under(sorted, d) {
            if h.parent() == Some(d.as_path()) {
                c.checks.need(h, Check::Identity);
            }
        }
    }
    Some(c)
}

/// Check known folders again. Returns those that are normal folders (or gone) now.
fn recheck(o: &Opts, hits: &mut HashMap<PathBuf, Entry>, checks: &Checks) -> Vec<PathBuf> {
    let mut dropped: Vec<PathBuf> = Vec::new();
    let mut fresh: Vec<(&PathBuf, Option<u64>, u64)> = Vec::new();
    let mut w = Walk::new(o, hits);
    for h in checks.0.keys() {
        if w.reports(h) {
            // its project may have changed: age and size-cache signature again
            fresh.push((h, project_mtime(h), cache::signature(h)));
        } else {
            dropped.push(h.clone());
        }
    }
    for (h, mtime, sig) in fresh {
        if let Some(e) = hits.get_mut(h) {
            (e.mtime, e.sig) = (mtime, sig);
        }
    }
    for h in &dropped {
        hits.remove(h);
    }
    dropped
}

/// The topmost of `dirs`: each subtree is walked once.
fn topmost(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort();
    let mut top: Vec<PathBuf> = Vec::new();
    for p in dirs {
        if !top.last().is_some_and(|d| p.starts_with(d)) {
            top.push(p);
        }
    }
    top
}

/// Turn the index + the journal events since into a plan. None = full walk.
///
/// `mounts` are the mount points below the root. The journal of the root's disk says
/// nothing about them, so they are always walked.
pub fn plan_from(
    o: &Opts,
    mut hits: HashMap<PathBuf, Entry>,
    events: &[(PathBuf, u32)],
    mounts: &[PathBuf],
) -> Option<Plan> {
    let sorted: BTreeSet<PathBuf> = hits.keys().cloned().collect();
    let Changes {
        mut checks,
        mut deep,
        shallow,
    } = classify_events(o, &hits, &sorted, events, mounts)?;
    for m in mounts {
        if let Some(h) = hit_of(&hits, &o.root, m, &mut None) {
            checks.need(h, Check::IdentityAndSize);
        } else {
            under(&sorted, m).into_iter().for_each(|h| {
                hits.remove(h);
            });
            deep.push(m.clone());
        }
    }
    deep.extend(recheck(o, &mut hits, &checks));

    let mut w = Walk::new(o, &hits);
    let mut new_hits: BTreeSet<PathBuf> = BTreeSet::new();
    for d in &shallow {
        if !w.enters(d) {
            continue;
        }
        for name in w.dirs_in(d).clone() {
            let p = d.join(name);
            if !hits.contains_key(&p) && w.reports(&p) {
                new_hits.insert(p);
            }
        }
    }
    let mut walk: Vec<PathBuf> = Vec::new();
    for p in deep {
        if hits.contains_key(&p) || new_hits.contains(&p) {
            continue;
        }
        if w.reports(&p) {
            new_hits.insert(p);
        } else if w.enters(&p) {
            walk.push(p);
        }
    }
    // A new match hides whatever was found below it (a scan never enters it).
    for h in new_hits.iter().flat_map(|n| under(&sorted, n)) {
        hits.remove(h);
    }
    walk.retain(|p| !new_hits.iter().any(|n| p.starts_with(n)));
    let mut plan = Plan {
        new_hits: new_hits.into_iter().collect(),
        deep: topmost(walk),
        ..Plan::default()
    };
    for (p, e) in hits {
        if checks.measures(&p) {
            plan.resize.push(p);
        } else {
            plan.known.push((p, e));
        }
    }
    Some(plan)
}
