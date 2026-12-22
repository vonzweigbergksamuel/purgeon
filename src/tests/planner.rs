//! The incremental planner, driven with the events FSEvents delivers for each change, must
//! give exactly what a full walk of the changed tree gives. tests/incremental.rs checks the
//! real journal on macOS.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::index::planner::{plan_from, still_known};
use crate::index::{
    Entry, Plan, Stamp, CREATED, IDS_WRAPPED, IS_DIR, KERNEL_DROPPED, MOUNT, MUST_SCAN_SUB_DIRS,
    REMOVED, RENAMED, ROOT_CHANGED, UNMOUNT, USER_DROPPED,
};
use crate::options::Opts;
use crate::tests::{ev, full, index_of, opts, run, Tmp};
use crate::walk::Start;
use crate::{cache, index};

const FILE: u32 = 0x10000;
const MODIFIED: u32 = 0x1000;
const SYMLINK: u32 = 0x40000;

/// Replay `events` against `idx` and check the result equals a fresh full walk.
fn check(o: &Arc<Opts>, idx: HashMap<PathBuf, Entry>, events: &[(PathBuf, u32)]) -> Plan {
    let plan = plan_from(o, idx, events, &[]).expect("no full scan needed");
    let summary = format!("{plan:?}");
    let got = run(o, Start::Incremental(plan_clone(&plan)));
    assert_eq!(got, full(o), "incremental != full walk\nplan: {summary}");
    plan
}

fn plan_clone(p: &Plan) -> Plan {
    Plan {
        known: p.known.clone(),
        resize: p.resize.clone(),
        new_hits: p.new_hits.clone(),
        deep: p.deep.clone(),
        repos: p.repos.clone(),
        changed: p.changed.clone(),
        look: p.look.clone(),
    }
}

/// What the journal reports for a tree that was just created (or removed): one event
/// per entry, the folder itself first.
fn tree_events(p: &Path, what: u32) -> Vec<(PathBuf, u32)> {
    let mut v = Vec::new();
    let m = fs::symlink_metadata(p).unwrap();
    if m.is_dir() {
        v.push(ev(p, what | IS_DIR));
        let mut kids: Vec<_> = fs::read_dir(p)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        kids.sort();
        for k in kids {
            v.extend(tree_events(&k, what));
        }
    } else {
        v.push(ev(
            p,
            what | if m.file_type().is_symlink() {
                SYMLINK
            } else {
                FILE
            },
        ));
    }
    v
}

fn rm_tree(p: &Path) -> Vec<(PathBuf, u32)> {
    let v = tree_events(p, REMOVED);
    fs::remove_dir_all(p).unwrap();
    v
}

fn base(t: &Tmp) {
    t.project("a", 2);
    t.project("b", 3);
    t.project("c/inner", 1);
    t.project("deep/x/y/z", 1);
}

#[test]
fn nothing_changed_means_nothing_is_walked() {
    let t = Tmp::new("noop");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    let plan = check(&o, idx, &[]);
    assert_eq!(plan.known.len(), 4);
    assert!(plan.deep.is_empty() && plan.resize.is_empty() && plan.new_hits.is_empty());
}

#[test]
fn add_a_project() {
    let t = Tmp::new("add");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    t.project("new/proj", 2);
    let plan = check(&o, idx, &tree_events(&t.p("new"), CREATED));
    assert_eq!(plan.known.len(), 4);
    // only the new folder is walked
    assert_eq!(plan.deep, vec![t.p("new")]);
}

#[test]
fn install_into_an_existing_project() {
    let t = Tmp::new("install");
    t.file("p/package.json", 10);
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    t.project("p", 2);
    check(&o, idx, &tree_events(&t.p("p/node_modules"), CREATED));
}

#[test]
fn delete_one() {
    let t = Tmp::new("del");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    let evs = rm_tree(&t.p("b/node_modules"));
    let plan = check(&o, idx, &evs);
    assert_eq!(plan.known.len(), 3);
}

#[test]
fn grow_one() {
    let t = Tmp::new("grow");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    let f = t.file("a/node_modules/pkg0/big.js", 300_000);
    let g = t.p("a/node_modules/pkg0/index.js");
    fs::write(&g, vec![b'y'; 70_000]).unwrap();
    let plan = check(&o, idx, &[ev(&f, CREATED | FILE), ev(&g, MODIFIED | FILE)]);
    assert_eq!(plan.resize, vec![t.p("a/node_modules")]);
}

