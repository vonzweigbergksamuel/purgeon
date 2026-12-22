//! An index of the folders one scan found, so the next scan only has to look at
//! what the file system's change journal (macOS FSEvents) says has changed since.
//!
//! One file per root + options: `cache/purgeon/index-<fnv>.tsv`. The header holds the
//! volume's journal UUID, the journal event id captured *before* the walk, the time of
//! the last full walk and the root; then one `mount \t path` line per mount point below
//! the root and one `bytes \t mtime \t signature \t path` line per folder. For the ages of
//! projects it also remembers where the repositories are, and the newest file of each folder.
//! It is used only when the UUID and the mount points match, the last full walk is less
//! than 3 days ago, and none of `--no-index`, `--no-cache`, `--no-size` is given. Anything
//! the replay cannot account for (dropped events, ids wrapped, root moved, mounts) means a
//! full walk.

#[cfg(target_os = "macos")]
mod fsevents;
pub mod planner;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::cache;
use crate::delete::trash;
use crate::index::planner::{changed_repos, plan_from, still_known, touched};
use crate::options::Opts;
use crate::project::now_secs;
use crate::walk::searched;

// FSEvents event flags (FSEvents.h). The planner itself is platform independent.
pub const MUST_SCAN_SUB_DIRS: u32 = 0x1;
pub const USER_DROPPED: u32 = 0x2;
pub const KERNEL_DROPPED: u32 = 0x4;
pub const IDS_WRAPPED: u32 = 0x8;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const HISTORY_DONE: u32 = 0x10;
pub const ROOT_CHANGED: u32 = 0x20;
pub const MOUNT: u32 = 0x40;
pub const UNMOUNT: u32 = 0x80;
pub const CREATED: u32 = 0x100;
pub const REMOVED: u32 = 0x200;
pub const RENAMED: u32 = 0x800;
pub const IS_DIR: u32 = 0x20000;
const FULL_SCAN: u32 = USER_DROPPED | KERNEL_DROPPED | IDS_WRAPPED | ROOT_CHANGED | MOUNT | UNMOUNT;

const MAX_AGE_SECS: u64 = 3 * 86400;
const MAGIC: &str = "purgeon-index\t4";

/// Journal position: which journal (volume UUID) and where in it. And the mount points
/// below the root, which that journal does not cover.
#[derive(Clone, Debug, PartialEq)]
pub struct Stamp {
    pub uuid: String,
    pub event_id: u64,
    pub mounts: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub bytes: u64,
    pub mtime: Option<u64>,
    pub sig: u64,
}

pub struct Index {
    pub stamp: Stamp,
    /// when the whole tree was last walked; incremental scans keep it
    pub walked: u64,
    pub root: PathBuf,
    pub hits: HashMap<PathBuf, Entry>,
    pub repos: BTreeSet<PathBuf>,
    /// folder -> its newest file
    pub changed: BTreeMap<PathBuf, u64>,
}

/// What an incremental scan reports and walks.
#[derive(Default, Debug)]
pub struct Plan {
    /// unchanged: reported as they are
    pub known: Vec<(PathBuf, Entry)>,
    /// changed inside: measured again (never from the size cache)
    pub resize: Vec<PathBuf>,
    /// newly matching folders
    pub new_hits: Vec<PathBuf>,
    /// new or changed folders to walk like a normal scan does
    pub deep: Vec<PathBuf>,
    /// folders that have, or had, a `.git` in them
    pub repos: BTreeSet<PathBuf>,
    /// folder -> its newest file, where nothing has changed
    pub changed: BTreeMap<PathBuf, u64>,
    /// folders to ask again for their newest file
    pub look: BTreeSet<PathBuf>,
}

/// Everything on the data volume also has a path without this prefix, and the journal
/// may use either.
const DATA_VOLUME: &str = "/System/Volumes/Data";

pub fn enabled(o: &Opts) -> bool {
    // A root where the data volume shows up under this name cannot be matched with the
    // journal's paths.
    let data = Path::new(DATA_VOLUME);
    let plain_paths = !o.root.starts_with(data) && !data.starts_with(&o.root);
    cfg!(target_os = "macos") && plain_paths && !o.no_index && !o.no_cache && !o.no_size
}

