//! Parity tests: npkill 1.0 is the oracle. Each test builds a fixture, runs
//! npkill and purgeon on it, and compares what they report and delete.
//!
//! npkill is taken from $PURGEON_NPKILL or PATH. Without it these tests are skipped,
//! unless PURGEON_REQUIRE_PARITY=1 (set in CI), which makes a missing npkill a failure.

mod common;
use common::*;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

fn npkill() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PURGEON_NPKILL") {
        return Some(PathBuf::from(p));
    }
    let out = Command::new("sh")
        .args(["-c", "command -v npkill"])
        .output()
        .ok()?;
    let p = String::from_utf8(out.stdout).ok()?.trim().to_string();
    if p.is_empty() {
        if std::env::var("PURGEON_REQUIRE_PARITY").as_deref() == Ok("1") {
            panic!("npkill not found but PURGEON_REQUIRE_PARITY=1");
        }
        eprintln!("npkill not installed: skipping parity test");
        return None;
    }
    Some(PathBuf::from(p))
}

/// What a tool reported: path → (size, isSensitive).
type Report = BTreeMap<String, (u64, bool)>;

fn parse_npkill_doc(text: &str) -> Report {
    let j = Json::parse(text).unwrap_or_else(|e| panic!("bad JSON ({e}): {text}"));
    j.get("results")
        .arr()
        .iter()
        .map(|r| {
            let size = match r.get("size") {
                Json::Null => 0,
                v => v.u64(),
            };
            (
                r.get("path").str().to_string(),
                (size, r.get("riskAnalysis").get("isSensitive").bool()),
            )
        })
        .collect()
}

fn run_npkill(np: &Path, fx: &Fx, root: &Path, args: &[&str]) -> (Report, i32) {
    let sandbox = fx.root.join("np-cwd");
    fs::create_dir_all(&sandbox).unwrap();
    let out = Command::new(np)
        .arg("-d")
        .arg(root)
        .args(args)
        .arg("--json")
        .current_dir(&sandbox) // no ./.npkillrc (R0a)
        .env("HOME", fx.root.join("home")) // no ~/.npkillrc, sensitivity relative to fixture HOME
        .env("TMPDIR", &sandbox) // log files stay in the fixture (R0b)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    (parse_npkill_doc(&text), out.status.code().unwrap_or(-1))
}

fn run_purgeon(fx: &Fx, sub: &str, root: &Path, args: &[&str]) -> (Report, i32) {
    let mut a = vec![sub, root.to_str().unwrap()];
    a.extend_from_slice(args);
    a.extend_from_slice(&["--json", "--npkill-format", "--no-cache"]);
    let out = fx.run(&a);
    (
        parse_npkill_doc(&String::from_utf8_lossy(&out.stdout)),
        out.status.code().unwrap_or(-1),
    )
}

/// npkill's size formula (R32): du-style blocks of files + 4096 per subdirectory.
fn npkill_size(p: &Path) -> u64 {
    let mut dirs = 0u64;
    fn walk(p: &Path, dirs: &mut u64) {
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    *dirs += 1;
                    walk(&e.path(), dirs);
                }
            }
        }
    }
    walk(p, &mut dirs);
    du_files(p) + dirs * 4096
}

/// Same set of paths and sensitivity flags; sizes follow each tool's documented formula.
fn assert_same(np: &Report, bk: &Report, what: &str) {
    let a: Vec<&String> = np.keys().collect();
    let b: Vec<&String> = bk.keys().collect();
    assert_eq!(
        a, b,
        "{what}: different folders found (left npkill, right purgeon)"
    );
    for (p, (np_size, np_sens)) in np {
        let (bk_size, bk_sens) = bk[p];
        assert_eq!(*np_sens, bk_sens, "{what}: isSensitive differs for {p}");
        assert_eq!(
            bk_size,
            du_files(Path::new(p)),
            "{what}: purgeon size of {p} is not du size"
        );
        if *np_size != 0 {
            assert_eq!(
                *np_size,
                npkill_size(Path::new(p)),
                "{what}: npkill size formula changed for {p}"
            );
        }
    }
}

fn compare(fx: &Fx, root: &Path, np_args: &[&str], bk_args: &[&str], what: &str) -> Report {
    let Some(np) = npkill() else {
        return Report::new();
    };
    let (n, nc) = run_npkill(&np, fx, root, np_args);
    let (b, bc) = run_purgeon(fx, "scan", root, bk_args);
    assert_eq!(nc, 0, "{what}: npkill exit");
    assert_eq!(bc, 0, "{what}: purgeon exit");
    assert_same(&n, &b, what);
    n
}