#[test]
fn rename_a_folder_holding_projects() {
    let t = Tmp::new("rename");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    fs::rename(t.p("c"), t.p("c2")).unwrap();
    fs::rename(t.p("deep/x"), t.p("x-moved")).unwrap();
    check(
        &o,
        idx,
        &[
            ev(&t.p("c"), RENAMED | IS_DIR),
            ev(&t.p("c2"), RENAMED | IS_DIR),
            ev(&t.p("deep/x"), RENAMED | IS_DIR),
            ev(&t.p("x-moved"), RENAMED | IS_DIR),
        ],
    );
}

#[test]
fn rename_away_and_back() {
    let t = Tmp::new("roundtrip");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    fs::rename(t.p("c"), t.p("tmp")).unwrap();
    fs::rename(t.p("tmp"), t.p("c")).unwrap();
    let r = RENAMED | IS_DIR;
    check(
        &o,
        idx,
        &[
            ev(&t.p("c"), r),
            ev(&t.p("tmp"), r),
            ev(&t.p("tmp"), r),
            ev(&t.p("c"), r),
        ],
    );
}

#[test]
fn rename_a_found_folder() {
    let t = Tmp::new("rename-hit");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    // node_modules → nm-old (a normal folder now), and a nested one appears inside it
    fs::rename(t.p("a/node_modules"), t.p("a/nm-old")).unwrap();
    t.project("a/nm-old/pkg0", 1);
    let mut evs = vec![
        ev(&t.p("a/node_modules"), RENAMED | IS_DIR),
        ev(&t.p("a/nm-old"), RENAMED | IS_DIR),
    ];
    evs.extend(tree_events(&t.p("a/nm-old/pkg0/node_modules"), CREATED));
    check(&o, idx, &evs);
}

#[test]
fn remove_package_json_under_a_rule_based_target() {
    // `.next` counts only next to package.json; without it, it is a normal folder
    // that is walked (and the node_modules inside it is found).
    let t = Tmp::new("rules");
    base(&t);
    t.file("web/package.json", 10);
    t.file("web/.next/cache/x.js", 5000);
    t.project("web/.next/server", 1);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    assert!(idx.contains_key(&t.p("web/.next")));
    assert!(!idx.contains_key(&t.p("web/.next/server/node_modules")));
    fs::remove_file(t.p("web/package.json")).unwrap();
    let plan = check(&o, idx, &[ev(&t.p("web/package.json"), REMOVED | FILE)]);
    assert_eq!(plan.deep, vec![t.p("web/.next")]);
    // and back: package.json again → .next is found again, the inner one is hidden
    let idx = index_of(&o);
    t.file("web/package.json", 10);
    check(&o, idx, &[ev(&t.p("web/package.json"), CREATED | FILE)]);
}

#[test]
fn rust_target_appears_when_cargo_toml_is_added() {
    let t = Tmp::new("cargo");
    t.file("r/target/debug/app", 9000);
    t.project("r/target/x", 1); // found while `target` is a normal folder
    let o = opts(&t, "node,rust");
    let idx = index_of(&o);
    assert!(idx.contains_key(&t.p("r/target/x/node_modules")));
    t.file("r/Cargo.toml", 10);
    let plan = check(&o, idx, &[ev(&t.p("r/Cargo.toml"), CREATED | FILE)]);
    assert_eq!(plan.new_hits, vec![t.p("r/target")]);
}

#[test]
fn contains_rule_satisfied_later() {
    // dotnet `obj` counts only when it contains project.assets.json
    let t = Tmp::new("contains");
    t.file("d/obj/Debug/x.dll", 7000);
    let o = opts(&t, "dotnet,node");
    let idx = index_of(&o);
    assert!(idx.is_empty());
    let f = t.file("d/obj/project.assets.json", 100);
    check(&o, idx, &[ev(&f, CREATED | FILE)]);
    // and removing it again
    let o2 = opts(&t, "dotnet,node");
    let idx = index_of(&o2);
    assert_eq!(idx.len(), 1);
    fs::remove_file(&f).unwrap();
    check(&o2, idx, &[ev(&f, REMOVED | FILE)]);
}

#[test]
fn a_gemfile_two_folders_up_makes_a_bundle() {
    let t = Tmp::new("bundle");
    t.file("r/vendor/bundle/ruby/x.rb", 10);
    let o = opts(&t, "ruby");
    let f = t.file("r/Gemfile", 10);
    check(&o, HashMap::new(), &[ev(&f, CREATED | FILE)]);
    let idx = index_of(&o);
    assert_eq!(idx.len(), 1);
    fs::remove_file(&f).unwrap();
    check(&o, idx, &[ev(&f, REMOVED | FILE)]);
}

