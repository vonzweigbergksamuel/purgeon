//! How old a project is.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::channel;
use std::sync::Arc;

use crate::event::Event;
use crate::index::planner::changed_repos;
use crate::index::{Entry, Plan};
use crate::options::Opts;
use crate::project::{now_secs, project_mtime, Ages, RECENT_SECS};
use crate::tests::{ev, git, index_of, opts, Tmp};
use crate::text::display_path;
use crate::walk::{searched, start_search, Start};

/// Make everything in the tree look as if it was last touched in 2020.
fn make_old(t: &Tmp) {
    let ok = Command::new("find")
        .arg(&t.0)
        .args(["-exec", "touch", "-h", "-t", "202001010000", "{}", "+"])
        .status();
    assert!(ok.unwrap().success());
}

/// The projects that count as changed lately, after a scan with `start`.
fn young(t: &Tmp, o: &Arc<Opts>, mut start: Start) -> Vec<String> {
    let (tx, rx) = channel();
    let mut repos = BTreeSet::new();
    if let Start::Incremental(p) = &mut start {
        repos.append(&mut p.repos); // as `start_scan` does
    }
    start_search(o.clone(), tx, start);
    let (mut projects, mut changed) = (Vec::new(), BTreeMap::new());
    for ev in rx {
        match ev {
            Event::Found(_, p, _) => projects.push(p.parent().unwrap().to_path_buf()),
            Event::Changed(dir, newest) => drop(changed.insert(dir, newest)),
            Event::Repo(dir) => drop(repos.insert(dir)),
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    let mut ages = Ages::new(&t.0, changed, &repos);
    let since = now_secs() - RECENT_SECS;
    projects.retain(|p| ages.of(p, project_mtime(&p.join("x"))) >= Some(since));
    projects.sort();
    projects.iter().map(|p| display_path(&t.0, p)).collect()
}

#[test]
fn an_edited_source_file_makes_a_project_young() {
    let t = Tmp::new("ages");
    for p in [
        "edited", "ds", "hit", "still", "repo/a", "repo/b", "commit/a",
    ] {
        t.project(p, 1);
        t.file(&format!("{p}/src/deep/main.rs"), 1);
    }
    for r in ["repo", "commit"] {
        git(&t.p(r), &["init", "-q"]);
        t.file(&format!("{r}/.git/logs/HEAD"), 1);
    }
    let mut o = Arc::into_inner(opts(&t, "node")).unwrap();
    o.ages = true;
    let o = Arc::new(o);
    let scan = || Start::Scan(t.0.clone());
    make_old(&t);
    assert!(young(&t, &o, scan()).is_empty());
    // Writing to a file leaves the time of its folder alone.
    let edits = [
        "edited/src/deep/main.rs",
        "repo/a/src/deep/main.rs",
        "commit/.git/logs/HEAD",
    ];
    edits.iter().for_each(|f| drop(t.file(f, 2)));
    t.file("hit/node_modules/pkg0/index.js", 2); // not the project itself
    t.file("ds/src/.DS_Store", 1);
    make_dir_old(&t.p("ds/src"));
    let want = ["commit/a", "edited", "repo/a", "repo/b"];
    assert_eq!(young(&t, &o, scan()), want);

    // Only these folders have to be looked at again when the journal names them.
    let dirs = ["edited/src/deep", "repo/a/src/deep", "ds/src", "gone"];
    let plan = Plan {
        known: index_of(&o).into_iter().collect(),
        repos: ["repo", "commit"].map(|r| t.p(r)).into(),
        look: dirs.iter().map(|d| t.p(d)).collect(),
        ..Plan::default()
    };
    assert_eq!(young(&t, &o, Start::Incremental(plan)), want);
}

fn make_dir_old(dir: &Path) {
    let mut touch = Command::new("touch");
    touch.args(["-t", "202001010000"]).arg(dir);
    assert!(touch.status().unwrap().success());
}

#[test]
fn only_folders_a_scan_gets_into_count() {
    let t = Tmp::new("searched");
    t.project("a", 1);
    t.file("a/src/x", 1);
    t.file("a/.git/x", 1);
    let o = opts(&t, "node");
    assert!(searched(&o, &t.0) && searched(&o, &t.p("a/src")));
    for not in ["a/.git", "a/node_modules/pkg0"] {
        assert!(!searched(&o, &t.p(not)), "{not}");
    }
    assert!(!searched(&o, Path::new("/elsewhere")));
}

#[test]
fn remembers_repositories_between_scans() {
    let t = Tmp::new("wt-index");
    let hits = HashMap::from([(
        t.p("a/node_modules"),
        Entry {
            bytes: 1,
            mtime: None,
            sig: 0,
        },
    )]);
    let events = [
        "b/.git",
        "c/.git/worktrees/x/HEAD",
        "c/d/file",
        "a/node_modules/p/.git/HEAD",
        "e/.gitignore",
    ]
    .map(|p| ev(&t.p(p), 0));
    let want = BTreeSet::from([t.p("b"), t.p("c")]);
    assert_eq!(changed_repos(&hits, &events), want);
}
