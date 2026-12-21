//! Black-box tests of the purgeon binary. Every test builds its own fixture tree
//! in a temp dir; nothing outside it is read for results or ever deleted.

mod common;
use common::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

fn s(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

// ───────────── finding ─────────────

#[test]
fn finds_node_modules_and_reports_exact_du_size() {
    let fx = Fx::new("find");
    let a = fx.project("a", 5, 7);
    let b = fx.project("deep/er/b", 3, 4);
    let (j, code) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(code, 0);
    assert_eq!(j.get("results").paths(), vec![s(&a), s(&b)]);
    for r in j.get("results").arr() {
        let p = std::path::PathBuf::from(r.get("path").str());
        assert_eq!(
            r.get("bytes").u64(),
            du_files(&p),
            "size of {}",
            p.display()
        );
    }
    assert_eq!(j.get("total_bytes").u64(), du_files(&a) + du_files(&b));
}

#[test]
fn does_not_report_nested_targets() {
    let fx = Fx::new("nested");
    let nm = fx.project("a", 2, 2);
    fx.file("a/node_modules/pkg0/node_modules/inner/index.js", 10);
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(j.get("results").paths(), vec![s(&nm)]);
    // …but the nested one is counted in the parent's size
    assert_eq!(j.get("results").arr()[0].get("bytes").u64(), du_files(&nm));
}

#[test]
fn empty_tree_gives_empty_result() {
    let fx = Fx::new("empty");
    let (j, code) = fx.json(&["scan"]);
    assert_eq!(code, 0);
    assert_eq!(j.get("count").u64(), 0);
    assert!(j.get("results").arr().is_empty());
}

#[test]
fn many_projects_are_all_found_with_correct_sizes() {
    let fx = Fx::new("many");
    let mut want = Vec::new();
    for i in 0..60 {
        want.push(s(&fx.project(&format!("g{}/p{i}", i % 7), 3, 3)));
    }
    want.sort();
    for threads in ["1", "3", "16"] {
        let (j, _) = fx.json(&["scan", "-t", "node_modules", "-j", threads]);
        assert_eq!(j.get("results").paths(), want, "threads={threads}");
        let total: u64 = want.iter().map(|p| du_files(std::path::Path::new(p))).sum();
        assert_eq!(j.get("total_bytes").u64(), total, "threads={threads}");
    }
}

#[test]
fn multiple_targets_and_shortcut() {
    let fx = Fx::new("targets");
    let nm = fx.project("web", 1, 1);
    fx.file("web/turbo.json", 2); // npkill rule: .turbo only next to turbo.json(c)
    let turbo = fx.dir("web/.turbo");
    let next = fx.dir("web/.next");
    let (j, _) = fx.json(&["scan", "-t", ".turbo,.next"]);
    let mut want = vec![s(&turbo), s(&next)];
    want.sort();
    assert_eq!(j.get("results").paths(), want);
    let (j, _) = fx.json(&["scan", "--node-modules"]);
    assert_eq!(j.get("results").paths(), vec![s(&nm)]);
    let (j, _) = fx.json(&["scan"]); // default node profile has all three
    assert_eq!(j.get("count").u64(), 3);
}

#[test]
fn profiles_and_marker_files() {
    let fx = Fx::new("profiles");
    let rs = fx.dir("rs/target/release");
    fx.file("rs/Cargo.toml", 5);
    fx.dir("notrust/target/x"); // no Cargo.toml: must not match
    let pyc = fx.dir("py/__pycache__");
    let (j, _) = fx.json(&["scan", "-p", "rust,python"]);
    let mut want = vec![s(rs.parent().unwrap()), s(&pyc)];
    want.sort();
    assert_eq!(j.get("results").paths(), want);
    let out = fx.run(&["scan", "-p", "nope"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn contains_rules_dotnet_and_vite() {
    let fx = Fx::new("contains");
    let obj = fx.dir("app/obj");
    fx.file("app/obj/project.assets.json", 5);
    fx.dir("other/obj/x"); // no project.assets.json inside: not a build folder
    let (j, _) = fx.json(&["scan", "-p", "dotnet"]);
    assert_eq!(j.get("results").paths(), vec![s(&obj)]);
    let vite = fx.dir("web/.vite/deps");
    fx.dir("web2/.vite/other");
    let (j, _) = fx.json(&["scan", "-t", ".vite", "-p", "node"]); // last wins: node profile
    assert!(j
        .get("results")
        .paths()
        .contains(&s(vite.parent().unwrap())));
    assert!(!j.get("results").paths().iter().any(|p| p.contains("web2")));
}

#[test]
fn failed_candidate_is_scanned_as_a_normal_folder() {
    // npkill R21: `coverage` without a coverage file is entered like any folder
    let fx = Fx::new("r21");
    let inner = fx.project("coverage/x", 1, 1);
    let (j, _) = fx.json(&["scan"]);
    assert_eq!(j.get("results").paths(), vec![s(&inner)]);
}

#[test]
fn symlinks_are_never_followed_or_reported() {
    let fx = Fx::new("symlink");
    let real = fx.project("real", 1, 1);
    let outside = Fx::new("symlink-outside");
    let out_nm = outside.project("x", 1, 1);
    symlink(outside.p("x"), fx.p("link-to-outside")).unwrap(); // dir symlink: not followed
    fx.dir("proj");
    symlink(&out_nm, fx.p("proj/node_modules")).unwrap(); // a symlink *named* node_modules
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(j.get("results").paths(), vec![s(&real)]);
}

#[test]
fn excludes_hidden_and_default_ignores() {
    let fx = Fx::new("exclude");
    let a = fx.project("a", 1, 1);
    let b = fx.project("skipme/b", 1, 1);
    let h = fx.project(".hidden/c", 1, 1);
    let g = fx.project("repo/.git/d", 1, 1);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "-E", "skipme"]);
    let mut want = vec![s(&a), s(&h)];
    want.sort();
    assert_eq!(j.get("results").paths(), want);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "-x"]);
    let mut want = vec![s(&a), s(&b)];
    want.sort();
    assert_eq!(j.get("results").paths(), want);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--no-ignore-default"]);
    assert!(j.get("results").paths().contains(&s(&g)));
}

