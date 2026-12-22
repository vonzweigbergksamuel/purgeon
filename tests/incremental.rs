//! Incremental rescans through the real macOS change journal (FSEvents): after each
//! kind of change, a rescan that uses the index must give exactly what a fresh
//! `--no-cache` walk gives. macOS only (Linux has no journal; the index is off there).
//! The planner itself is unit-tested on every OS (src/tests/planner.rs).
#![cfg(target_os = "macos")]

mod common;
use common::*;
use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

const T: &[&str] = &["scan", "-p", "node,rust,dotnet"];

fn results(j: &Json) -> BTreeMap<String, (u64, String)> {
    j.get("results")
        .arr()
        .iter()
        .map(|r| {
            (
                r.get("path").str().to_string(),
                (
                    r.get("bytes").u64(),
                    format!("{:?}", r.get("project_mtime")),
                ),
            )
        })
        .collect()
}

fn scan(fx: &Fx, extra: &[&str]) -> Json {
    let (j, code) = fx.json(&[T, extra].concat());
    assert_eq!(code, 0);
    j
}

/// The first scan: a full walk that leaves an index behind.
fn prime(fx: &Fx) -> Json {
    let j = scan(fx, &[]);
    assert_eq!(j.get("index").str(), "full");
    j
}

/// Rescan with the index and compare with a fresh walk that measures everything.
fn check(fx: &Fx) -> Json {
    let inc = scan(fx, &[]);
    assert_eq!(inc.get("index").str(), "incremental", "index not used");
    let truth = scan(fx, &["--no-cache"]);
    assert_eq!(truth.get("index").str(), "off");
    assert_eq!(results(&inc), results(&truth), "incremental != full walk");
    inc
}

fn base(fx: &Fx) {
    fx.project("a", 2, 3);
    fx.project("b", 3, 3);
    fx.project("c/inner", 1, 2);
}

