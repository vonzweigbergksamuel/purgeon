//! Black-box tests of the purgeon binary. Every test builds its own fixture tree
//! in a temp dir; nothing outside it is read for results or ever deleted.

mod common;
use common::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(60);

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
    // symlink inside node_modules must survive, when we wait for the space and when
    // the background reaper frees it.
    for mode in [&[][..], &["--background"][..]] {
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
    for mode in [&[][..], &["--background"][..]] {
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

/// Only macOS lets a normal user make a file undeletable (`chflags uchg`).
#[cfg(target_os = "macos")]
#[test]
fn space_that_cannot_be_freed_is_reported() {
    let chflags = |f: &str, p: &std::path::Path| {
        assert!(std::process::Command::new("chflags")
            .args(["-R", f])
            .arg(p)
            .status()
            .unwrap()
            .success());
    };
    let fx = Fx::new("stuck");
    let a = fx.project("a", 2, 2);
    let b = fx.project("b", 1, 1);
    chflags("uchg", &a.join("pkg0/lib/f0.js"));
    let (j, code) = fx.json(&["delete", &s(&a), &s(&b)]);
    let left = trash_entries(&fx.trash());
    // The reaper cannot either; it leaves a note, and the next run says so.
    fx.run(&["__reap", &s(&fx.trash())]);
    let next = fx.run(&["scan"]);
    chflags("nouchg", &fx.trash());
    assert_eq!(code, 1);
    assert_eq!(j.get("deleted").paths(), vec![s(&b)]);
    assert_eq!(j.get("failed").paths(), vec![s(&a)]);
    let why = j.get("failed").arr()[0].get("error").str();
    assert!(why.contains("could not be freed"), "{why}");
    assert_eq!(left.len(), 1);
    let err = String::from_utf8_lossy(&next.stderr).into_owned();
    assert!(err.contains("still take up space"), "{err}");
}

// ───────────── background deletion (trash + reaper) ─────────────

#[test]
fn background_flag_returns_early_and_the_reaper_frees_the_space() {
    let fx = Fx::new("bg");
    let a = fx.project("a", 5, 20);
    let b = fx.project("b", 2, 2);
    let size = du_files(&a);
    let (j, code) = fx.json(&["delete", "--background", &s(&a)]);
    assert_eq!(code, 0);
    assert!(j.get("background").bool());
    // nothing is claimed as freed that is not
    assert_eq!(j.get("freed_bytes").u64(), 0);
    assert_eq!(j.get("pending_bytes").u64(), size);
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
    let (j, code) = fx.json(&["delete-all", "-y", "-t", "node_modules", "--background"]);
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
    let size = du_files(&a);
    let (j, code) = fx.json(&["delete-all", "-y", "-t", "node_modules", "--no-size"]);
    assert_eq!(code, 0);
    assert!(!exists(&a) && exists(&fx.p("a/package.json")));
    assert_eq!(j.get("deleted").paths(), vec![s(&a)]);
    assert_eq!(j.get("freed_bytes").u64(), size, "counted while deleting");
}

#[test]
fn delete_returns_when_the_space_is_free() {
    // --wait is the default; it stays accepted.
    for mode in [&[][..], &["--wait"][..]] {
        let fx = Fx::new("wait");
        let a = fx.project("a", 3, 3);
        fx.file("a/node_modules/pkg0/big.node", 1_000_000);
        let size = du_files(&a);
        let (j, code) = fx.json(&[&["delete", &s(&a)][..], mode].concat());
        // no waiting here: everything must be gone already
        assert!(trash_entries(&fx.trash()).is_empty());
        assert_eq!(code, 0);
        assert!(!j.get("background").bool());
        assert_eq!(j.get("freed_bytes").u64(), size);
        assert_eq!(j.get("pending_bytes").u64(), 0);
        assert!(!exists(&a) && exists(&fx.p("a/package.json")));
        assert!(!exists(&fx.p("a/.purgeon-trash")));
    }
}

#[test]
fn many_folders_with_few_file_handles() {
    // Open files must not grow with the number of folders (macOS allows 256 by default).
    for mode in ["", "--background"] {
        let fx = Fx::new("many");
        for i in 0..300 {
            fx.project(&format!("p{i}"), 1, 1);
        }
        let sh =
            format!("ulimit -n 128; exec '{BIN}' delete */node_modules --no-size --json {mode}");
        let out = fx.command("sh").args(["-c", &sh]).output().unwrap();
        let j = Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
        assert_eq!(out.status.code(), Some(0), "{:?}", j.get("failed"));
        assert_eq!(j.get("deleted").arr().len(), 300);
        assert!(wait_trash_empty(&fx.trash(), WAIT));
    }
}

#[test]
fn ctrl_c_hands_the_rest_to_the_background() {
    in_time(|| {
        let fx = Fx::new("ctrl-c");
        let ps: Vec<_> = (0..4)
            .map(|i| fx.project(&format!("p{i}"), 15, 50))
            .collect();
        let child = fx
            .command(BIN)
            .args([
                "delete-all",
                "-y",
                "-t",
                "node_modules",
                "--json",
                "-j",
                "1",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for p in &ps {
            assert!(wait_gone(p, WAIT));
        }
        signal(&child, INT);
        let out = child.wait_with_output().unwrap();
        let j = Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
        if out.status.code() == Some(0) {
            return false;
        }
        assert_eq!(out.status.code(), Some(130), "{j:?}");
        assert!(j.get("background").bool());
        assert_eq!(j.get("deleted").arr().len(), 4);
        assert!(j.get("pending_bytes").u64() > 0);
        // no project is left with half a folder, and the reaper finishes the job
        assert!(ps.iter().all(|p| !exists(p)));
        assert!(wait_trash_empty(&fx.trash(), WAIT));
        true
    });
}

#[test]
fn a_repeated_term_or_hangup_does_not_break_the_handover() {
    // `kill` on a process group reaches purgeon twice when a launcher (npx) passes it on.
    for sig in [HUP, TERM] {
        in_time(|| {
            let fx = Fx::new("twice");
            let a = fx.project("a", 40, 50);
            let mut child = fx
                .command(BIN)
                .args(["delete", &s(&a), "--no-size", "-j", "1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            assert!(wait_gone(&a, WAIT));
            while child.try_wait().unwrap().is_none() {
                signal(&child, sig);
            }
            let status = child.wait().unwrap();
            if status.code() == Some(0) {
                return false;
            }
            assert_eq!(status.code(), Some(130), "signal {sig}: {status}");
            assert!(wait_trash_empty(&fx.trash(), WAIT), "signal {sig}");
            true
        });
    }
}

/// From "How much" (where `-t` starts) to the list, once everything is found.
fn to_the_list(t: &mut Term) {
    t.wait_for("scanned in", WAIT);
    t.press("m");
    t.wait_for("space delete this", WAIT);
}

/// A TUI that is freeing the space of one big deleted folder.
fn tui_deleting(fx: &Fx) -> Term {
    let a = fx.project("a", 40, 50);
    let mut t = Term::start(fx, &["-t", "node_modules", "-j", "1"]);
    to_the_list(&mut t);
    t.press(" ");
    assert!(wait_gone(&a, WAIT));
    t
}

#[test]
fn the_tui_deletes_the_selection_after_a_yes() {
    let fx = Fx::new("tui-select");
    let [a, b, c] = [("a", 9), ("b", 6), ("c", 3)].map(|(p, n)| fx.project(p, n, 5));
    let mut t = Term::start(&fx, &["-t", "node_modules"]);
    to_the_list(&mut t);
    t.press("tt ");
    t.wait_for("Delete 2 folders", WAIT);
    t.press("n");
    t.wait_for("space delete 2 selected", WAIT);
    assert!(
        exists(&a) && exists(&b) && exists(&c),
        "nothing without a yes"
    );
    t.press(" y");
    assert!(wait_gone(&a, WAIT) && wait_gone(&b, WAIT));
    t.wait_for(" freed", WAIT);
    t.press("q");
    assert_eq!(t.child.wait().unwrap().code(), Some(0));
    t.wait_for("deleted 2 folder(s), freed", WAIT);
    assert!(exists(&c), "not selected");
}

#[test]
fn the_demo_looks_at_no_file_and_deletes_none() {
    let fx = Fx::new("tui-demo");
    let a = fx.project("a", 3, 5);
    // left over from an interrupted delete: a real run would finish the job
    let trash = fx.trash();
    fs::create_dir_all(trash.join("1-0")).unwrap();
    fs::write(trash.join(".purgeon-trash"), "").unwrap();
    fs::write(trash.join("1-0/file"), "x").unwrap();
    let everything = || {
        let out = fx.command("ls").arg("-lAR").arg(&fx.root).output();
        String::from_utf8(out.unwrap().stdout).unwrap()
    };
    let before = everything();
    let mut t = Term::start(&fx, &["--demo"]);
    t.wait_for("DEMO, nothing is real", WAIT);
    t.wait_for("scanned in", WAIT);
    t.press("a\ru\r");
    t.wait_for("(demo)", WAIT);
    t.press("y");
    t.wait_for("freeing", WAIT);
    t.press("q");
    assert_eq!(t.child.wait().unwrap().code(), Some(0));
    t.wait_for("(demo: nothing was)", WAIT);
    assert!(!t.shows("a/node_modules") && exists(&a));
    assert_eq!(everything(), before);

    let out = fx.run(&["delete-all", "-y", "--demo"]);
    assert_eq!(out.status.code(), Some(2), "a demo is never a real delete");
    assert_eq!(everything(), before);
    fs::remove_dir_all(&trash).unwrap(); // or the fixture waits for it
}

#[test]
fn safe_keeps_projects_in_use_and_unsaved_work() {
    let fx = Fx::new("tui-safe");
    let old = fx.project("old", 2, 3);
    let [edited, wanted] = ["edited", "zz-old"].map(|p| fx.project(p, 2, 3));
    fx.file("edited/src/index.js", 10);
    let main = fx.dir("main");
    fx.file("main/pubspec.yaml", 10); // `build` next to it is a build folder
    fx.git(&main, &["init", "-q", "-b", "trunk"]);
    fx.git(&main, &["commit", "-q", "--allow-empty", "-m", "a"]);
    let tree = |path: &str| {
        let dir = main.join(path);
        fx.git(&main, &["worktree", "add", "-q", dir.to_str().unwrap()]);
        dir
    };
    let saved = tree(".claude/worktrees/saved");
    fx.file("main/.claude/worktrees/saved/package.json", 10);
    fx.file("main/.claude/worktrees/saved/node_modules/a.js", 5000);
    fs::write(main.join(".git/info/exclude"), "node_modules\n.cache\n").unwrap();
    fx.git(&saved, &["add", "."]);
    fx.git(&saved, &["commit", "-q", "-m", "b"]);
    let unsaved = tree(".claude/worktrees/unsaved");
    let build = tree("build");
    let outer = tree(".claude/worktrees/outer");
    let inner = outer.join(".cache/clone"); // neither the scan nor git looks in there
    fs::create_dir_all(&inner).unwrap();
    fx.git(&inner, &["init", "-q"]);
    for d in [&unsaved, &build, &inner] {
        fs::write(d.join("idea.txt"), "only here").unwrap();
    }
    fx.age();
    fx.file("edited/src/index.js", 11); // the time of its folder stays as it was

    let mut t = Term::start(&fx, &[]);
    t.wait_for("scanned in", WAIT);
    t.press("a\r");
    t.wait_for("How much of it should go?", WAIT);
    t.press("\r");
    t.wait_for("in 3 of 3 folders will be deleted", WAIT);
    t.press("/zz-\r "); // unchoose one
    t.wait_for("Nothing chosen, 1 folder left", WAIT);
    t.press("\x1b");
    t.wait_for("in 2 of 3 folders will be deleted", WAIT);
    t.press("\r");
    t.wait_for("Delete 2 folders", WAIT);
    assert!(exists(&old) && exists(&saved), "nothing without a yes");
    t.press("y");
    assert!(wait_gone(&old, WAIT) && wait_gone(&saved, WAIT));
    t.wait_for("✓ ", WAIT);
    t.press("q");
    assert_eq!(t.child.wait().unwrap().code(), Some(0));
    // the node_modules in the worktree went along: it is not one more
    t.wait_for("deleted 2 folder(s)", WAIT);
    assert!(exists(&edited), "changed today");
    assert!(exists(&wanted), "unchosen");
    for d in [&unsaved, &build, &inner] {
        assert!(exists(&d.join("idea.txt")), "unsaved work in {d:?}");
    }
    // git knows it is gone, and its branch is still there: it can be checked out again.
    assert!(!exists(&main.join(".git/worktrees/saved")));
    fx.git(&main, &["checkout", "-q", "saved"]);
}

#[test]
fn a_repository_that_appears_after_the_scan_keeps_its_worktree() {
    let fx = Fx::new("tui-late");
    let main = fx.dir("main");
    fx.git(&main, &["init", "-q", "-b", "trunk"]);
    fs::write(main.join(".gitignore"), ".cache\n").unwrap();
    fx.git(&main, &["add", "."]);
    fx.git(&main, &["commit", "-q", "-m", "a"]);
    let tree = fx.p("tree");
    fx.git(&main, &["worktree", "add", "-q", tree.to_str().unwrap()]);
    fx.age();
    let mut t = Term::start(&fx, &[]);
    t.wait_for("scanned in", WAIT);
    t.press("a\r\r");
    t.wait_for("in 1 of 1 folder will be deleted", WAIT);
    let clone = fx.dir("tree/.cache/clone");
    fx.git(&clone, &["init", "-q"]);
    t.press("\r");
    t.wait_for("There is no undo", WAIT);
    t.press("y");
    t.wait_for("1 failed: kept, it has unsaved work now", WAIT);
    t.press("q");
    t.child.wait().unwrap();
    assert!(exists(&clone));
}

#[test]
fn a_checkout_named_like_a_target_is_not_a_target() {
    let fx = Fx::new("checkout-target");
    let real = fx.project("a", 1, 1);
    let checkout = fx.project("b", 1, 1);
    fx.git(&checkout, &["init", "-q"]);
    let (j, _) = fx.json(&["scan"]);
    assert_eq!(j.get("results").paths(), [s(&real)]);
    let (j, code) = fx.json(&["delete", &s(&checkout)]);
    assert_eq!(code, 1);
    let why = j.get("refused").arr()[0].get("reason").str();
    assert!(why.contains("is a git checkout"), "{why}");
    assert!(exists(&checkout));
    let (_, code) = fx.json(&["delete", "--force", &s(&checkout)]);
    assert_eq!(code, 0);
    assert!(!exists(&checkout));
}

#[test]
fn the_tui_respects_filters_and_refuses_a_limit() {
    let fx = Fx::new("tui-filters");
    fx.project("small", 1, 1);
    fx.file("big/node_modules/blob", 3_000_000);
    let mut t = Term::start(&fx, &["-t", "node_modules", "--min-size", "2MB"]);
    to_the_list(&mut t);
    t.wait_for("can be freed in 1 folder", WAIT);
    t.press("q");
    t.child.wait().unwrap();
    let mut t = Term::start(&fx, &["--limit", "1"]);
    t.wait_for("--limit works with scan and delete-all", WAIT);
    assert_eq!(t.child.wait().unwrap().code(), Some(2));
}

#[test]
fn a_dry_run_in_the_tui_deletes_nothing() {
    let fx = Fx::new("tui-dry");
    let a = fx.project("a", 3, 5);
    let mut t = Term::start(&fx, &["-t", "node_modules", "--dry-run"]);
    t.wait_for("DRY RUN, nothing is deleted", WAIT);
    to_the_list(&mut t);
    t.press(" ");
    t.wait_for("Would have been deleted", WAIT);
    t.press("q");
    assert_eq!(t.child.wait().unwrap().code(), Some(0));
    assert!(exists(&a.join(".package-lock.json")));
}

#[test]
fn leaving_the_tui_hands_the_rest_to_the_background() {
    in_time(|| {
        let fx = Fx::new("tui-q");
        let mut t = tui_deleting(&fx);
        t.press("q");
        assert_eq!(t.child.wait().unwrap().code(), Some(0));
        t.wait_for("deleted 1 folder(s), freed", WAIT);
        t.wait_for(".\r\n", WAIT); // the whole line
        if !t.shows("the rest is being freed in the background") {
            return false;
        }
        assert!(wait_trash_empty(&fx.trash(), WAIT));
        true
    });
}

#[test]
fn a_closed_terminal_hands_the_rest_to_the_background() {
    for sig in [HUP, TERM] {
        let fx = Fx::new("tui-hup");
        let mut t = tui_deleting(&fx);
        signal(&t.child, sig);
        assert_eq!(t.child.wait().unwrap().code(), Some(130), "signal {sig}");
        assert!(
            wait_trash_empty(&fx.trash(), WAIT),
            "signal {sig}: space lost"
        );
        assert!(exists(&fx.p("a/package.json")));
    }
}

#[test]
fn an_interrupted_delete_in_place_is_reported() {
    in_time(|| {
        // Without a trash folder nothing can finish the job: say so, and say what was not begun.
        let fx = Fx::new("in-place-int");
        let a = fx.project("a", 40, 50);
        let bogus = fx.root.join("not-a-dir");
        fs::write(&bogus, "x").unwrap();
        let child = fx
            .command(BIN)
            .args(["delete", &s(&a), "--no-size", "--json", "-j", "1"])
            .env("XDG_CACHE_HOME", &bogus)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(wait_gone(&a.join(".package-lock.json"), WAIT)); // it has begun
        signal(&child, INT);
        let out = child.wait_with_output().unwrap();
        let j = Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
        if j.get("failed").arr().is_empty() {
            // Done before the signal, or (exit code 130) just as it arrived.
            assert!(!exists(&a), "{j:?}");
            return false;
        }
        assert_eq!(out.status.code(), Some(130), "{j:?}");
        let why = j.get("failed").arr()[0].get("error").str();
        assert!(why.contains("interrupted while deleting"), "{why}");
        true
    });
}

#[test]
fn an_empty_or_relative_cache_setting_counts_as_not_set() {
    for dir in ["", "rel/cache"] {
        let fx = Fx::new("xdg");
        let a = fx.project("a", 1, 1);
        let args = ["delete", &s(&a), "--json"];
        let out = fx.run_env(&fx.work(), &args, &[("XDG_CACHE_HOME", dir.as_ref())]);
        assert_eq!(out.status.code(), Some(0));
        assert!(!exists(&a));
        assert!(!exists(&fx.p("purgeon")) && !exists(&fx.p("rel")));
        let trash = fx.root.join("home/.cache/purgeon/.purgeon-trash");
        assert!(trash.is_dir() && trash_entries(&trash).is_empty());
    }
}

#[test]
fn paths_need_not_be_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let fx = Fx::new("bytes");
    let trash = fx.dir("ok/.purgeon-trash");
    fx.file("ok/.purgeon-trash/.purgeon-trash", 5);
    fx.file("ok/.purgeon-trash/1-old/x.js", 10);
    let odd = fx
        .work()
        .join(std::ffi::OsStr::from_bytes(b"bad\xff/.purgeon-trash"));
    // (macOS refuses to create such a folder; naming it must still not stop the reaper)
    let made = fs::create_dir_all(odd.join("1-old")).is_ok();
    if made {
        fs::write(odd.join(".purgeon-trash"), "marker").unwrap();
    }
    let out = fx
        .command(BIN)
        .arg("__reap")
        .args([&odd, &trash])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!exists(&trash) && !exists(&odd));
}

#[test]
fn apple_double_files_do_not_keep_a_trash_folder() {
    // On disks without extended attributes, macOS puts `._x` next to `x`.
    let fx = Fx::new("apple-double");
    let t = fx.dir("a/.purgeon-trash");
    fx.file("a/.purgeon-trash/.purgeon-trash", 5);
    fx.file("a/.purgeon-trash/._.purgeon-trash", 5);
    let list = fx.root.join("cache/purgeon/trashes");
    fs::create_dir_all(&list).unwrap();
    fs::write(list.join("1"), s(&t)).unwrap();
    assert!(fx.run(&["scan"]).status.success());
    assert!(!exists(&t), "left behind");
}

#[cfg(target_os = "macos")]
#[test]
fn nothing_is_left_behind_on_an_exfat_disk() {
    for mode in [&[][..], &["--background"][..]] {
        let fx = Fx::new("exfat");
        let disk = Disk::mount(&fx, "disk", "ExFAT");
        let a = fx.project("disk/a", 2, 3);
        let (j, code) = fx.json(&[&["delete", &s(&a)][..], mode].concat());
        assert_eq!(code, 0, "{j:?}");
        assert!(!exists(&a) && exists(&disk.at.join("a/package.json")));
        assert!(wait_gone(&fx.p("disk/a/.purgeon-trash"), WAIT), "left");
        let list = fx.root.join("cache/purgeon/trashes");
        assert_eq!(fs::read_dir(list).unwrap().count(), 0);
    }
}

#[test]
fn unusable_cache_folder_means_delete_in_place() {
    // A trash folder next to the project could not be remembered for a later run, so
    // none is made.
    let fx = Fx::new("no-cache-dir");
    let a = fx.project("a", 3, 5);
    let b = fx.project("b", 1, 1);
    let size = du_files(&a);
    let bogus = fx.root.join("not-a-dir");
    fs::write(&bogus, "x").unwrap();
    let out = fx.run_env(
        &fx.work(),
        &["delete", "--background", &s(&a), "--json"],
        &[("XDG_CACHE_HOME", &bogus)],
    );
    let j = Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!j.get("background").bool());
    assert_eq!(j.get("freed_bytes").u64(), size);
    assert!(!exists(&a) && !exists(&fx.p("a/.purgeon-trash")));
    assert!(exists(&fx.p("a/package.json")) && exists(&b));
    assert_eq!(fs::read(&bogus).unwrap(), b"x");
}

/// The cache folder is on another disk (/dev/shm) than the project.
#[cfg(target_os = "linux")]
#[test]
fn other_disk_uses_a_trash_next_to_the_folder() {
    let cache = std::path::PathBuf::from(format!("/dev/shm/purgeon-tests-{}", std::process::id()));
    fs::create_dir(&cache).unwrap(); // fails if it exists: only ever our own folder
    for mode in [&[][..], &["--background"][..]] {
        let fx = Fx::new("other-disk");
        let a = fx.project("a", 3, 5);
        let out = fx.run_env(
            &fx.work(),
            &[&["delete", &s(&a), "--json"][..], mode].concat(),
            &[("XDG_CACHE_HOME", &cache)],
        );
        assert_eq!(out.status.code(), Some(0));
        let j = Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap();
        // moved, not deleted in place (which --background cannot hand over)
        assert_eq!(j.get("background").bool(), !mode.is_empty());
        assert!(!exists(&a) && exists(&fx.p("a/package.json")));
        let sib = fx.p("a/.purgeon-trash");
        assert!(wait_gone(&sib, WAIT), "sibling trash not removed");
        let list = cache.join("purgeon/trashes");
        assert_eq!(fs::read_dir(list).unwrap().count(), 0, "still remembered");
    }
    fs::remove_dir_all(&cache).unwrap();
}

#[test]
fn leftovers_next_to_a_project_are_resumed_too() {
    let fx = Fx::new("resume-sibling");
    let keep = Fx::new("resume-sibling-keep");
    let precious = keep.file("precious.txt", 100);
    let list = fx.root.join("cache/purgeon/trashes");
    fs::create_dir_all(&list).unwrap();
    let remember = |n: &str, p: &str| fs::write(list.join(n), p).unwrap();
    // an interrupted run's trash next to a project
    let t = fx.dir("a/.purgeon-trash");
    fx.file("a/.purgeon-trash/.purgeon-trash", 5);
    fx.file("a/.purgeon-trash/111-0/lib/x.js", 5000);
    symlink(&precious, t.join("111-0/link")).unwrap();
    remember("1", &s(&t));
    // a remembered path that is not a trash folder is never touched …
    fx.file("b/node_modules/x.js", 10);
    remember("2", &s(&fx.p("b/node_modules")));
    // … one that is gone is forgotten, one on a disk that is not mounted is kept
    remember("3", &s(&fx.p("b/.purgeon-trash")));
    remember("4", &s(&fx.p("unmounted/c/.purgeon-trash")));
    assert!(fx.run(&["scan"]).status.success());
    assert!(wait_gone(&t, WAIT), "leftovers not resumed");
    assert_eq!(fs::read(&precious).unwrap().len(), 100);
    assert!(exists(&fx.p("b/node_modules/x.js")));
    assert!(!exists(&list.join("3")) && exists(&list.join("4")));
}

#[test]
fn an_earlier_failure_to_free_space_is_announced() {
    let fx = Fx::new("announce");
    let t = fx.trash();
    fs::create_dir_all(t.join("1-old")).unwrap();
    fs::write(t.join(".purgeon-trash"), "purgeon\nstuck: disk on fire\n").unwrap();
    let err = String::from_utf8(fx.run(&["scan"]).stderr).unwrap();
    assert!(
        err.contains("still take up space (disk on fire)"),
        "{err:?}"
    );
    // it worked this time, so the note goes away
    assert!(wait_trash_empty(&t, WAIT));
    let t0 = std::time::Instant::now();
    while fs::read_to_string(t.join(".purgeon-trash")).is_ok_and(|s| s.contains("stuck")) {
        assert!(t0.elapsed() < WAIT, "note not removed");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(fx.run(&["scan"]).status.success());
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
    // the way a run with `-j 1` starts it
    assert!(fx.run(&["__reap", "-j", "1", &s(&t)]).status.success());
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
    let (_, code) = fx.json(&["delete", "--background", &s(&nm)]);
    assert_eq!(code, 0);
    assert!(wait_trash_empty(&fx.trash(), WAIT));
    for f in [&behind_dir, &behind_file, &shared] {
        assert_eq!(fs::read(f).unwrap().len(), BIG, "{f:?}");
    }
}

#[test]
fn read_only_folders_inside_are_unlocked() {
    for mode in [&[][..], &["--background"][..]] {
        let fx = Fx::new("reap-ro");
        let a = fx.project("a", 2, 2);
        for d in ["pkg0/lib", "pkg0", "pkg1/lib"] {
            fs::set_permissions(a.join(d), fs::Permissions::from_mode(0o555)).unwrap();
        }
        let (j, code) = fx.json(&[&["delete", &s(&a)][..], mode].concat());
        assert_eq!(code, 0, "{j:?}");
        assert!(!exists(&a));
        if !mode.is_empty() {
            assert!(wait_trash_empty(&fx.trash(), WAIT), "left in trash");
        }
        assert!(trash_entries(&fx.trash()).is_empty());
    }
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