#[test]
fn sensitive_paths_hidden_unless_included() {
    let fx = Fx::new("sensitive");
    let ok = fx.project("code/a", 1, 1);
    let app = fx.project("Thing.app/Contents/Resources/app", 1, 1);
    let ext = fx.project("editor/extensions/foo", 1, 1);
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(j.get("results").paths(), vec![s(&ok)]);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--include-sensitive"]);
    let paths = j.get("results").paths();
    assert!(paths.contains(&s(&app)) && paths.contains(&s(&ext)));
    for r in j.get("results").arr() {
        assert_eq!(r.get("risky").bool(), r.get("path").str() != s(&ok));
    }
}

#[test]
fn home_library_is_skipped() {
    let fx = Fx::new("library");
    let home = fx.root.join("home");
    fs::create_dir_all(home.join("Library/Application Support/x/node_modules/a")).unwrap();
    fs::create_dir_all(home.join("code/p/node_modules/a")).unwrap();
    let out = fx.run_in(&home, &["scan", "-t", "node_modules", "--json"]);
    let j = Json::parse(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    assert_eq!(
        j.get("results").paths(),
        vec![s(&home.join("code/p/node_modules"))]
    );
}

#[test]
fn unreadable_directories_do_not_break_the_scan() {
    let fx = Fx::new("perm");
    let a = fx.project("a", 1, 1);
    let locked = fx.dir("locked");
    fx.project("locked/b", 1, 1);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let (j, code) = fx.json(&["scan", "-t", "node_modules"]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, 0);
    assert!(j.get("results").paths().contains(&s(&a)));
}

#[test]
fn weird_names_are_valid_json() {
    let fx = Fx::new("names");
    let p = fx.project("spaces and \"quotes\" \\ ünïcødé 🚀/x", 1, 1);
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(j.get("results").paths(), vec![s(&p)]);
}

// ───────────── filters, sorting, output ─────────────

#[test]
fn sort_min_size_limit() {
    let fx = Fx::new("sort");
    let small = fx.project("small", 1, 1);
    let big = fx.project("big", 10, 10);
    let mid = fx.project("mid", 4, 4);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "-s", "size"]);
    let order: Vec<String> = j
        .get("results")
        .arr()
        .iter()
        .map(|r| r.get("path").str().into())
        .collect();
    assert_eq!(order, vec![s(&big), s(&mid), s(&small)]);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "-s", "path"]);
    let order: Vec<String> = j
        .get("results")
        .arr()
        .iter()
        .map(|r| r.get("path").str().into())
        .collect();
    assert_eq!(order, vec![s(&big), s(&mid), s(&small)]); // big < mid < small alphabetically too
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--limit", "1"]);
    assert_eq!(j.get("results").paths(), vec![s(&big)]);
    let min = format!("{}", du_files(&mid));
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--min-size", &min]);
    let mut want = vec![s(&big), s(&mid)];
    want.sort();
    assert_eq!(j.get("results").paths(), want);
}