// ───────────── R15, R20, R22, R23: basic matching ─────────────

#[test]
fn p_basic_nested_and_root() {
    let fx = Fx::new("p-basic");
    fx.project("a", 3, 4);
    fx.project("b/c/d", 2, 2);
    fx.file("a/node_modules/pkg0/node_modules/x/i.js", 100); // nested: not reported (R20)
    fx.dir("empty/node_modules"); // empty target
    let r = compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules"],
        &["-t", "node_modules"],
        "basic",
    );
    if npkill().is_some() {
        assert_eq!(r.len(), 3);
    }
    // R22: starting inside a target never reports the root itself
    compare(
        &fx,
        &fx.p("a/node_modules"),
        &["-t", "node_modules"],
        &["-t", "node_modules"],
        "root is target",
    );
}

#[test]
fn p_multiple_targets() {
    let fx = Fx::new("p-multi");
    fx.project("a", 1, 1);
    fx.dir("a/.turbo/cache");
    fx.dir("b/dist/x");
    fx.dir("c/build");
    compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules,dist,build"],
        &["-t", "node_modules,dist,build"],
        "multi -t",
    );
}

// ───────────── R16-R19, R21: profiles and rule targets ─────────────

#[test]
fn p_node_profile_rules() {
    let fx = Fx::new("p-node");
    // positives
    fx.project("app", 1, 1);
    fx.dir("app/.angular/cache");
    fx.file("nx/nx.json", 2);
    fx.dir("nx/.nx/cache");
    fx.file("next/package.json", 2);
    fx.dir("next/.next/static");
    fx.file("nuxt/package.json", 2);
    fx.dir("nuxt/.nuxt/x");
    fx.file("nitro/.output/nitro.json", 2);
    fx.file("kit/package.json", 2);
    fx.dir("kit/.svelte-kit/out");
    fx.dir("vite/.vite/deps");
    fx.file("turbo/turbo.jsonc", 2);
    fx.dir("turbo/.turbo/cache");
    fx.file("parcel/package.json", 2);
    fx.dir("parcel/.parcel-cache/x");
    fx.file("sb/package.json", 2);
    fx.dir("sb/.storybook");
    fx.file("sb/storybook-static/index.html", 2);
    fx.file("sb/storybook-static/iframe.html", 2);
    fx.file("docs/.docusaurus/DONT-EDIT-THIS-FOLDER", 2);
    fx.file("cov1/coverage/lcov.info", 2);
    fx.file("cov2/coverage/clover.xml", 2);
    // negatives: right name, rules not met (R21: entered like normal folders)
    fx.dir("neg/.nx/a");
    fx.dir("neg/.next/a");
    fx.dir("neg/.output/a");
    fx.dir("neg/.vite/a");
    fx.dir("neg/.turbo/a");
    fx.file("neg2/storybook-static/index.html", 2);
    fx.project("neg/coverage/inner", 1, 1); // coverage without marker → inner node_modules found
    compare(&fx, &fx.work(), &[], &[], "default node profile");
    compare(&fx, &fx.work(), &["-p", "node"], &["-p", "node"], "-p node");
}

#[test]
fn p_all_profiles_rules() {
    let fx = Fx::new("p-all");
    let pos: &[(&str, &[&str])] = &[
        ("py/__pycache__", &[]),
        ("py/.pytest_cache", &["CACHEDIR.TAG"]),
        ("py2/.venv", &["pyvenv.cfg"]),
        ("py3/env", &["pyvenv.cfg"]),
        ("rs/target", &[]),
        ("mvn/target", &[]),
        ("gradle/build", &[]),
        ("gradle/.gradle", &[]),
        ("net/obj", &["project.assets.json"]),
        ("ex/_build", &[]),
        ("ex/deps", &[]),
        ("hs/dist-newstyle", &["cache"]),
        ("hs/.stack-work", &[]),
        ("sc/.bloop", &[]),
        ("cm/CMakeFiles", &[]),
        ("cm2/cmake-build-debug", &["CMakeCache.txt"]),
        ("unity/Library", &[]),
        ("unreal/Intermediate", &[]),
        ("gd/.godot", &[]),
        ("clj/.cpcache", &[]),
        ("elm/elm-stuff", &[]),
        ("php/vendor", &["autoload.php"]),
        ("dart/.dart_tool", &[]),
        ("swift/.build", &[]),
        ("zig/zig-out", &[]),
        ("tf/.terraform", &[]),
    ];
    for (d, inside) in pos {
        fx.dir(&format!("{d}/x"));
        for f in inside.iter() {
            fx.file(&format!("{d}/{f}"), 3);
        }
    }
    for marker in [
        "rs/Cargo.toml",
        "mvn/pom.xml",
        "gradle/build.gradle",
        "ex/mix.exs",
        "sc/build.sbt",
        "cm/CMakeCache.txt",
        "gd/project.godot",
        "clj/deps.edn",
        "elm/elm.json",
        "php/composer.json",
        "dart/pubspec.yaml",
        "swift/Package.swift",
        "zig/build.zig",
        "tf/.terraform.lock.hcl",
    ] {
        fx.file(marker, 3);
    }
    fx.dir("unity/Assets");
    fx.dir("unity/ProjectSettings");
    fx.dir("unreal/Config");
    fx.dir("unreal/Content");
    // negatives
    for d in [
        "n/target/x",
        "n/build/x",
        "n/obj/x",
        "n/vendor/x",
        "n/deps/x",
        "n/Library/x",
        "n/env/x",
        "n/.pytest_cache/x",
    ] {
        fx.dir(d);
    }
    compare(&fx, &fx.work(), &["-p", "all"], &["-p", "all"], "-p all");
    compare(
        &fx,
        &fx.work(),
        &["-p", "python,rust"],
        &["-p", "python,rust"],
        "-p python,rust",
    );
}