fn mix(h: u64, bytes: &[u8]) -> u64 {
    let mut h = h;
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    (h ^ 0xff).wrapping_mul(0x100_0000_01b3) // separator
}

/// Everything that changes which folders a scan finds.
fn fingerprint(o: &Opts) -> u64 {
    let mut h = mix(0xcbf2_9ce4_8422_2325, MAGIC.as_bytes());
    h = mix(h, o.root.as_os_str().as_bytes());
    for t in &o.targets {
        h = mix(h, &t.name);
        for r in &t.rules {
            h = mix(h, format!("{r:?}").as_bytes());
        }
    }
    for e in &o.excludes {
        h = mix(h, b"-E");
        h = mix(h, e);
    }
    for e in &o.ignored {
        h = mix(h, b"-I");
        h = mix(h, e);
    }
    h = mix(h, &[o.exclude_hidden as u8, o.include_sensitive as u8]);
    if let Some(l) = &o.home_library {
        h = mix(h, l.as_os_str().as_bytes());
    }
    if o.worktrees {
        h = mix(h, b"worktrees");
    }
    if o.ages {
        h = mix(h, b"ages");
    }
    h
}

pub fn file(o: &Opts) -> Option<PathBuf> {
    cache::dir().map(|d| d.join(format!("index-{:016x}.tsv", fingerprint(o))))
}

pub fn load(o: &Opts) -> Option<Index> {
    let text = fs::read_to_string(file(o)?).ok()?;
    let mut lines = text.lines();
    let head = lines.next()?.strip_prefix(MAGIC)?.strip_prefix('\t')?;
    let mut it = head.splitn(4, '\t');
    let (uuid, event_id, walked, root) = (it.next()?, it.next()?, it.next()?, it.next()?);
    let mut hits = HashMap::new();
    let mut mounts = Vec::new();
    let mut repos = BTreeSet::new();
    let mut changed = BTreeMap::new();
    for line in lines {
        if let Some(m) = line.strip_prefix("mount\t") {
            mounts.push(PathBuf::from(m));
            continue;
        }
        if let Some(r) = line.strip_prefix("repo\t") {
            repos.insert(PathBuf::from(r));
            continue;
        }
        if let Some(c) = line.strip_prefix("changed\t") {
            let (newest, dir) = c.split_once('\t')?;
            changed.insert(PathBuf::from(dir), newest.parse().ok()?);
            continue;
        }
        let mut it = line.splitn(4, '\t');
        let (Some(b), Some(m), Some(s), Some(p)) = (it.next(), it.next(), it.next(), it.next())
        else {
            return None;
        };
        let e = Entry {
            bytes: b.parse().ok()?,
            mtime: if m == "-" {
                None
            } else {
                Some(m.parse().ok()?)
            },
            sig: s.parse().ok()?,
        };
        hits.insert(PathBuf::from(p), e);
    }
    Some(Index {
        stamp: Stamp {
            uuid: uuid.to_string(),
            event_id: event_id.parse().ok()?,
            mounts,
        },
        walked: walked.parse().ok()?,
        root: PathBuf::from(root),
        hits,
        repos,
        changed,
    })
}