#[test]
fn min_size_units() {
    let fx = Fx::new("units");
    fx.project("a", 1, 1);
    for (arg, n) in [("1KB", 1), ("100MB", 0), ("0.5k", 1), ("1GiB", 0)] {
        let (j, _) = fx.json(&["scan", "-t", "node_modules", "--min-size", arg]);
        assert_eq!(j.get("count").u64(), n, "{arg}");
    }
    assert_eq!(
        fx.run(&["scan", "--min-size", "lots"]).status.code(),
        Some(2)
    );
}

#[test]
fn older_than_and_age_sort() {
    let fx = Fx::new("age");
    let old = fx.project("old", 1, 1);
    let new = fx.project("new", 1, 1);
    std::process::Command::new("touch")
        .args(["-t", "202501010000"])
        .arg(fx.p("old"))
        .arg(fx.p("old/package.json"))
        .status()
        .unwrap();
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--older-than", "90"]);
    assert_eq!(j.get("results").paths(), vec![s(&old)]);
    assert!(j.get("results").arr()[0].get("age_days").u64() >= 90);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "-s", "age"]);
    let first = j.get("results").arr()[0].get("path").str().to_string();
    assert_eq!(first, s(&old));
    let _ = new;
}

#[test]
fn json_schema_scan() {
    let fx = Fx::new("schema");
    fx.project("a", 1, 1);
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    for k in [
        "root",
        "target",
        "count",
        "total_bytes",
        "total",
        "elapsed_ms",
        "index",
        "results",
    ] {
        assert!(j.has(k), "missing {k}");
    }
    // first run: a full walk that writes an index (macOS), or no index at all (Linux)
    let want = if cfg!(target_os = "macos") {
        "full"
    } else {
        "off"
    };
    assert_eq!(j.get("index").str(), want);
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--no-index"]);
    assert_eq!(j.get("index").str(), "off");
    let r = &j.get("results").arr()[0];
    for k in [
        "path",
        "target",
        "bytes",
        "size",
        "risky",
        "project_mtime",
        "age_days",
    ] {
        assert!(r.has(k), "missing result.{k}");
    }
    assert_eq!(r.get("target").str(), "node_modules");
}

#[test]
fn ndjson_streams_one_valid_object_per_line() {
    let fx = Fx::new("ndjson");
    for i in 0..5 {
        fx.project(&format!("p{i}"), 1, 1);
    }
    let out = fx.run(&["scan", "-t", "node_modules", "--ndjson"]);
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<Json> = text.lines().map(|l| Json::parse(l).expect(l)).collect();
    assert_eq!(lines.len(), 6);
    assert!(lines[..5].iter().all(|l| l.get("event").str() == "result"));
    assert_eq!(lines[5].get("event").str(), "done");
    assert_eq!(lines[5].get("count").u64(), 5);
}

#[test]
fn text_output_when_not_a_tty() {
    let fx = Fx::new("text");
    let a = fx.project("a", 1, 1);
    let out = fx.run(&[]); // no subcommand + no TTY → scan as text, never the TUI
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains(&s(&a)));
}

#[test]
fn bad_usage_exits_2() {
    let fx = Fx::new("usage");
    for args in [
        vec!["--nope"],
        vec!["scan", "a", "b"],
        vec!["delete"],
        vec!["scan", "-j", "0"],
        vec!["scan", "/does/not/exist"],
    ] {
        assert_eq!(fx.run(&args).status.code(), Some(2), "{args:?}");
    }
    assert_eq!(fx.run(&["--help"]).status.code(), Some(0));
    assert_eq!(fx.run(&["--version"]).status.code(), Some(0));
}

