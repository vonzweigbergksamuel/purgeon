//! Tests of the TUI, without a terminal.

use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::Arc;

use crate::delete::{Grounds, Request};
use crate::event::Event;
use crate::options::{base_opts, TargetsFrom, World};
use crate::project::now_secs;
use crate::risk::{risk_reason, Subject};
use crate::targets::profile_targets;
use crate::term::{bar, trunc_left, trunc_right, width};
use crate::text::display_path;
use crate::tui::amount::Amount;
use crate::tui::kinds::KindRow;
use crate::tui::list::age_text;
use crate::tui::{Item, Kind, Prompt, Status, Step, Tui};
use crate::worktree;

/// A TUI over folders that do not exist; `(path, bytes)` below /work.
fn tui(found: &[(&str, u64)]) -> Tui {
    let mut o = base_opts(true);
    o.root = PathBuf::from("/work");
    let mut ui = Tui::new(Arc::new(o), std::sync::mpsc::channel().0);
    (ui.home, ui.color) = (Some("/work/me".into()), true);
    ui.step = Step::List;
    for (id, (path, bytes)) in found.iter().enumerate() {
        let path = Path::new("/work").join(path);
        let mtime = Some(now_secs() - 86400 * 40 * id as u64);
        find(&mut ui, id, path, *bytes, mtime);
        ui.chosen.insert(ui.items[id].kind.clone());
    }
    ui.scanning = false;
    ui.resort();
    ui
}

/// What a scan sends for one folder.
fn find(ui: &mut Tui, id: usize, path: PathBuf, bytes: u64, mtime: Option<u64>) {
    ui.apply(Event::Found(id, path.clone(), 0));
    ui.apply(Event::Known(id, path, 0, bytes, mtime));
}

/// The text of a screen, without its styling.
fn plain(lines: &[String]) -> Vec<String> {
    let strip = |l: &String| {
        let mut parts = l.split('\x1b');
        let mut out = parts.next().unwrap().to_string();
        for p in parts {
            assert!(p.starts_with('['), "a stray escape in {l:?}");
            out += p.split_once('m').expect("only styling inside a line").1;
        }
        out
    };
    lines.iter().map(strip).collect()
}

fn screen(ui: &mut Tui, rows: usize, cols: usize) -> String {
    plain(&ui.frame(rows, cols)).join("\n")
}

fn under_cursor(ui: &Tui) -> String {
    display_path(&ui.opts.root, &ui.items[ui.order[ui.cursor]].path)
}

const FOUND: &[(&str, u64)] = &[
    ("me/shop/node_modules", 3 << 30),
    ("räksmörgås/node_modules", 200 << 20),
    ("ra\u{308}ka/.next", 90 << 20),
    (
        "日本語プロジェクト/a/very/long/way/down/to/the/日本語/node_modules",
        7 << 20,
    ),
    ("evil\x1b[2J\u{202e}\n/node_modules", 5000),
    ("node_modules", 10),
    ("emoji 🎉🎉/storybook-static", 0),
];

