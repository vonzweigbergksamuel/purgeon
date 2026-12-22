//! Incremental rescans through the real macOS change journal (FSEvents): after each
//! kind of change, a rescan that uses the index must give exactly what a fresh
//! `--no-cache` walk gives. macOS only (Linux has no journal; the index is off there).
//! The planner itself is unit-tested on every OS (src/main.rs, `mod tests`).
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

#[test]
fn stale_or_foreign_index_means_a_full_walk() {
    let fx = Fx::new("inc-stale");
    base(&fx);
    prime(&fx);
    let f = fs::read_dir(fx.root.join("cache/purgeon"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("index-"))
        .unwrap()
        .path();
    let text = fs::read_to_string(&f).unwrap();
    let mut head: Vec<String> = text
        .lines()
        .next()
        .unwrap()
        .split('\t')
        .map(String::from)
        .collect();
    let body: String = text.lines().skip(1).map(|l| format!("{l}\n")).collect();
    // header: magic, version, uuid, event id, saved, root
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
