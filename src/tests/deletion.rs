//! What is deleted, by whom, and what is never touched.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, thread};

use crate::delete::turns::Turns;
use crate::delete::{delete_paths, trash, Grounds, Request};
use crate::dirfd::{open_dir, Loc};
use crate::event::Event;
use crate::options::{base_opts, Mode, Opts};
use crate::tests::{allowed, opts, Tmp, MOST_UNLINKING};

#[test]
fn a_trash_folder_swapped_for_a_symlink_redirects_nothing() {
    let t = Tmp::new("trash-swap");
    let mark = trash::MARK;
    t.file(&format!("p/{mark}/{mark}"), 5);
    t.file(&format!("p/{mark}/1-old/a.js"), 10);
    t.file(&format!("p/{mark}/1-old/big.bin"), 1_000_000);
    t.file(&format!("p/{mark}/loose"), 10);
    fs::set_permissions(
        t.p(&format!("p/{mark}/1-old")),
        std::os::unix::fs::PermissionsExt::from_mode(0o555),
    )
    .unwrap();
    // the victim has the same names, even a marker
    for f in [mark, "notes.txt", "loose", "1-old/a.js"] {
        t.file(&format!("victim/{f}"), 10);
    }
    t.file("victim/1-old/big.bin", 1_000_000);
    let d = t.p(&format!("p/{mark}"));
    let stuck = trash::empty_after(&opts(&t, "node"), &d, || {
        fs::rename(&d, t.p("p/moved")).unwrap();
        symlink(t.p("victim"), &d).unwrap();
    });
    assert_eq!(stuck, None);
    for f in [mark, "notes.txt", "loose", "1-old/a.js"] {
        assert_eq!(
            fs::read(t.p(&format!("victim/{f}"))).unwrap(),
            b"xxxxxxxxxx"
        );
    }
    assert!(t.p("victim/1-old/big.bin").exists());
    // the real trash folder was emptied, wherever it is now
    assert!(!t.p("p/moved/1-old").exists() && !t.p("p/moved/loose").exists());
}

#[test]
fn folders_are_checked_again_right_before_deleting() {
    let t = Tmp::new("changed");
    let nm = t.project("a", 1);
    t.file("r/target/x", 10);
    symlink(&nm, t.p("b-node_modules-link")).unwrap();
    fs::create_dir_all(t.p("c")).unwrap();
    symlink(&nm, t.p("c/node_modules")).unwrap();
    let o = opts(&t, "node,rust");
    assert!(allowed(&o, &nm, false).is_ok());
    let why = |p: &Path| {
        let e = allowed(&o, p, false).err();
        e.map(|e| e.changed()).unwrap_or_default()
    };
    assert!(why(&t.p("c/node_modules")).contains("symlink"));
    assert!(why(&t.p("gone/node_modules")).contains("cannot access"));
    assert!(why(&t.p("a/package.json")).contains("not a directory"));
    assert!(why(&t.p("r/target")).contains("no longer")); // no Cargo.toml
    assert!(why(&t.p("r")).contains("no longer")); // not a target name
                                                   // `delete --force` may name any real directory, but never a symlink
    assert!(allowed(&o, &t.p("r"), true).is_ok());
    assert!(allowed(&o, &t.p("c/node_modules"), true).is_err());
}

#[test]
fn opening_a_folder_never_follows_a_symlink() {
    // One system call decides, so there is no moment to swap in a symlink.
    let t = Tmp::new("nofollow");
    t.file("real/x.js", 10);
    symlink(t.p("real"), t.p("link")).unwrap();
    assert!(open_dir(&Loc::root(&t.p("real"))).is_ok());
    assert!(open_dir(&Loc::root(&t.p("link"))).is_err());
    assert!(open_dir(&Loc::root(&t.p("real/x.js"))).is_err());
    let parent = Arc::new(open_dir(&Loc::root(&t.0)).unwrap());
    let child = |n: &str| Loc::child(&parent, n.as_bytes());
    assert!(open_dir(&child("real")).is_ok());
    assert!(open_dir(&child("link")).is_err());
}

/// Run one `#[ignore]`d test in a process of its own, with the cache inside `t`.
fn run_child(t: &Tmp, name: &str) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("tests::deletion::{name}"), "--ignored"])
        .env("XDG_CACHE_HOME", t.p("cache"))
        .env("PURGEON_TEST_TREE", &t.0)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