#[test]
fn every_screen_fits_every_terminal() {
    type Change = fn(&mut Tui);
    let changes: &[Change] = &[
        |_| {},
        |ui| ui.step = Step::Kinds,
        |ui| (ui.step, ui.scanning) = (Step::Kinds, true),
        |ui| (ui.step, ui.at_kind) = (Step::Kinds, KindRow::Group(1)),
        |ui| ui.step = Step::Amount,
        |ui| {
            ui.step = Step::Amount;
            ui.handle_keys(b"u");
        },
        |ui| ui.handle_keys(b"tttt"),
        |ui| ui.handle_keys(b"a "),
        |ui| ui.handle_keys(b"?"),
        |ui| ui.handle_keys("/räk".as_bytes()),
        |ui| ui.handle_keys(b"/no such folder"),
        |ui| ui.handle_keys(b"sG"),
        |ui| {
            ui.items[0].status = Status::Deleting;
            ui.items[0].freed = 1 << 30;
            ui.items[1].status = Status::Deleted;
            ui.items[2].status = Status::Pending;
            ui.items[3].status = Status::Failed("Permission denied (os error 13)".into());
            ui.items[4].risk = Some("for a test");
        },
        |ui| {
            ui.scanning = true;
            ui.items.iter_mut().for_each(|i| i.bytes = None);
        },
        |ui| {
            ui.items.clear();
            ui.resort();
        },
    ];
    for (n, change) in changes.iter().enumerate() {
        for color in [true, false] {
            for rows in [1, 2, 3, 5, 8, 12, 15, 16, 21, 22, 24, 40] {
                for cols in (1..14).chain([20, 43, 44, 59, 60, 71, 72, 80, 99, 100, 130, 200]) {
                    let mut ui = tui(FOUND);
                    make_tree(&mut ui, 3, worktree::Work::Unsaved("git\x1b".into()));
                    ui.color = color;
                    change(&mut ui);
                    let lines = ui.frame(rows, cols);
                    assert!(lines.len() <= rows, "{n}: {rows}x{cols}");
                    for l in plain(&lines) {
                        assert!(width(&l) <= cols, "{n}: {rows}x{cols}: {l:?}");
                        assert!(!l.contains(char::is_control), "{n}: {l:?}");
                    }
                }
            }
        }
    }
}

#[test]
fn the_row_under_the_cursor_is_always_on_screen() {
    let many: Vec<(String, u64)> = (0..50)
        .map(|i| (format!("p{i:02}/target"), 99 - i))
        .collect();
    let many: Vec<(&str, u64)> = many.iter().map(|(p, b)| (p.as_str(), *b)).collect();
    for rows in [5, 10, 24] {
        let mut ui = tui(&many);
        for key in [
            "G", "k", "u", "j", "g", "\x04", "\x1b[6~", "\x1b[5~", "\x1b[F", "\x1b[H",
        ] {
            screen(&mut ui, rows, 80);
            ui.handle_keys(key.as_bytes());
            let s = screen(&mut ui, rows, 80);
            let row = s.lines().find(|l| l.starts_with('▸')).expect(&s);
            let project = under_cursor(&ui);
            assert!(
                row.contains(project.trim_end_matches("/target")),
                "{key:?}: {s}"
            );
        }
    }
}

#[test]
fn the_screen_says_what_space_will_do() {
    let mut ui = tui(FOUND);
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("space delete this"), "{s}");
    assert!(s.contains("~/shop/node_modules"), "{s}");
    ui.handle_keys(b"tt");
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("space delete 2 selected"), "{s}");
    assert!(s.contains("● 2 selected, 3.2 GB"), "{s}");
    ui.handle_keys(b" ");
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("Delete 2 folders (3.2 GB)?"), "{s}");
    assert!(s.contains("shop") && s.contains("räksmörgås"), "{s}");
    assert!(!s.contains("storybook"), "only what will be deleted: {s}");
    ui.handle_keys(b"n");
    assert!(ui.items.iter().all(|i| i.status == Status::Idle));
    assert_eq!(ui.selected_ids().len(), 2, "cancelling keeps the selection");
}

#[test]
fn a_long_delete_question_says_how_many_do_not_fit() {
    let many: Vec<String> = (0..50).map(|i| format!("p{i:02}/target")).collect();
    let many: Vec<(&str, u64)> = many.iter().map(|p| (p.as_str(), 1 << 20)).collect();
    let mut ui = tui(&many);
    ui.handle_keys(b"a ");
    let s = screen(&mut ui, 24, 80);
    let listed = s.lines().filter(|l| l.contains(" target ")).count();
    let more = format!("… and {} more, {}.0 MB", 50 - listed, 50 - listed);
    assert!(listed > 5 && s.contains(&more), "{s}");
}

#[test]
fn while_searching_the_cursor_stays_with_its_folder() {
    let mut o = base_opts(true);
    (o.root, o.world) = ("/work".into(), World::DryRun);
    let mut ui = Tui::new(Arc::new(o), channel().0);
    (ui.step, ui.scanning) = (Step::List, true);
    ui.chosen.insert(Kind::Folder("target".into()));
    for (path, bytes) in [
        ("small/target", 1),
        ("big/target", 100),
        ("huge/target", 1000),
    ] {
        let path = Path::new("/work").join(path);
        let id = ui.items.len();
        find(&mut ui, id, path, bytes, None);
        ui.resort();
        assert_eq!(under_cursor(&ui), "small/target");
    }
    // So space deletes what it was aimed at, however the list moves meanwhile.
    ui.handle_keys(b" ");
    let deleting = |i: &Item| i.status == Status::Deleting;
    let which: Vec<bool> = ui.items.iter().map(deleting).collect();
    assert_eq!(which, [true, false, false]);
}

