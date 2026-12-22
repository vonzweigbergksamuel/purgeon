//! Git worktrees: found, checked for unsaved work, and only then deleted.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::Arc;

use crate::delete::{check_deletable, Grounds, Request};
use crate::event::Event;
use crate::options::{base_opts, Opts};
use crate::scan::start_scan;
use crate::targets::Target;
use crate::tests::{allowed, full, git, Tmp};
use crate::worktree;

/// `main` with one commit, and worktrees of it on branches of their own.
fn repo_with(t: &Tmp, trees: &[&str]) -> Opts {
    let main = t.p("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "trunk"]);
    fs::write(main.join(".gitignore"), "ignored\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "a"]);
    for w in trees {
        let path = t.p(w);
        git(&main, &["worktree", "add", "-q", path.to_str().unwrap()]);
    }
    repo_opts(t)
}

fn repo_opts(t: &Tmp) -> Opts {
    let mut o = base_opts(true);
    (o.root, o.worktrees) = (t.p(""), true);
    o.exe = Some(t.p("no-such-program"));
    o
}

fn found(o: &Opts, repos: &[PathBuf]) -> Vec<PathBuf> {
    let repos = repos.iter().cloned().collect();
    worktree::find(o, &repos)
        .into_iter()
        .map(|w| w.path)
        .collect()
}

#[test]
fn finds_linked_worktrees_and_nothing_else() {
    let t = Tmp::new("wt-find");
    let mut o = repo_with(&t, &["w1", "sub/w2", "locked", "skip/w3", "moved"]);
    let main = t.p("main");
    git(
        &main,
        &["worktree", "lock", t.p("locked").to_str().unwrap()],
    );
    // Not (or no longer) worktrees: a repository of its own, a link git does not know, a
    // symlink to a worktree, and a worktree moved behind git's back.
    fs::create_dir_all(t.p("own")).unwrap();
    git(&t.p("own"), &["init", "-q"]);
    fs::create_dir_all(t.p("fake")).unwrap();
    fs::copy(t.p("w1/.git"), t.p("fake/.git")).unwrap();
    symlink(t.p("w1"), t.p("link")).unwrap();
    fs::rename(t.p("moved"), t.p("moved-away")).unwrap();
    o.excludes = vec![b"skip".to_vec()];
    let want = vec![t.p("sub/w2"), t.p("w1")];
    // from the repository, or from any worktree of it
    assert_eq!(found(&o, std::slice::from_ref(&main)), want);
    assert_eq!(found(&o, &[t.p("w1")]), want);
    for not in [
        "main",
        "own",
        "fake",
        "link",
        "locked",
        "moved-away",
        "none",
    ] {
        assert_eq!(worktree::at(&t.p(not)), None, "{not}");
    }
    // -x: nothing in hidden folders
    git(
        &main,
        &["worktree", "add", "-q", t.p(".agents/w4").to_str().unwrap()],
    );
    assert_eq!(found(&o, std::slice::from_ref(&main)).len(), 3);
    o.exclude_hidden = true;
    assert_eq!(found(&o, std::slice::from_ref(&main)), want);
    // Only below the folder that is searched, never that folder itself.
    o.root = t.p("sub");
    assert_eq!(found(&o, std::slice::from_ref(&main)), [t.p("sub/w2")]);
    o.root = t.p("sub/w2");
    assert!(found(&o, &[main]).is_empty());
}

fn unsaved(o: &Opts, dir: &Path) -> Option<String> {
    worktree::unsaved(o, &worktree::at(dir).expect("a worktree"))
}

#[test]
fn knows_what_a_worktree_would_lose() {
    let t = Tmp::new("wt-work");
    let o = repo_with(
        &t,
        &[
            "clean", "new", "edited", "commit", "alone", "merge", "broken",
        ],
    );
    let commit = ["commit", "-q", "--allow-empty", "-m", "b"];
    fs::write(t.p("clean/ignored"), "x").unwrap();
    for i in 0..50 {
        t.file(&format!("new/folder/{i}"), 1);
    }
    fs::write(t.p("edited/.gitignore"), "x").unwrap();
    git(&t.p("commit"), &commit); // stays, on its branch
    git(&t.p("alone"), &["checkout", "-q", "--detach"]);
    assert_eq!(unsaved(&o, &t.p("alone")), None);
    // another message: the same commit as above would be on a branch
    git(&t.p("alone"), &["commit", "-q", "--allow-empty", "-m", "c"]);
    fs::write(t.p("alone/file"), "x").unwrap();
    fs::write(t.p("main/.git/worktrees/merge/MERGE_HEAD"), "x").unwrap();
    fs::write(t.p("main/.git/worktrees/broken/HEAD"), "x").unwrap();
    for (dir, want) in [
        ("clean", None),
        ("commit", None),
        ("new", Some("50 files not committed")),
        ("edited", Some("1 file not committed")),
        ("alone", Some("1 file not committed, 1 commit on no branch")),
        ("merge", Some("in the middle of a merge or rebase")),
        ("broken", Some("git could not check it")),
    ] {
        assert_eq!(unsaved(&o, &t.p(dir)).as_deref(), want, "{dir}");
    }
}

#[test]
fn looking_at_a_worktree_runs_no_command_from_its_repository() {
    let t = Tmp::new("wt-filter");
    let o = repo_with(&t, &["w"]);
    let (main, w, ran) = (t.p("main"), t.p("w"), t.p("ran"));
    fs::write(w.join(".gitattributes"), "* filter=x\n").unwrap();
    fs::write(w.join("a"), "x").unwrap();
    git(&w, &["add", "."]);
    git(&w, &["commit", "-q", "-m", "b"]);
    assert_eq!(unsaved(&o, &w), None);
    let command = format!("touch '{}'; cat", ran.display());
    // a name with `=` cannot be overridden with `git -c`
    for (key, attributes) in [
        ("filter.x.clean", "* filter=x\n"),
        ("filter.a=b.process", "* filter=a=b\n"),
    ] {
        git(&main, &["config", key, &command]);
        fs::write(w.join(".gitattributes"), attributes).unwrap();
        fs::write(w.join("a"), "y").unwrap(); // or git would not have to run it
        let why = unsaved(&o, &w).unwrap();
        assert!(why.contains("filter commands of its own"), "{key}: {why}");
        assert!(!ran.exists(), "{key}");
        git(&main, &["config", "--unset", key]);
    }
    // the trap works: this is what git does by itself
    git(&main, &["config", "filter.x.clean", &command]);
    fs::write(w.join(".gitattributes"), "* filter=x\n").unwrap();
    git(&w, &["status"]);
    assert!(ran.exists());
}

#[test]
fn a_repository_inside_a_worktree_counts_as_unsaved_work() {
    let t = Tmp::new("wt-inside");
    let o = Arc::new(repo_with(&t, &["outer", "plain"]));
    let inner = t.p("outer/ignored/inner"); // git status does not mention it
    git(
        &t.p("main"),
        &["worktree", "add", "-q", inner.to_str().unwrap()],
    );
    let (tx, rx) = channel();
    start_scan(o.clone(), tx);
    let (mut paths, mut works) = (HashMap::new(), HashMap::new());
    for ev in rx {
        match ev {
            Event::Worktree(id, w) => drop(paths.insert(id, w.path)),
            Event::Checked(id, w) => drop(works.insert(id, w)),
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    let work = |p: &Path| works[paths.iter().find(|x| x.1 == p).unwrap().0].clone();
    assert_eq!(paths.len(), 3);
    assert_eq!(work(&t.p("plain")), worktree::Work::Saved);
    assert_eq!(work(&inner), worktree::Work::Saved);
    let inside = "1 other git repository inside";
    assert_eq!(
        work(&t.p("outer")),
        worktree::Work::Unsaved(inside.to_string())
    );

    // A repository may also be where a scan was told not to look, or never looks. It is
    // found by the last check too, when it came after the scan.
    let mut o = repo_opts(&t);
    o.exclude_hidden = true;
    o.excludes = vec![b"skip".to_vec()];
    o.ignored = vec![b".cache".to_vec()];
    o.targets = vec![Target::plain("node_modules"), Target::plain("build")];
    let hide = [
        "ignored/.hidden/a",
        "ignored/skip/a",
        "ignored/.cache/a",
        "ignored/build",
    ];
    for place in hide {
        assert!(worktree::check(&o, &t.p("plain"), None).is_ok());
        let dir = t.p("plain").join(place);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        let why = worktree::check(&o, &t.p("plain"), None).unwrap_err();
        assert!(why.contains(inside), "{place}: {why}");
        fs::remove_dir_all(t.p("plain/ignored")).unwrap();
    }
    // what a package manager checked out can be fetched again
    let package = t.p("plain/ignored/node_modules/x");
    fs::create_dir_all(&package).unwrap();
    git(&package, &["init", "-q"]);
    assert!(worktree::check(&o, &t.p("plain"), None).is_ok());
    // but a worktree of the same repository is known wherever it is
    let hidden = t.p("plain/ignored/node_modules/tree");
    let add = ["worktree", "add", "-q", hidden.to_str().unwrap()];
    git(&t.p("main"), &add);
    assert!(worktree::check(&o, &t.p("plain"), None).is_err());
    assert!(worktree::check(&o, &t.p("plain"), Some(inside)).is_ok());
    // and a locked one keeps everything around it, also after a yes
    git(
        &t.p("main"),
        &["worktree", "lock", hidden.to_str().unwrap()],
    );
    assert_eq!(worktree::at(&t.p("plain")), None);
    assert!(worktree::check(&o, &t.p("plain"), Some(inside)).is_err());
}

#[test]
fn a_folder_that_cannot_be_read_may_hold_work() {
    use std::os::unix::fs::PermissionsExt;
    let t = Tmp::new("wt-closed");
    let o = repo_with(&t, &["w"]);
    let closed = t.p("w/ignored/closed");
    fs::create_dir_all(&closed).unwrap();
    let mode = |m| fs::set_permissions(&closed, fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    let root = fs::read_dir(&closed).is_ok(); // root may read everything
    let why = unsaved(&o, &t.p("w"));
    mode(0o755);
    let want = (!root).then_some("a folder in it cannot be read");
    assert_eq!(why.as_deref(), want);
}

#[test]
fn worktrees_are_checked_again_right_before_they_go() {
    let t = Tmp::new("wt-last");
    let o = repo_with(&t, &["ok", "edited", "agreed", "locked"]);
    let o = Arc::new(o);
    let paths = ["ok", "edited", "agreed", "locked", "main"].map(|p| t.p(p));
    // all of this after the user has seen the list
    fs::write(paths[1].join("file"), "x").unwrap();
    fs::write(paths[2].join("file"), "x").unwrap();
    git(&paths[4], &["worktree", "lock", paths[3].to_str().unwrap()]);
    let check = |p: &Path, agreed: Option<&str>| {
        let request = Request {
            path: p.to_path_buf(),
            grounds: Grounds::Worktree {
                agreed: agreed.map(str::to_string),
            },
        };
        check_deletable(&o, &request).is_ok()
    };
    let one = Some("1 file not committed");
    for (i, p) in paths.iter().enumerate() {
        assert_eq!(check(p, None), i == 0, "{p:?}");
        assert_eq!(check(p, one), i < 3, "{p:?}");
    }
    // more than the user was told about
    fs::write(paths[2].join("another"), "x").unwrap();
    assert!(!check(&paths[2], one));
    assert!(check(&paths[2], Some("2 files not committed")));
}

#[test]
fn a_checkout_is_never_a_build_folder() {
    let t = Tmp::new("wt-target");
    let mut o = repo_with(&t, &["main/build", "main/plain"]);
    o.targets = vec![Target::plain("build")];
    o.ignored = vec![b".git".to_vec()];
    fs::create_dir_all(t.p("own/build")).unwrap();
    git(&t.p("own/build"), &["init", "-q"]);
    t.file("real/build/x", 1);
    let o = Arc::new(o);
    let found: Vec<PathBuf> = full(&o).into_keys().collect();
    assert_eq!(found, [t.p("real/build")]);
    for (dir, ok) in [
        ("main/build", false),
        ("own/build", false),
        ("real/build", true),
    ] {
        assert_eq!(allowed(&o, &t.p(dir), false).is_ok(), ok, "{dir}");
    }
}