pub fn save(
    o: &Opts,
    st: &Stamp,
    walked: u64,
    hits: &[(PathBuf, u64, u64, Option<u64>)],
    repos: &BTreeSet<PathBuf>,
    changed: &BTreeMap<PathBuf, u64>,
) {
    let Some(f) = file(o) else { return };
    let ok = |s: &str| !s.contains('\n') && !s.contains('\t');
    let root = o.root.to_string_lossy();
    if !ok(&st.uuid) || !ok(&root) {
        return;
    }
    let mut out = format!("{MAGIC}\t{}\t{}\t{walked}\t{root}\n", st.uuid, st.event_id);
    for m in &st.mounts {
        // one that cannot be written back exactly never matches: a full walk
        out.push_str(&format!("mount\t{}\n", m.to_string_lossy()));
    }
    // a path we cannot write back exactly: no index, full walk next time
    let exact = |p: &Path| p.to_str().is_some_and(ok);
    let mut paths = hits.iter().map(|h| &h.0).chain(repos);
    if !paths.all(|p| exact(p)) {
        let _ = fs::remove_file(&f);
        return;
    }
    for r in repos {
        out.push_str(&format!("repo\t{}\n", r.display()));
    }
    // Any folder can be in here, so one odd name must not cost the whole index: what is in
    // it counts for the folder above. That is still in the same project, as all of those
    // can be written.
    let mut newest: BTreeMap<&Path, u64> = BTreeMap::new();
    for (d, &t) in changed {
        if let Some(d) = d.ancestors().find(|a| exact(a)) {
            let known = newest.entry(d).or_default();
            *known = t.max(*known);
        }
    }
    for (d, t) in newest {
        out.push_str(&format!("changed\t{t}\t{}\n", d.display()));
    }
    for (p, sig, bytes, m) in hits {
        let ps = p.display();
        let m = m.map_or("-".to_string(), |m| m.to_string());
        out.push_str(&format!("{bytes}\t{m}\t{sig}\t{ps}\n"));
    }
    if let Some(dir) = f.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = f.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&tmp, out).is_ok() && fs::rename(&tmp, &f).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

pub fn stamp(root: &Path) -> Option<Stamp> {
    fsevents::stamp(root)
}

/// Load the index, replay the journal since it was written, and plan the scan. Also
/// returns when the last full walk was. None = do a full walk.
pub fn plan(o: &Opts, now: &Stamp) -> Option<(Plan, u64)> {
    let mut idx = load(o)?;
    let age = now_secs().checked_sub(idx.walked); // None: from the future
    if idx.stamp.uuid != now.uuid
        || idx.stamp.mounts != now.mounts
        || idx.root != o.root
        || idx.stamp.event_id > now.event_id
        || age.is_none_or(|a| a > MAX_AGE_SECS)
    {
        return None;
    }
    // Fewer events to replay: purgeon's own trash, and ~/Library (never walked).
    let cache_dir = cache::dir().map(|d| fs::canonicalize(&d).unwrap_or(d));
    let mut exclude: Vec<PathBuf> = Vec::new();
    if let Some(d) = &cache_dir {
        exclude.push(d.join(trash::MARK));
    }
    if let Some(lib) = o.home_library.as_ref().filter(|_| !o.include_sensitive) {
        // never the cache folder itself: the replay's barrier file is written there
        let holds_cache = cache_dir.as_ref().is_some_and(|d| d.starts_with(lib));
        if lib.starts_with(&o.root) && lib != &o.root && !holds_cache {
            exclude.push(lib.clone());
        }
    }
    let events = fsevents::replay(&o.root, idx.stamp.event_id, &exclude)?;
    let mut repos = idx.repos;
    if o.worktrees || o.ages {
        repos.extend(changed_repos(&idx.hits, &events));
    }
    let mut look = BTreeSet::new();
    if o.ages {
        look = touched(&idx.hits, &events);
        look.retain(|d| searched(o, d));
    }
    // The journal was not asked about ~/Library. What a scan reports there (see
    // `library_store`) is measured every time.
    let lib = o.home_library.as_ref().filter(|_| !o.include_sensitive);
    if let Some(lib) = lib.filter(|l| l.starts_with(&o.root) && **l != o.root) {
        idx.hits.retain(|h, _| !h.starts_with(lib));
    }
    let plan = plan_from(o, idx.hits, &events, &now.mounts)?;
    let changed = still_known(idx.changed, &plan, &look, &events);
    Some((
        Plan {
            repos,
            changed,
            look,
            ..plan
        },
        idx.walked,
    ))
}

#[cfg(not(target_os = "macos"))]
mod fsevents {
    use super::Stamp;
    use std::path::{Path, PathBuf};
    pub fn stamp(_root: &Path) -> Option<Stamp> {
        None
    }
    pub fn replay(_: &Path, _: u64, _: &[PathBuf]) -> Option<Vec<(PathBuf, u32)>> {
        None
    }
}