// ───────────── deleting ─────────────

#[test]
fn delete_removes_exactly_the_given_folder() {
    let fx = Fx::new("del");
    let a = fx.project("a", 3, 3);
    let b = fx.project("b", 3, 3);
    let size = du_files(&a);
    let (j, code) = fx.json(&["delete", &s(&a)]);
    assert_eq!(code, 0);
    assert!(!exists(&a));
    assert!(exists(&b) && exists(&fx.p("a/package.json")));
    assert_eq!(j.get("freed_bytes").u64(), size);
    assert_eq!(j.get("deleted").paths(), vec![s(&a)]);
}

#[test]
fn delete_accepts_relative_paths() {
    let fx = Fx::new("rel");
    let a = fx.project("a", 1, 1);
    let (_, code) = fx.json(&["delete", "a/node_modules"]);
    assert_eq!(code, 0);
    assert!(!exists(&a));
}

#[test]
fn delete_refuses_everything_unsafe() {
    let fx = Fx::new("refuse");
    let src = fx.dir("proj/src");
    let file = fx.file("proj/node_modules_file", 10);
    let notrust = fx.dir("x/target");
    let risky = fx.project("Thing.app/Contents/app", 1, 1);
    let outside = Fx::new("refuse-outside");
    let target_out = outside.project("o", 1, 1);
    fx.dir("y");
    symlink(&target_out, fx.p("y/node_modules")).unwrap();
    let cases = [
        (s(&src), "not one of the targets"),
        (s(&file), "not a directory"),
        (s(&fx.p("missing/node_modules")), "cannot access"),
        (s(&fx.p("y/node_modules")), "symlink"),
        (s(&risky), "risky"),
    ];
    for (p, why) in &cases {
        let (j, code) = fx.json(&["delete", p]);
        assert_eq!(code, 1, "{p}");
        let r = &j.get("refused").arr()[0];
        assert!(
            r.get("reason").str().contains(why),
            "{p}: {}",
            r.get("reason").str()
        );
    }
    let (j, _) = fx.json(&["delete", "-p", "rust", &s(&notrust)]);
    assert!(j.get("refused").arr()[0]
        .get("reason")
        .str()
        .contains("Cargo.toml"));
    // nothing was touched
    assert!(
        exists(&src) && exists(&file) && exists(&notrust) && exists(&risky) && exists(&target_out)
    );
    assert!(fs::symlink_metadata(fx.p("y/node_modules"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn force_allows_risky_but_never_symlinks() {
    let fx = Fx::new("force");
    let risky = fx.project("Thing.app/Contents/app", 1, 1);
    let outside = Fx::new("force-outside");
    let o = outside.project("o", 1, 1);
    fx.dir("y");
    symlink(&o, fx.p("y/node_modules")).unwrap();
    let (_, code) = fx.json(&["delete", "--force", &s(&risky)]);
    assert_eq!(code, 0);
    assert!(!exists(&risky));
    let (_, code) = fx.json(&["delete", "--force", &s(&fx.p("y/node_modules"))]);
    assert_eq!(code, 1);
    assert!(exists(&o));
}

#[test]
fn deleting_never_follows_symlinks_inside_the_folder() {
    // The single most important safety property: content reachable through a
    // symlink inside node_modules must survive, in place (--wait) and after the
    // background reaper has emptied the trash.
    for mode in [&["--wait"][..], &[][..]] {
        let fx = Fx::new("inner-link");
        let nm = fx.project("a", 2, 2);
        let keep = Fx::new("inner-link-keep");
        let precious_dir = keep.dir("precious");
        let precious_file = keep.file("precious/data.txt", 100);
        let precious_single = keep.file("single.txt", 100);
        symlink(&precious_dir, nm.join("linked-dir")).unwrap();
        symlink(&precious_dir, nm.join("pkg0/lib/linked-dir")).unwrap();
        symlink(&precious_single, nm.join("pkg1/linked-file")).unwrap();
        let (_, code) = fx.json(&[&["delete", &s(&nm)][..], mode].concat());
        assert_eq!(code, 0);
        assert!(!exists(&nm));
        assert!(wait_trash_empty(&fx.trash(), WAIT), "reaper did not finish");
        assert!(
            exists(&precious_file) && exists(&precious_single),
            "symlink target was deleted! ({mode:?})"
        );
    }
}

#[test]
fn deleting_with_hardlinks_keeps_the_other_link() {
    for mode in [&["--wait"][..], &[][..]] {
        let fx = Fx::new("hardlink");
        let nm = fx.project("a", 1, 1);
        let keep = Fx::new("hardlink-keep");
        let original = keep.file("store/file.js", 500);
        fs::hard_link(&original, nm.join("pkg0/lib/hard.js")).unwrap();
        let (_, code) = fx.json(&[&["delete", &s(&nm)][..], mode].concat());
        assert_eq!(code, 0);
        assert!(wait_trash_empty(&fx.trash(), WAIT), "reaper did not finish");
        assert_eq!(fs::read(&original).unwrap().len(), 500, "{mode:?}");
    }
}

#[test]
fn dry_run_deletes_nothing() {
    let fx = Fx::new("dry");
    let a = fx.project("a", 2, 2);
    let (j, code) = fx.json(&["delete", "--dry-run", &s(&a)]);
    assert_eq!(code, 0);
    assert!(exists(&a));
    assert_eq!(j.get("would_delete").paths(), vec![s(&a)]);
    assert!(j.get("dry_run").bool());
    let (j, _) = fx.json(&["delete-all", "--dry-run", "-t", "node_modules"]);
    assert!(exists(&a));
    assert_eq!(j.get("would_delete").paths(), vec![s(&a)]);
}

#[test]
fn delete_all_needs_yes_and_respects_filters() {
    let fx = Fx::new("delall");
    let small = fx.project("small", 1, 1);
    let big = fx.project("big", 10, 10);
    let risky = fx.project("Thing.app/Contents/app", 1, 1);
    assert_eq!(
        fx.run(&["delete-all", "-t", "node_modules"]).status.code(),
        Some(2)
    );
    assert!(exists(&small) && exists(&big));
    let min = format!("{}", du_files(&big));
    let (j, code) = fx.json(&["delete-all", "-y", "-t", "node_modules", "--min-size", &min]);
    assert_eq!(code, 0);
    assert!(!exists(&big) && exists(&small) && exists(&risky));
    assert_eq!(j.get("deleted").paths(), vec![s(&big)]);
    let (_, code) = fx.json(&[
        "delete-all",
        "-y",
        "-t",
        "node_modules",
        "--include-sensitive",
    ]);
    assert_eq!(code, 1); // risky one is refused without --force
    assert!(!exists(&small) && exists(&risky));
}

#[test]
fn delete_reports_partial_failure() {
    let fx = Fx::new("partial");
    let a = fx.project("a", 2, 2);
    let locked = a.join("pkg0/lib");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let (j, code) = fx.json(&["delete", "--wait", &s(&a)]);
    assert!(!j.get("background").bool());
    if unsafe_is_root() {
        return; // root can delete anyway
    }
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, 1);
    assert_eq!(j.get("failed").arr().len(), 1);
    assert!(exists(&locked));
}

// ───────────── background deletion (trash + reaper) ─────────────

#[test]
fn background_delete_is_instant_and_the_reaper_frees_the_space() {
    let fx = Fx::new("bg");
    let a = fx.project("a", 5, 20);
    let b = fx.project("b", 2, 2);
    let size = du_files(&a);
    let (j, code) = fx.json(&["delete", &s(&a)]);
    assert_eq!(code, 0);
    assert!(j.get("background").bool());
    assert_eq!(j.get("freed_bytes").u64(), size);
    // gone from the project right away …
    assert!(!exists(&a));
    assert!(exists(&fx.p("a/package.json")) && exists(&b));
    // … moved into the trash folder in the (fixture) cache, which has a marker file …
    assert!(fx.trash().join(".purgeon-trash").is_file());
    // … and the detached reaper empties it.
    assert!(wait_trash_empty(&fx.trash(), WAIT), "trash not emptied");
    assert!(exists(&b) && du_files(&b) > 0);
    // no trash folder is ever left next to the project in this case
    assert!(!exists(&fx.p("a/.purgeon-trash")));
}

#[test]
fn delete_all_in_background() {
    let fx = Fx::new("bg-all");
    let ps: Vec<_> = (0..8).map(|i| fx.project(&format!("p{i}"), 2, 3)).collect();
    let (j, code) = fx.json(&["delete-all", "-y", "-t", "node_modules"]);
    assert_eq!(code, 0);
    assert!(j.get("background").bool());
    assert_eq!(j.get("deleted").arr().len(), 8);
    assert!(ps.iter().all(|p| !exists(p)));
    assert!(wait_trash_empty(&fx.trash(), WAIT));
    // a scan afterwards finds nothing (and never reports the trash)
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(j.get("count").u64(), 0);
}

#[test]
fn delete_all_without_sizes() {
    let fx = Fx::new("bg-nosize");
    let a = fx.project("a", 2, 2);
    let (j, code) = fx.json(&["delete-all", "-y", "-t", "node_modules", "--no-size"]);
    assert_eq!(code, 0);
    assert!(!exists(&a) && exists(&fx.p("a/package.json")));
    assert_eq!(j.get("deleted").paths(), vec![s(&a)]);
    assert_eq!(j.get("freed_bytes").u64(), 0);
    assert!(wait_trash_empty(&fx.trash(), WAIT));
}

#[test]
fn wait_deletes_in_place_without_a_trash() {
    let fx = Fx::new("wait");
    let a = fx.project("a", 3, 3);
    let size = du_files(&a);
    let (j, code) = fx.json(&["delete", "--wait", &s(&a)]);
    assert_eq!(code, 0);
    assert!(!j.get("background").bool());
    assert_eq!(j.get("freed_bytes").u64(), size);
    assert!(!exists(&a));
    assert!(!exists(&fx.trash()));
    assert!(!exists(&fx.p("a/.purgeon-trash")));
}

#[test]
fn sibling_trash_when_the_cache_folder_is_unusable() {
    // XDG_CACHE_HOME is a regular file, so no trash folder can be made there:
    // the folder is moved into a trash folder next to it, which the reaper
    // empties and then removes.
    let fx = Fx::new("sibling");
    let a = fx.project("a", 3, 5);
    let b = fx.project("b", 1, 1);
    let bogus = fx.root.join("not-a-dir");
    fs::write(&bogus, "x").unwrap();
    let out = fx.run_env(
        &fx.work(),
        &["delete", &s(&a), "--json"],
        &[("XDG_CACHE_HOME", &bogus)],
    );
    let j = Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(j.get("background").bool());
    assert!(!exists(&a));
    let sib = fx.p("a/.purgeon-trash");
    assert!(wait_gone(&sib, WAIT), "sibling trash not removed");
    assert!(exists(&fx.p("a/package.json")) && exists(&b));
    assert_eq!(fs::read(&bogus).unwrap(), b"x");
}

#[test]
fn scans_never_report_or_enter_trash_folders() {
    let fx = Fx::new("skip-trash");
    let t = fx.dir("a/.purgeon-trash");
    fs::write(t.join(".purgeon-trash"), "marker").unwrap();
    fx.project("a/.purgeon-trash/123", 1, 1);
    fx.dir("a/.purgeon-trash/node_modules");
    let (j, _) = fx.json(&["scan", "-t", "node_modules", "--no-ignore-default"]);
    assert_eq!(j.get("count").u64(), 0);
}

#[test]
fn reaper_never_touches_a_folder_without_the_marker() {
    let fx = Fx::new("reap-safety");
    // right name, no marker
    let no_mark = fx.dir("x/.purgeon-trash");
    fx.file("x/.purgeon-trash/keep/a.js", 10);
    // marker, wrong name
    let wrong = fx.dir("y/trash");
    fx.file("y/trash/.purgeon-trash", 5);
    fx.file("y/trash/keep/b.js", 10);
    // marker is a symlink to a file, not a file
    let fake = fx.dir("z/.purgeon-trash");
    let real_file = fx.file("z/realfile", 5);
    symlink(&real_file, fake.join(".purgeon-trash")).unwrap();
    fx.file("z/.purgeon-trash/keep/c.js", 10);
    // the trash folder itself is a symlink to a real trash folder
    let real = fx.dir("w/real");
    fx.file("w/real/.purgeon-trash", 5);
    fx.file("w/real/keep/d.js", 10);
    symlink(&real, fx.p("w/.purgeon-trash")).unwrap();
    for d in [&no_mark, &wrong, &fake, &fx.p("w/.purgeon-trash")] {
        let out = fx.run(&["__reap", &s(d)]);
        assert!(out.status.success());
    }
    assert!(exists(&fx.p("x/.purgeon-trash/keep/a.js")));
    assert!(exists(&fx.p("y/trash/keep/b.js")));
    assert!(exists(&fx.p("z/.purgeon-trash/keep/c.js")));
    assert!(exists(&fx.p("z/realfile")));
    assert!(exists(&fx.p("w/real/keep/d.js")));
}

#[test]
fn reaper_unlinks_symlinks_in_the_trash_without_following_them() {
    let fx = Fx::new("reap-links");
    let keep = Fx::new("reap-links-keep");
    let precious = keep.file("precious/data.txt", 100);
    let t = fx.dir("t/.purgeon-trash");
    fs::write(t.join(".purgeon-trash"), "marker").unwrap();
    symlink(keep.p("precious"), t.join("1-dirlink")).unwrap();
    symlink(&precious, t.join("2-filelink")).unwrap();
    fx.file("t/.purgeon-trash/3-dir/x.js", 10);
    symlink(keep.p("precious"), t.join("3-dir/inner-link")).unwrap();
    assert!(fx.run(&["__reap", &s(&t)]).status.success());
    assert!(trash_entries(&t).is_empty() || !exists(&t));
    assert_eq!(fs::read(&precious).unwrap().len(), 100);
}

#[test]
fn reaper_big_files_first_keeps_links_targets_and_hard_links() {
    // Big files are unlinked in a pass of their own: it must be as careful as the full one.
    const BIG: usize = 2_000_000;
    let fx = Fx::new("reap-big");
    let keep = Fx::new("reap-big-keep");
    let behind_dir = keep.file("precious/big.bin", BIG);
    let behind_file = keep.file("single.bin", BIG);
    let shared = keep.file("store/shared.bin", BIG);
    let nm = fx.project("a", 2, 2);
    fx.file("a/node_modules/pkg0/native.node", BIG);
    symlink(keep.p("precious"), nm.join("pkg0/dirlink")).unwrap();
    symlink(&behind_file, nm.join("pkg1/filelink")).unwrap();
    fs::hard_link(&shared, nm.join("pkg1/hard.bin")).unwrap();
    let (_, code) = fx.json(&["delete", &s(&nm)]);
    assert_eq!(code, 0);
    assert!(wait_trash_empty(&fx.trash(), WAIT));
    for f in [&behind_dir, &behind_file, &shared] {
        assert_eq!(fs::read(f).unwrap().len(), BIG, "{f:?}");
    }
}

#[test]
fn reaper_unlocks_read_only_folders() {
    let fx = Fx::new("reap-ro");
    let a = fx.project("a", 2, 2);
    for d in ["pkg0/lib", "pkg0", "pkg1/lib"] {
        fs::set_permissions(a.join(d), fs::Permissions::from_mode(0o555)).unwrap();
    }
    let (j, code) = fx.json(&["delete", &s(&a)]);
    assert_eq!(code, 0, "{j:?}");
    assert!(!exists(&a));
    assert!(
        wait_trash_empty(&fx.trash(), WAIT),
        "read-only folder left in trash"
    );
}

#[test]
fn read_only_top_folder_is_reported_not_lost() {
    // Moving a read-only directory to another parent needs write access to it (Linux);
    // then the in-place delete runs, and whatever it cannot delete is reported.
    let fx = Fx::new("ro-top");
    let a = fx.project("a", 1, 1);
    fs::set_permissions(&a, fs::Permissions::from_mode(0o555)).unwrap();
    let (j, code) = fx.json(&["delete", &s(&a)]);
    if unsafe_is_root() {
        assert_eq!(code, 0);
        return;
    }
    fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap_or(());
    let gone = !exists(&a);
    // either it was moved (macOS allows it) and the reaper empties it, or it failed loudly
    if gone {
        assert_eq!(code, 0);
        assert!(wait_trash_empty(&fx.trash(), WAIT));
    } else {
        assert_eq!(code, 1);
        assert_eq!(j.get("failed").arr().len(), 1);
    }
}

#[test]
fn leftovers_are_resumed_at_startup() {
    let fx = Fx::new("resume");
    let keep = Fx::new("resume-keep");
    let precious = keep.file("precious.txt", 100);
    let t = fx.trash();
    fs::create_dir_all(t.join("111-old/pkg/lib")).unwrap();
    fs::write(t.join(".purgeon-trash"), "marker").unwrap();
    fs::write(t.join("111-old/pkg/lib/a.js"), vec![b'x'; 5000]).unwrap();
    symlink(&precious, t.join("111-old/pkg/link")).unwrap();
    // any normal command notices the leftovers and starts a reaper
    assert!(fx.run(&["scan"]).status.success());
    assert!(wait_trash_empty(&t, WAIT), "leftovers not resumed");
    assert!(t.join(".purgeon-trash").is_file(), "marker must stay");
    assert_eq!(fs::read(&precious).unwrap().len(), 100);
}

#[test]
fn dry_run_never_moves_anything_to_the_trash() {
    let fx = Fx::new("dry-trash");
    let a = fx.project("a", 1, 1);
    fx.json(&["delete-all", "-y", "--dry-run", "-t", "node_modules"]);
    assert!(exists(&a));
    assert!(trash_entries(&fx.trash()).is_empty());
}

fn unsafe_is_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout.starts_with(b"0\n"))
        .unwrap_or(false)
}

// ───────────── size cache ─────────────

#[test]
fn cache_is_reused_and_invalidated_by_installs() {
    let fx = Fx::new("cache");
    let a = fx.project("a", 2, 2);
    let (j1, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert!(fx.root.join("cache/purgeon/sizes.tsv").exists());
    let first = j1.get("total_bytes").u64();
    // Change contents without touching any signature input: cached (stale) size is reused …
    fs::write(a.join("pkg0/lib/f0.js"), vec![b'y'; 200_000]).unwrap();
    let (j2, _) = fx.json(&["scan", "-t", "node_modules", "--no-index"]);
    assert_eq!(j2.get("total_bytes").u64(), first, "cache should be used");
    // … unless the change journal (macOS) saw the change: then it is measured again …
    if cfg!(target_os = "macos") {
        let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
        assert_eq!(j.get("index").str(), "incremental");
        assert_eq!(j.get("total_bytes").u64(), du_files(&a));
    }
    // … --no-cache re-measures …
    let (j3, _) = fx.json(&["scan", "-t", "node_modules", "--no-cache"]);
    assert_eq!(j3.get("total_bytes").u64(), du_files(&a));
    // … and an "install" (the package manager rewrites its lockfile) invalidates it.
    std::thread::sleep(Duration::from_millis(20));
    fs::write(a.join(".package-lock.json"), "{\"changed\":true}").unwrap();
    let (j4, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(j4.get("total_bytes").u64(), du_files(&a));
}

#[test]
fn cache_ignores_folders_without_lockfiles() {
    let fx = Fx::new("nocache");
    let nm = fx.dir("a/node_modules/x");
    fx.file("a/node_modules/x/i.js", 10);
    fx.json(&["scan", "-t", "node_modules"]);
    fs::write(nm.join("big.js"), vec![b'z'; 100_000]).unwrap();
    let (j, _) = fx.json(&["scan", "-t", "node_modules"]);
    assert_eq!(
        j.get("total_bytes").u64(),
        du_files(&fx.p("a/node_modules"))
    );
}

#[test]
fn tests_never_write_the_real_cache() {
    // Guard for the test harness itself.
    let fx = Fx::new("guard");
    let out = fx.run(&["scan"]);
    assert!(out.status.success());
    assert!(fx
        .root
        .starts_with(std::env::temp_dir().canonicalize().unwrap()));
}