/// In such a test: the tree to work in. None when somebody runs it directly.
fn child_tree() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("PURGEON_TEST_TREE")?);
    assert!(root.join(".purgeon-fixture").is_file());
    Some(root)
}

#[test]
fn a_background_process_that_cannot_start_is_reported() {
    // Needs its own XDG_CACHE_HOME, so the check runs in a process of its own.
    let t = Tmp::new("no-reaper");
    t.project("a", 2);
    run_child(&t, "no_reaper_child");
}

#[test]
#[ignore = "run by a_background_process_that_cannot_start_is_reported"]
fn no_reaper_child() {
    let Some(root) = child_tree() else { return };
    let nm = root.join("a/node_modules");
    let mut o = base_opts(false);
    o.mode = Mode::Delete;
    o.force = true;
    o.background = true;
    o.exe = Some(root.join("no-such-program"));
    let mut got = Vec::new();
    let request = Request {
        path: nm.clone(),
        grounds: Grounds::AnyDir,
    };
    delete_paths(&Arc::new(o), &[request], true, &mut |ev| {
        got.push(match ev {
            Event::Deleted(0, Err(e)) => e,
            _ => "unexpected event".into(),
        })
    });
    assert_eq!(got.len(), 1);
    assert!(got[0].contains("could not start"), "{got:?}");
    assert!(!nm.exists());
}

#[test]
fn deletes_at_the_same_time_share_one_thread_limit() {
    // The counter is for the whole process, so the check runs in one of its own.
    let t = Tmp::new("slots");
    for i in 0..12 {
        t.project(&format!("p{i}"), 60);
    }
    run_child(&t, "shared_limit_child");
}

#[test]
#[ignore = "run by deletes_at_the_same_time_share_one_thread_limit"]
fn shared_limit_child() {
    let Some(root) = child_tree() else { return };
    let mut o = base_opts(false);
    o.threads = 2;
    o.threads_set = true;
    let o = Arc::new(o);
    // What pressing space on one folder after the other does in the TUI.
    let deletes: Vec<_> = (0..12)
        .map(|i| {
            let (o, nm) = (o.clone(), root.join(format!("p{i}/node_modules")));
            thread::spawn(move || {
                let request = Request {
                    path: nm.clone(),
                    grounds: Grounds::Target,
                };
                let mut ok = false;
                delete_paths(&o, &[request], false, &mut |ev| {
                    if let Event::Deleted(0, r) = ev {
                        ok = r.is_ok();
                    }
                });
                ok && !nm.exists()
            })
        })
        .collect();
    for d in deletes {
        assert!(d.join().unwrap());
    }
    // Each delete's own thread also removes its batch folder in the trash, outside
    // the limit, but with remove_dir, which is not counted.
    let most = MOST_UNLINKING.load(SeqCst);
    assert!((1..=2).contains(&most), "{most} threads at once");
}

#[test]
fn a_busy_disk_does_not_hold_up_deletes_on_another() {
    let (slow, fast) = (Arc::new(Turns::new(1)), Arc::new(Turns::new(1)));
    let _hanging = slow.take();
    let (tx, rx) = channel();
    for (name, disk) in [("slow", slow.clone()), ("fast", fast)] {
        let tx = tx.clone();
        thread::spawn(move || {
            let _turn = disk.take();
            let _ = tx.send(name);
        });
    }
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok("fast"));
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
}

#[test]
fn folders_on_one_disk_share_their_turns() {
    let t = Tmp::new("disks");
    t.file("a/x", 1);
    t.file("b/x", 1);
    let turns = |p: PathBuf| Turns::on_disk_of(&open_dir(&Loc::root(&p)).unwrap(), 2);
    assert!(Arc::ptr_eq(&turns(t.p("a")), &turns(t.p("b"))));
    // /dev is a file system of its own, on macOS and on Linux
    assert!(!Arc::ptr_eq(&turns(t.p("a")), &turns("/dev".into())));
}

#[test]
fn the_background_process_gets_the_thread_count() {
    let args = |o: &Opts| -> Vec<String> {
        let c = trash::reaper(o, &["/t/.purgeon-trash".into()]).unwrap();
        c.get_args().map(|a| a.to_string_lossy().into()).collect()
    };
    let mut o = base_opts(false);
    o.exe = Some("/bin/purgeon".into());
    assert_eq!(args(&o), ["__reap", "/t/.purgeon-trash"]);
    o.threads = 3;
    o.threads_set = true;
    assert_eq!(args(&o), ["__reap", "-j", "3", "/t/.purgeon-trash"]);
}