#[test]
fn unchanged_tree() {
    let fx = Fx::new("inc-same");
    base(&fx);
    let first = prime(&fx);
    let again = check(&fx);
    assert_eq!(results(&first), results(&again));
    let idx: Vec<_> = fs::read_dir(fx.root.join("cache/purgeon"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("index-"))
        .collect();
    assert_eq!(idx.len(), 1);
}

#[test]
fn add_a_project() {
    let fx = Fx::new("inc-add");
    base(&fx);
    prime(&fx);
    fx.project("new/proj", 2, 2);
    assert_eq!(check(&fx).get("count").u64(), 4);
}

#[test]
fn delete_one() {
    let fx = Fx::new("inc-del");
    base(&fx);
    prime(&fx);
    fs::remove_dir_all(fx.p("b/node_modules")).unwrap();
    assert_eq!(check(&fx).get("count").u64(), 2);
}

#[test]
fn grow_one() {
    let fx = Fx::new("inc-grow");
    base(&fx);
    prime(&fx);
    fx.file("a/node_modules/pkg0/lib/big.js", 500_000);
    check(&fx);
}

#[test]
fn rename_a_folder_holding_projects() {
    let fx = Fx::new("inc-mv");
    base(&fx);
    prime(&fx);
    fs::rename(fx.p("c"), fx.p("c-renamed")).unwrap();
    let j = check(&fx);
    assert!(j
        .get("results")
        .paths()
        .iter()
        .any(|p| p.contains("c-renamed")));
}

#[test]
fn remove_the_marker_of_a_rule_based_target() {
    let fx = Fx::new("inc-rule");
    base(&fx);
    fx.file("r/Cargo.toml", 10);
    fx.file("r/target/debug/app", 20_000);
    fx.project("r/target/x", 1, 1); // only found once `target` is a normal folder
    let first = prime(&fx);
    assert_eq!(first.get("count").u64(), 4);
    fs::remove_file(fx.p("r/Cargo.toml")).unwrap();
    assert_eq!(check(&fx).get("count").u64(), 4); // r/target out, r/target/x/node_modules in
    fx.file("r/Cargo.toml", 10);
    check(&fx);
}

#[test]
fn remove_package_json_next_to_dot_next() {
    let fx = Fx::new("inc-next");
    base(&fx);
    fx.file("web/package.json", 10);
    fx.file("web/.next/cache/x.js", 5000);
    prime(&fx);
    fs::remove_file(fx.p("web/package.json")).unwrap();
    check(&fx);
}

#[test]
fn background_delete_then_rescan() {
    let fx = Fx::new("inc-bg");
    base(&fx);
    prime(&fx);
    let (_, code) = fx.json(&[
        "delete",
        "--background",
        &fx.p("a/node_modules").to_string_lossy(),
    ]);
    assert_eq!(code, 0);
    assert_eq!(check(&fx).get("count").u64(), 2);
    assert!(wait_trash_empty(&fx.trash(), Duration::from_secs(20)));
    check(&fx);
}

#[test]
fn many_rescans_in_a_row() {
    let fx = Fx::new("inc-many");
    base(&fx);
    prime(&fx);
    for i in 0..5 {
        fx.project(&format!("n{i}"), 1, 1);
        check(&fx);
    }
}

fn index_file(fx: &Fx) -> std::path::PathBuf {
    fs::read_dir(fx.root.join("cache/purgeon"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("index-"))
        .unwrap()
        .path()
}

#[test]
fn swap_two_projects() {
    let fx = Fx::new("inc-swap");
    base(&fx);
    prime(&fx);
    fs::rename(fx.p("a"), fx.p("tmp")).unwrap();
    fs::rename(fx.p("b"), fx.p("a")).unwrap();
    check(&fx);
    // and the size cache did not learn a wrong size
    let j = scan(&fx, &["--no-index"]);
    assert_eq!(results(&j), results(&scan(&fx, &["--no-cache"])));
}

#[test]
fn rename_that_only_changes_case_or_accents() {
    let fx = Fx::new("inc-case");
    base(&fx);
    fx.project("Proj", 1, 1);
    prime(&fx);
    fs::rename(fx.p("Proj"), fx.p("proj")).unwrap();
    assert_eq!(check(&fx).get("count").u64(), 4);
    // the same letter, composed and decomposed
    for name in ["caf\u{e9}", "nai\u{308}ve"] {
        fx.project(name, 1, 1);
        check(&fx);
        fs::rename(fx.p(name), fx.p("plain")).unwrap();
        check(&fx);
        fs::rename(fx.p("plain"), fx.p(name)).unwrap();
        check(&fx);
    }
}

#[test]
fn another_disk_below_the_root() {
    let fx = Fx::new("inc-disk");
    base(&fx);
    prime(&fx);
    let disk = Disk::mount(&fx, "disk", "APFS");
    assert_eq!(scan(&fx, &[]).get("index").str(), "full", "mounted since");
    // macOS may report the mount itself a little later: no reason for another full walk
    check(&fx);
    fx.project("disk/one", 1, 1);
    assert_eq!(check(&fx).get("count").u64(), 4);
    fx.project("disk/two", 1, 1);
    fs::remove_dir_all(fx.p("disk/one")).unwrap();
    fx.file("disk/two/node_modules/big.js", 400_000);
    assert_eq!(check(&fx).get("count").u64(), 4);
    drop(disk);
    let j = scan(&fx, &[]);
    assert_eq!(j.get("index").str(), "full", "unmounted since");
    assert_eq!(j.get("count").u64(), 3);
}

#[test]
fn data_volume_paths_do_not_use_the_index() {
    let fx = Fx::new("inc-data");
    base(&fx);
    let root = format!("/System/Volumes/Data{}", fx.work().display());
    for _ in 0..2 {
        assert_eq!(scan(&fx, &[&root]).get("index").str(), "off");
    }
}

#[test]
fn elapsed_time_includes_reading_the_journal() {
    let fx = Fx::new("inc-time");
    base(&fx);
    prime(&fx);
    assert!(check(&fx).get("elapsed_ms").u64() > 0);
}

#[test]
fn incremental_scans_do_not_postpone_the_full_walk() {
    let fx = Fx::new("inc-age");
    base(&fx);
    prime(&fx);
    let f = index_file(&fx);
    let walked = |new: Option<u64>| -> u64 {
        let text = fs::read_to_string(&f).unwrap();
        let (head, body) = text.split_once('\n').unwrap();
        let mut h: Vec<String> = head.split('\t').map(String::from).collect();
        let old = h[4].parse().unwrap();
        if let Some(t) = new {
            h[4] = t.to_string();
            fs::write(&f, format!("{}\n{body}", h.join("\t"))).unwrap();
        }
        old
    };
    let now = walked(None);
    let two_days_ago = now - 2 * 86400;
    walked(Some(two_days_ago));
    assert_eq!(scan(&fx, &[]).get("index").str(), "incremental");
    assert_eq!(walked(None), two_days_ago);
    walked(Some(now + 86400)); // a clock that was wrong
    assert_eq!(scan(&fx, &[]).get("index").str(), "full");
}

#[test]
fn stale_or_foreign_index_means_a_full_walk() {
    let fx = Fx::new("inc-stale");
    base(&fx);
    prime(&fx);
    let f = index_file(&fx);
    let text = fs::read_to_string(&f).unwrap();
    let mut head: Vec<String> = text
        .lines()
        .next()
        .unwrap()
        .split('\t')
        .map(String::from)
        .collect();
    let body: String = text.lines().skip(1).map(|l| format!("{l}\n")).collect();
    // header: magic, version, uuid, event id, last full walk, root
    let write = |h: &[String]| fs::write(&f, format!("{}\n{body}", h.join("\t"))).unwrap();
    head[4] = "1000".into(); // 1970: too old
    write(&head);
    assert_eq!(scan(&fx, &[]).get("index").str(), "full");
    let text = fs::read_to_string(&f).unwrap();
    head = text
        .lines()
        .next()
        .unwrap()
        .split('\t')
        .map(String::from)
        .collect();
    assert_ne!(head[4], "1000", "a full walk writes a fresh index");
    head[2] = "00000000-0000-0000-0000-000000000000".into(); // another journal
    write(&head);
    assert_eq!(scan(&fx, &[]).get("index").str(), "full");
    // --no-index, --no-cache, --no-size never use it
    for flag in ["--no-index", "--no-cache", "--no-size"] {
        assert_eq!(scan(&fx, &[flag]).get("index").str(), "off", "{flag}");
    }
}

#[test]
fn a_rescan_finds_worktrees_of_old_and_new_repositories() {
    let fx = Fx::new("inc-worktrees");
    let wait = Duration::from_secs(30);
    let repo = |name: &str| {
        let dir = fx.dir(name);
        fx.git(&dir, &["init", "-q"]);
        fx.git(&dir, &["commit", "-q", "--allow-empty", "-m", "a"]);
        dir
    };
    let add = |repo: &std::path::Path, name: &str| {
        let dir = fx.p(name);
        fx.git(repo, &["worktree", "add", "-q", dir.to_str().unwrap()]);
    };
    let old = repo("old");
    let plain = fx.dir("plain"); // a folder now, a repository later
    let look = |scanned: &str, worktrees: &[&str]| {
        let mut t = Term::start(&fx, &["--select-all"]);
        t.wait_for(scanned, wait);
        t.press("\rm");
        for w in worktrees {
            t.wait_for(w, wait);
        }
        t.press("q");
        assert_eq!(t.child.wait().unwrap().code(), Some(0));
        t
    };
    let t = look("✓ scanned in", &[]);
    assert!(!t.shows("tree-of"));
    add(&old, "tree-of-old");
    let new = repo("new");
    add(&new, "tree-of-new");
    fx.git(&plain, &["init", "-q"]);
    fx.git(&plain, &["commit", "-q", "--allow-empty", "-m", "a"]);
    add(&plain, "tree-of-plain");
    let all = ["tree-of-old", "tree-of-new", "tree-of-plain"];
    look("✓ rescanned in", &all);
    look("✓ rescanned in", &all); // now from the index
}

#[test]
fn a_rescan_notices_edited_files() {
    let fx = Fx::new("inc-edited");
    let wait = Duration::from_secs(30);
    for p in ["a", "b", "c"] {
        fx.project(p, 1, 1);
        fx.file(&format!("{p}/src/deep/x.js"), 10);
    }
    fx.age();
    let safe = |scanned: &str, screen: &str| {
        let mut t = Term::start(&fx, &["-t", "node_modules"]);
        t.wait_for(scanned, wait);
        t.press("\r");
        t.wait_for(screen, wait);
        t.press("q");
        assert_eq!(t.child.wait().unwrap().code(), Some(0));
    };
    fx.file("a/src/deep/x.js", 11);
    safe("✓ scanned in", "in 2 of 2 folders will be deleted");
    fx.file("b/src/deep/x.js", 11);
    safe("✓ rescanned in", "in 1 of 1 folder will be deleted");
    // both are in the index now
    safe("✓ rescanned in", "in 1 of 1 folder will be deleted");
}

#[test]
fn ages_come_from_the_index_and_from_edited_files() {
    let fx = Fx::new("inc-ages");
    for p in ["a", "b", "c", "moved"] {
        fx.project(p, 1, 1);
        fx.file(&format!("{p}/src/deep/x.js"), 10);
    }
    fx.age();
    fx.file("a/src/deep/x.js", 11);
    fx.file("moved/src/deep/x.js", 11);
    let young = |index: &str| -> Vec<String> {
        let (j, _) = fx.json(&["scan", "-s", "path"]);
        assert_eq!(j.get("index").str(), index);
        let young = |r: &&Json| r.get("age_days").u64() == 0;
        let name = |r: &Json| {
            let p = std::path::PathBuf::from(r.get("path").str());
            let project = p.parent().unwrap().file_name().unwrap();
            project.to_string_lossy().into_owned()
        };
        let all = j.get("results").arr().iter();
        all.filter(young).map(name).collect()
    };
    assert_eq!(young("full"), ["a", "moved"]);
    assert_eq!(young("incremental"), ["a", "moved"]); // from the index
    fx.file("b/src/deep/x.js", 11);
    fs::rename(fx.p("moved"), fx.p("new-name")).unwrap();
    assert_eq!(young("incremental"), ["a", "b", "new-name"]);
    assert_eq!(young("incremental"), ["a", "b", "new-name"]);
}