#[test]
fn the_filter_takes_any_letter_and_the_arrows_still_move() {
    let mut ui = tui(FOUND);
    ui.handle_keys("/RÄKx\x7f".as_bytes());
    assert_eq!(ui.filter, "RÄK");
    assert_eq!(under_cursor(&ui), "räksmörgås/node_modules");
    ui.handle_keys(b"\x7f\x7f\x7fnode\x1b[B");
    assert!(matches!(ui.prompt, Prompt::Filter(_)));
    assert_eq!(
        under_cursor(&ui),
        "日本語プロジェクト/a/very/long/way/down/to/the/日本語/node_modules"
    );
    ui.handle_keys(b"\r");
    assert!(matches!(ui.prompt, Prompt::None));
    assert_eq!(ui.order.len(), 5);
    ui.handle_keys(b"\x1b");
    assert!(ui.filter.is_empty() && ui.step == Step::List);
    ui.handle_keys(b"\x1b");
    assert!(ui.step == Step::Amount);
}

#[test]
fn the_bar_keeps_its_color_under_the_cursor() {
    let mut ui = tui(FOUND);
    let mut row = |change: fn(&mut Tui)| {
        change(&mut ui);
        let lines = ui.frame(24, 100);
        let row = lines.iter().find(|l| l.contains('▸'));
        row.expect("a cursor").clone()
    };
    let list = row(|_| {});
    assert!(list.contains("\x1b[45;7m█"), "{list:?}");
    let freeing = row(|ui| {
        ui.items[0].status = Status::Deleting;
        ui.items[0].freed = 2 << 30;
    });
    assert!(freeing.contains("\x1b[42;7m█"), "{freeing:?}");
    ui.items[0].status = Status::Idle;
    (ui.step, ui.at_kind) = (
        Step::Kinds,
        KindRow::Kind(Kind::Folder("node_modules".into())),
    );
    let mut row = |color, key: &[u8]| {
        ui.color = color;
        ui.handle_keys(key);
        let lines = ui.frame(24, 100);
        let row = lines.iter().find(|l| l.contains('▸'));
        row.expect("a cursor").clone()
    };
    assert!(row(true, b"").contains("\x1b[45;7m█"));
    assert!(row(true, b" ").contains("\x1b[100;7m█"), "not chosen");
    assert!(row(false, b" ").contains("\x1b[7m█"), "NO_COLOR");
}

#[test]
fn text_is_cut_by_columns() {
    assert_eq!(width("a\u{308}日🎉"), 5);
    assert_eq!(trunc_left("abc日本", 5), "…日本");
    assert_eq!(trunc_left("abc日本", 4), "…本");
    assert_eq!(trunc_right("日本abc", 4), "日…");
    assert_eq!(trunc_right("abc", 0), "");
    assert_eq!(bar(1, 1_000_000, 4), ("▏".into(), 3));
    assert_eq!(bar(9, 9, 4), ("████".into(), 0));
    assert_eq!(bar(0, 0, 4), ("".into(), 4));
    let ago = |days: u64| age_text(now_secs() - days * 86400);
    assert_eq!([ago(0), ago(1), ago(59)], ["today", "1 day", "59 days"]);
    assert_eq!(
        [ago(60), ago(729), ago(730)],
        ["2 months", "24 months", "2 years"]
    );
}

fn make_tree(ui: &mut Tui, id: usize, work: worktree::Work) {
    let tree = worktree::Worktree {
        path: ui.items[id].path.clone(),
        repo: "/work/.git".into(),
        branch: Some("fix/räk".to_string()),
        mtime: ui.items[id].mtime,
    };
    ui.apply(Event::Worktree(id, tree));
    ui.apply(Event::Checked(id, work));
    ui.chosen.insert(Kind::Worktree);
    ui.resort();
}