#[test]
fn only_what_still_holds_is_known_about_edited_files() {
    let t = Tmp::new("still");
    let dirs = [
        "a/src",
        "gone/src",
        "walked",
        "walked/x",
        "walked-too",
        "look",
    ];
    let changed: BTreeMap<_, _> = dirs.iter().map(|d| (t.p(d), 7)).collect();
    let plan = Plan {
        deep: vec![t.p("walked")],
        ..Plan::default()
    };
    let look = BTreeSet::from([t.p("look")]);
    let events = [
        ev(&t.p("gone"), REMOVED | IS_DIR),
        ev(&t.p("a/src/x"), MODIFIED | FILE),
    ];
    let left = still_known(changed, &plan, &look, &events);
    let want = ["a/src", "walked-too"].map(|d| (t.p(d), 7));
    assert_eq!(left, BTreeMap::from(want));
}

#[test]
fn touching_a_project_updates_its_age() {
    let t = Tmp::new("age");
    base(&t);
    let o = opts(&t, "node");
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for f in ["a/package.json", "a"] {
        fs::File::options()
            .write(true)
            .open(t.p(f))
            .or_else(|_| fs::File::open(t.p(f)))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let idx = index_of(&o);
    assert_eq!(idx[&t.p("a/node_modules")].mtime, Some(1_000_000_000));
    fs::write(t.p("a/package.json"), "{}").unwrap();
    check(&o, idx, &[ev(&t.p("a/package.json"), MODIFIED | FILE)]);
}

#[test]
fn changes_in_ignored_or_hidden_folders_change_nothing() {
    let t = Tmp::new("ignored");
    base(&t);
    let mut o = opts(&t, "node");
    Arc::get_mut(&mut o).unwrap().exclude_hidden = true;
    let idx = index_of(&o);
    t.project(".hidden/p", 1);
    t.file(".git/objects/ab/cdef", 100);
    t.project("venv/q", 1);
    let mut evs = tree_events(&t.p(".hidden"), CREATED);
    evs.extend(tree_events(&t.p(".git"), CREATED));
    evs.extend(tree_events(&t.p("venv"), CREATED));
    let plan = check(&o, idx, &evs);
    assert!(plan.deep.is_empty() && plan.new_hits.is_empty());
}

#[test]
fn symlinks_are_not_followed() {
    let t = Tmp::new("links");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    symlink(t.p("b"), t.p("link-to-b")).unwrap();
    symlink(t.p("b/node_modules"), t.p("c/node_modules")).unwrap();
    check(
        &o,
        idx,
        &[
            ev(&t.p("link-to-b"), CREATED | SYMLINK),
            ev(&t.p("c/node_modules"), CREATED | SYMLINK),
        ],
    );
}

#[test]
fn replaced_found_folder_is_measured_again() {
    let t = Tmp::new("replace");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    let mut evs = rm_tree(&t.p("a/node_modules"));
    t.project("a", 6);
    evs.extend(tree_events(&t.p("a/node_modules"), CREATED));
    check(&o, idx, &evs);
}

#[test]
fn must_scan_sub_dirs_walks_that_folder() {
    let t = Tmp::new("mustscan");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    t.project("deep/x/new", 1);
    fs::remove_dir_all(t.p("deep/x/y")).unwrap();
    let plan = check(&o, idx, &[ev(&t.p("deep/x"), MUST_SCAN_SUB_DIRS)]);
    assert_eq!(plan.deep, vec![t.p("deep/x")]);
}

#[test]
fn a_folder_swapped_for_another_is_measured_again() {
    let t = Tmp::new("swap");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    fs::rename(t.p("a"), t.p("tmp")).unwrap();
    fs::rename(t.p("b"), t.p("a")).unwrap();
    let evs: Vec<_> = ["a", "tmp", "b"]
        .iter()
        .map(|d| ev(&t.p(d), RENAMED | IS_DIR))
        .collect();
    let plan = check(&o, idx, &evs);
    assert_eq!(plan.resize, vec![t.p("a/node_modules")]);
}

#[test]
fn must_scan_sub_dirs_measures_what_is_below() {
    let t = Tmp::new("mustsize");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    t.file("deep/x/y/z/node_modules/pkg0/big.js", 300_000);
    check(&o, idx, &[ev(&t.p("deep/x"), MUST_SCAN_SUB_DIRS)]);
}

#[test]
fn a_rename_that_only_changes_case_is_not_two_projects() {
    let t = Tmp::new("case");
    t.project("Proj", 1);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    fs::rename(t.p("Proj"), t.p("proj")).unwrap();
    let evs = [
        ev(&t.p("Proj"), RENAMED | IS_DIR),
        ev(&t.p("proj"), RENAMED | IS_DIR),
    ];
    check(&o, idx, &evs);
}

#[test]
fn other_disks_below_the_root_are_always_walked() {
    // The journal says nothing about them: here, no event at all.
    let t = Tmp::new("mounts");
    base(&t);
    t.project("disk/old", 1);
    t.project("disk/stays", 1);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    fs::remove_dir_all(t.p("disk/old")).unwrap();
    t.project("disk/new", 2);
    t.file("disk/stays/node_modules/more.js", 90_000);
    // a late report of that mount changes nothing …
    let disk = [t.p("disk")];
    let late = |f| plan_from(&o, index_of(&o), &[ev(&disk[0], f)], &disk);
    assert_eq!(late(MOUNT).unwrap().deep, disk);
    // … but an unmount, lost events or another disk mean a full walk
    assert!(late(UNMOUNT).is_none());
    assert!(late(MOUNT | KERNEL_DROPPED).is_none());
    assert!(plan_from(&o, index_of(&o), &[ev(&t.p("a"), MOUNT)], &disk).is_none());
    let plan = plan_from(&o, idx, &[], &disk).unwrap();
    assert_eq!(plan.known.len(), 4);
    assert_eq!(plan.deep, vec![t.p("disk")]);
    assert_eq!(run(&o, Start::Incremental(plan)), full(&o));
}

#[test]
fn root_level_changes() {
    let t = Tmp::new("rootlevel");
    base(&t);
    let o = opts(&t, "node");
    let idx = index_of(&o);
    t.project(".", 1); // the root itself becomes a project
    check(&o, idx, &tree_events(&t.p("node_modules"), CREATED));
}

#[test]
fn lost_or_moved_history_means_a_full_walk() {
    let t = Tmp::new("full");
    base(&t);
    let o = opts(&t, "node");
    for f in [
        USER_DROPPED,
        KERNEL_DROPPED,
        IDS_WRAPPED,
        ROOT_CHANGED,
        MOUNT,
        UNMOUNT,
    ] {
        assert!(plan_from(&o, index_of(&o), &[ev(&t.p("a"), f)], &[]).is_none());
    }
    // the root (or a folder above it) was moved or removed
    let up = t.0.parent().unwrap();
    assert!(plan_from(&o, index_of(&o), &[ev(up, RENAMED | IS_DIR)], &[]).is_none());
    // unrelated paths elsewhere are ignored
    let other = Path::new("/somewhere/else/node_modules");
    assert!(plan_from(&o, index_of(&o), &[ev(other, CREATED | IS_DIR)], &[]).is_some());
}

#[test]
fn index_file_round_trip() {
    let t = Tmp::new("file");
    base(&t);
    let cache = t.p("cache");
    let o = opts(&t, "node");
    // index::save/load use cache::dir(), which reads XDG_CACHE_HOME
    // (only this test sets it, to a folder inside its own tree).
    std::env::set_var("XDG_CACHE_HOME", &cache);
    let st = Stamp {
        uuid: "ABC-123".into(),
        event_id: 42,
        mounts: vec!["/x/disk".into()],
    };
    let hits: Vec<_> = full(&o)
        .into_iter()
        .map(|(p, (b, m))| (p.clone(), cache::signature(&p), b, m))
        .collect();
    let repos = BTreeSet::from([t.p("a")]);
    let changed = BTreeMap::from([(t.p("b/src"), 99)]);
    // an odd name counts for the folder above, and does not cost the index
    let mut odd = changed.clone();
    odd.insert(t.p("b/src/new\nline"), 98);
    index::save(&o, &st, 1234, &hits, &repos, &odd);
    let idx = index::load(&o).expect("index written");
    std::env::remove_var("XDG_CACHE_HOME");
    assert_eq!(idx.stamp, st);
    assert_eq!(idx.root, o.root);
    assert_eq!(idx.walked, 1234);
    assert_eq!(idx.repos, repos);
    assert_eq!(idx.changed, changed);
    assert_eq!(idx.hits.len(), 4);
    for (p, sig, b, m) in hits {
        assert_eq!(
            idx.hits[&p],
            Entry {
                bytes: b,
                mtime: m,
                sig
            }
        );
    }
    assert!(fs::read_dir(cache.join("purgeon"))
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("index-")));
}