// ───────────── R24-R27: ignore list and excludes ─────────────

#[test]
fn p_older_than_spares_projects_with_edited_files() {
    let fx = Fx::new("p-age");
    for p in ["active", "old"] {
        fx.project(p, 1, 1);
        fx.file(&format!("{p}/src/deep/main.ts"), 10);
    }
    fx.age();
    fx.file("active/src/deep/main.ts", 11);
    let t = ["-t", "node_modules"];
    let all = compare(&fx, &fx.work(), &t, &t, "without an age filter");
    if npkill().is_some() {
        assert_eq!(all.len(), 2);
    }
    let t = ["-t", "node_modules", "--older-than", "90"];
    let old = compare(&fx, &fx.work(), &t, &t, "--older-than");
    if npkill().is_some() {
        assert_eq!(old.len(), 1);
    }
}

#[test]
fn p_default_ignored_and_excludes() {
    let fx = Fx::new("p-ignore");
    fx.project("a", 1, 1);
    for d in [
        ".git",
        ".cache",
        ".venv",
        ".idea",
        ".bun",
        "venv",
        "__pycache__x",
    ] {
        fx.project(&format!("repo/{d}/p"), 1, 1);
    }
    fx.project("skip/p", 1, 1);
    fx.project("deep/skip/p", 1, 1);
    compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules"],
        &["-t", "node_modules"],
        "default ignores",
    );
    compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules", "--no-ignore-default"],
        &["-t", "node_modules", "--no-ignore-default"],
        "--no-ignore-default",
    );
    compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules", "-E", "skip"],
        &["-t", "node_modules", "-E", "skip"],
        "-E name",
    );
    compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules", "-E", "node_modules"],
        &["-t", "node_modules", "-E", "node_modules"],
        "-E target",
    );
}

// ───────────── R29, R30: symlinks and unreadable folders ─────────────

#[test]
fn p_symlinks_and_permissions() {
    let fx = Fx::new("p-links");
    fx.project("a", 2, 2);
    let other = fx.project("other", 1, 1);
    fx.dir("b");
    symlink(&other, fx.p("b/node_modules")).unwrap();
    symlink(fx.p("other"), fx.p("link-to-other")).unwrap();
    symlink("/nonexistent", fx.p("a/node_modules/pkg0/dangling")).unwrap();
    let locked = fx.dir("locked");
    fx.project("locked/p", 1, 1);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    compare(
        &fx,
        &fx.work(),
        &["-t", "node_modules"],
        &["-t", "node_modules"],
        "symlinks + unreadable",
    );
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
}

// ───────────── R37, R38: sensitive results ─────────────

#[test]
fn p_sensitive_rules() {
    let fx = Fx::new("p-sens");
    let home = fx.root.join("home");
    let mk = |rel: &str| {
        let d = home.join(rel).join("node_modules/x");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("i.js"), "x").unwrap();
    };
    for rel in [
        ".config/app",
        ".local/share/app",
        "Library/Application Support/app",
        ".cache/app",
        ".npm/_npx/abc",
        ".pnpm/x",
        ".hidden/tool",
        "code/proj",
        "code/.dotdir/proj",
        "Applications/Thing.app/Contents/Resources/app",
    ] {
        mk(rel);
    }
    compare(
        &fx,
        &home,
        &["-t", "node_modules"],
        &["-t", "node_modules"],
        "sensitive hidden",
    );
    compare(
        &fx,
        &home,
        &["-t", "node_modules", "--include-sensitive"],
        &["-t", "node_modules", "--include-sensitive"],
        "sensitive included",
    );
}