#[test]
fn step_1_starts_with_the_default_chosen() {
    let mut o = base_opts(true);
    o.targets = profile_targets("all").unwrap();
    o.worktrees = true;
    let mut ui = Tui::new(Arc::new(o), std::sync::mpsc::channel().0);
    ui.scanning = false;
    for (path, bytes) in [
        ("/a/node_modules", 100),
        ("/a/.next", 200),
        ("/b/target", 400),
    ] {
        let id = ui.items.len();
        find(&mut ui, id, path.into(), bytes, None);
    }
    let s = screen(&mut ui, 24, 100);
    for row in [
        "▼ ● Default ",
        "├─ ● .next ",
        "└─ ● node_modules ",
        "○ Worktrees ",
        "▼ ○ Other languages",
        "└─ ○ target ",
        "300 B in 2 folders chosen",
        "enter next",
    ] {
        assert!(s.contains(row), "{row:?}: {s}");
    }
    // one type less, and one from outside the default
    ui.handle_keys(b"j jjj ");
    let s = screen(&mut ui, 24, 100);
    for row in [
        "▼ ◐ Default ",
        "├─ ○ .next ",
        "● Other languages",
        "500 B in 2 folders chosen",
    ] {
        assert!(s.contains(row), "{row:?}: {s}");
    }
    // folded, the group still counts
    ui.handle_keys(b"\x1b[D");
    let s = screen(&mut ui, 24, 100);
    assert!(
        s.contains("▶ ● Other languages") && !s.contains(" target "),
        "{s}"
    );
    ui.handle_keys(b"aa");
    assert!(ui.chosen.is_empty());
    ui.handle_keys(b"\r");
    assert!(ui.step == Step::Kinds, "nothing chosen: nowhere to go");
    ui.handle_keys(b"a\r");
    assert!(ui.step == Step::Amount);
    ui.handle_keys(b"\x1b");
    assert!(ui.step == Step::Kinds && !ui.quitting);
}

#[test]
fn step_1_with_only_worktrees_and_with_the_pnpm_store() {
    let mut o = base_opts(true);
    (o.targets, o.worktrees) = (Vec::new(), true);
    o.targets_from = TargetsFrom::Profiles;
    let mut ui = Tui::new(Arc::new(o), channel().0);
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("● Worktrees") && !s.contains("All types"), "{s}");

    let mut o = base_opts(true);
    o.targets = profile_targets("all").unwrap();
    let mut ui = Tui::new(Arc::new(o), channel().0);
    find(&mut ui, 0, "/x/pnpm/store".into(), 100, None);
    find(&mut ui, 1, "/x/vendor/bundle".into(), 50, None);
    ui.handle_keys(b"jj");
    let s = screen(&mut ui, 24, 100);
    for row in [
        "○ Other languages",
        "○ pnpm/store ",
        "○ vendor/bundle ",
        " pnpm store (",
    ] {
        assert!(s.contains(row), "{row:?}: {s}");
    }
}

#[test]
fn enter_enter_asks_about_exactly_the_safe_folders() {
    use worktree::Work::*;
    let mut ui = tui(&[
        ("new/node_modules", 1),
        ("old/node_modules", 2),
        ("risky/node_modules", 4),
        ("saved", 8),
        ("saved/node_modules", 7),
        ("unsaved", 16),
        ("unsaved/node_modules", 15),
        ("unchecked", 32),
        ("undated/node_modules", 64),
    ]);
    ui.items[2].risk = Some("for a test");
    ui.items[8].mtime = None;
    make_tree(&mut ui, 3, Saved);
    make_tree(&mut ui, 5, Unsaved("1 file not committed".into()));
    make_tree(&mut ui, 7, Checking);
    let sorted = |mut v: Vec<usize>| {
        v.sort();
        v
    };
    assert_eq!(sorted(ui.preset(Amount::Safe)), [1, 3, 6]);
    assert_eq!(sorted(ui.preset(Amount::Unsafe)), [0, 1, 3, 5, 7, 8]);

    (ui.step, ui.scanning) = (Step::Kinds, true);
    ui.handle_keys(b"\r\r");
    assert!(
        ui.step == Step::Amount,
        "not before everything is found and checked"
    );
    ui.scanning = false;
    ui.handle_keys(b"\r");
    assert!(matches!(ui.prompt, Prompt::None), "first the checklist");
    assert_eq!(sorted(ui.selected_ids()), [1, 3, 6]);
    assert_eq!(sorted(ui.order.clone()), [1, 3, 6]);
    // largest first: unsaved/node_modules, saved, old/node_modules
    ui.handle_keys(b" j "); // space only chooses
    assert_eq!(ui.selected_ids(), [1]);
    ui.handle_keys(b"k "); // and chooses again
    assert_eq!(sorted(ui.selected_ids()), [1, 6]);
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("17 B in 2 of 3 folders will be deleted"), "{s}");
    assert!(s.contains("enter delete 2 "), "{s}");
    ui.handle_keys(b"\r");
    assert_eq!(sorted(asked(&ui)), [1, 6]);
    ui.handle_keys(b"n");
    assert_eq!(
        sorted(ui.selected_ids()),
        [1, 6],
        "no: back to the checklist"
    );
    ui.handle_keys(b"aa\r");
    assert!(matches!(ui.prompt, Prompt::None), "nothing chosen");
    assert!(ui.items.iter().all(|i| i.status == Status::Idle));

    ui.handle_keys(b"\x1bu\r");
    ui.handle_keys(b"\x1b");
    ui.handle_keys(b"u\r");
    assert_eq!(
        sorted(asked(&ui)[..2].to_vec()),
        [5, 7],
        "what loses work goes first"
    );
    for (rows, cols) in [(24, 100), (10, 40)] {
        let s = screen(&mut ui, rows, cols);
        assert!(s.contains("2 folders have unsaved work"), "{s}");
    }
    // Manual starts from nothing selected, or its space would delete all of these.
    ui.handle_keys(b"n");
    ui.handle_keys(b"\x1b");
    ui.handle_keys(b"m");
    assert!(ui.only.is_none() && ui.order.len() == 8);
    assert!(ui.selected_ids().is_empty());
}

/// What the question on screen is about.
fn asked(ui: &Tui) -> Vec<usize> {
    match &ui.prompt {
        Prompt::Confirm(batch) => batch.iter().map(|b| b.0).collect(),
        _ => panic!("no question"),
    }
}

/// The unsaved work that a yes would agree to lose.
fn agreed(ui: &Tui) -> Vec<Option<String>> {
    let Prompt::Confirm(batch) = &ui.prompt else {
        panic!("no question");
    };
    let agreed = |r: &Request| match &r.grounds {
        Grounds::Worktree { agreed } => agreed.clone(),
        g => panic!("not as a worktree: {g:?}"),
    };
    batch.iter().map(|b| agreed(&b.1)).collect()
}

#[test]
fn a_yes_only_agrees_to_what_the_question_said() {
    use worktree::Work::*;
    let mut ui = tui(&[("a", 1)]);
    make_tree(&mut ui, 0, Checking);
    ui.handle_keys(b" ");
    assert_eq!(agreed(&ui), [None], "nobody knows yet what would be lost");
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("not checked yet, kept if there is any"), "{s}");
    // git answers while the question is open: neither the question nor the yes changes
    ui.apply(Event::Checked(0, Unsaved("3 files not committed".into())));
    assert_eq!(agreed(&ui), [None]);
    ui.handle_keys(b"n ");
    assert_eq!(agreed(&ui), [Some("3 files not committed".into())]);
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("Unsaved work: 3 files not committed."), "{s}");
}