// ───────────── R42: deletion ─────────────

fn tree_listing(root: &Path) -> Vec<String> {
    fn walk(p: &Path, root: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(p).unwrap().flatten() {
            let path = e.path();
            out.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            if e.file_type().unwrap().is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut v = Vec::new();
    walk(root, root, &mut v);
    v.sort();
    v
}

fn build_delete_fixture(fx: &Fx, sub: &str) -> PathBuf {
    let root = fx.dir(sub);
    for i in 0..6 {
        fx.project(&format!("{sub}/p{i}"), 3, 3);
    }
    fx.project(&format!("{sub}/.git/x"), 1, 1); // ignored: must survive
    fx.dir(&format!("{sub}/q"));
    symlink(
        fx.p(&format!("{sub}/p0/src-keep")),
        fx.p(&format!("{sub}/p1/node_modules/link")),
    )
    .ok();
    fx.file(&format!("{sub}/p0/src-keep/keep.txt"), 10);
    root
}

#[test]
fn p_delete_all_same_result() {
    let Some(np) = npkill() else { return };
    let fx = Fx::new("p-del");
    let a = build_delete_fixture(&fx, "for-npkill");
    let b = build_delete_fixture(&fx, "for-purgeon");
    assert_eq!(tree_listing(&a), tree_listing(&b));
    // dry run first: nothing may change
    let (n, nc) = run_npkill(
        &np,
        &fx,
        &a,
        &["-t", "node_modules", "--delete-all", "-y", "--dry-run"],
    );
    let (bk, bc) = run_purgeon(
        &fx,
        "delete-all",
        &b,
        &["-t", "node_modules", "-y", "--dry-run"],
    );
    assert_eq!((nc, bc), (0, 0));
    assert_eq!(
        n.keys()
            .map(|k| k.replace("for-npkill", "X"))
            .collect::<Vec<_>>(),
        bk.keys()
            .map(|k| k.replace("for-purgeon", "X"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        tree_listing(&a),
        tree_listing(&b),
        "dry run changed something"
    );
    // real deletion
    let (_, nc) = run_npkill(&np, &fx, &a, &["-t", "node_modules", "--delete-all", "-y"]);
    let (_, bc) = run_purgeon(&fx, "delete-all", &b, &["-t", "node_modules", "-y"]);
    assert_eq!((nc, bc), (0, 0));
    let (la, lb) = (tree_listing(&a), tree_listing(&b));
    assert_eq!(la, lb, "trees differ after deletion");
    assert!(la.iter().any(|p| p.ends_with("keep.txt")));
    assert!(!la
        .iter()
        .any(|p| p.ends_with("/node_modules") && !p.starts_with(".git")));
}

// ───────────── schema ─────────────

#[test]
fn p_json_schema_matches_npkill() {
    let Some(np) = npkill() else { return };
    let fx = Fx::new("p-schema");
    fx.project("a", 1, 1);
    let sandbox = fx.root.join("np-cwd");
    fs::create_dir_all(&sandbox).unwrap();
    let n = Command::new(&np)
        .arg("-d")
        .arg(fx.work())
        .args(["-t", "node_modules", "--json"])
        .current_dir(&sandbox)
        .env("HOME", fx.root.join("home"))
        .env("TMPDIR", &sandbox)
        .output()
        .unwrap();
    let b = fx.run(&["scan", "-t", "node_modules", "--json", "--npkill-format"]);
    let n = Json::parse(&String::from_utf8_lossy(&n.stdout)).unwrap();
    let b = Json::parse(&String::from_utf8_lossy(&b.stdout)).unwrap();
    let keys = |j: &Json| match j {
        Json::Obj(m) => m.keys().cloned().collect::<Vec<_>>(),
        _ => vec![],
    };
    assert_eq!(keys(&n), keys(&b));
    assert_eq!(keys(n.get("meta")), keys(b.get("meta")));
    assert_eq!(
        keys(&n.get("results").arr()[0]),
        keys(&b.get("results").arr()[0])
    );
    assert_eq!(
        keys(n.get("results").arr()[0].get("riskAnalysis")),
        keys(b.get("results").arr()[0].get("riskAnalysis"))
    );
}