#[test]
fn a_build_folder_with_an_unsaved_worktree_in_it_is_asked_about() {
    use worktree::Work::*;
    let mut ui = tui(&[("old", 1), ("app/build", 10), ("app/build/site", 4)]);
    make_tree(&mut ui, 2, Unsaved("1 file not committed".into()));
    assert_eq!(ui.preset(Amount::Safe), [] as [usize; 0]);
    assert_eq!(ui.preset(Amount::Unsafe), [0, 1], "the worktree goes along");
    ui.handle_keys(b"g ");
    assert_eq!(asked(&ui), [1], "one folder, but not without a question");
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("1 file not committed in worktree site"), "{s}");
    ui.handle_keys(b"n");
    ui.apply(Event::Checked(2, Saved));
    assert_eq!(ui.preset(Amount::Safe), [1]);
    ui.gone(1, Status::Deleted);
    assert!(ui.items[2].status == Status::GoneAlong);
}

#[test]
fn progress_only_counts_what_can_still_come() {
    let mut ui = tui(&[("a/target", 100), ("b/target", 1000), ("c", 50), ("c/x", 9)]);
    make_tree(&mut ui, 2, worktree::Work::Saved);
    for it in ui.items.iter_mut().take(3) {
        it.status = Status::Deleting;
    }
    assert_eq!((ui.deleting(), ui.freed(), ui.goal()), (3, 0, 1150));
    ui.apply(Event::Freed(1, 10));
    ui.apply(Event::Deleted(1, Err("Permission denied".into())));
    assert_eq!((ui.deleting(), ui.freed(), ui.goal()), (2, 10, 160));
    ui.apply(Event::Freed(2, 60)); // more than was measured
    ui.apply(Event::Deleted(2, Ok(())));
    assert_eq!((ui.deleting(), ui.freed(), ui.goal()), (1, 70, 170));
    assert!(ui.items[3].status == Status::GoneAlong);
}

#[test]
fn filters_from_the_command_line_hold_in_the_tui() {
    let mut o = base_opts(true);
    (o.min_size, o.older_than_days) = (100, Some(30));
    let mut ui = Tui::new(Arc::new(o), channel().0);
    let days_ago = |d: u64| Some(now_secs() - d * 86400);
    for (id, (bytes, mtime)) in [
        (100, days_ago(30)),
        (99, days_ago(30)),
        (100, days_ago(29)),
        (100, None),
    ]
    .into_iter()
    .enumerate()
    {
        find(
            &mut ui,
            id,
            format!("/{id}/node_modules").into(),
            bytes,
            mtime,
        );
    }
    assert_eq!(ui.preset(Amount::Unsafe), [0]);
    ui.gone(0, Status::Deleted);
    ui.items[0].mtime = days_ago(0);
    assert!(ui.visible(0), "a deleted folder stays in the list");
}

#[test]
fn worktrees_in_hidden_home_folders_are_offered_unless_apps_need_them() {
    let home = std::env::var("HOME").unwrap();
    let risk = |p: &str, what| risk_reason(&Path::new(&home).join(p), what);
    for (path, worktree_too) in [
        (".agents/worktrees/a", false),
        (".vscode/extensions/a", true),
        (".tool/lib/node_modules/a", true),
        (".x/Some.app/a", true),
        (".config/a", true),
        ("Library/a", true),
    ] {
        assert!(risk(path, Subject::Folder).is_some(), "{path}");
        let found = risk(path, Subject::Worktree).is_some();
        assert_eq!(found, worktree_too, "{path}");
    }
}

#[test]
fn unsaved_work_is_never_deleted_without_a_question() {
    let mut ui = tui(&[("tree", 10), ("tree/node_modules", 9)]);
    make_tree(&mut ui, 0, worktree::Work::Unsaved("x".into()));
    for keys in ["g ", "gt "] {
        ui.handle_keys(keys.as_bytes());
        assert_eq!(asked(&ui), [0], "{keys}");
        ui.handle_keys(b"n");
    }
    ui.handle_keys(b"a ");
    // its node_modules goes along: one folder, counted once
    let s = screen(&mut ui, 24, 100);
    assert!(s.contains("Delete ") && s.contains("(10 B)?"), "{s}");
    ui.handle_keys(b"n");
    ui.gone(1, Status::Deleted);
    assert_eq!(
        ui.items[0].bytes,
        Some(1),
        "smaller without its node_modules"
    );
    ui.items[1].status = Status::Idle;
    ui.gone(0, Status::Pending);
    assert!(
        ui.items[1].status == Status::GoneAlong,
        "gone with its worktree"
    );
}
