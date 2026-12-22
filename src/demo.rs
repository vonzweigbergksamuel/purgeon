//! `--demo`: the TUI over made-up folders. It is fed the same events as by a real scan and
//! a real delete, but nothing here opens, lists or deletes a file.

use std::path::Path;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::delete::LEAVE;
use crate::event::Event;
use crate::options::Opts;
use crate::project::now_secs;
use crate::worktree::{self, Work};

pub const HOME: &str = "/demo";
pub const ROOT: &str = "/demo/code";

/// Deleting this one fails, to show what that looks like.
const STUCK: &str = "client/legacy-shop/node_modules";

const MB: u64 = 1 << 20;

/// Path below the root, size in MB, days since the project was changed.
const FOLDERS: &[(&str, u64, u64)] = &[
    ("webshop/apps/storefront/node_modules", 1843, 2),
    ("webshop/apps/storefront/.next", 612, 2),
    ("webshop/apps/admin/node_modules", 934, 2),
    ("webshop/.turbo", 341, 2),
    ("portfolio-2022/node_modules", 702, 940),
    ("portfolio-2022/.next", 118, 940),
    (
        "client/dashboard/packages/design-system/node_modules",
        488,
        211,
    ),
    ("client/dashboard/node_modules", 455, 211),
    ("client/dashboard/.turbo", 96, 211),
    ("client/dashboard/coverage", 7, 211),
    (STUCK, 267, 1200),
    ("playground/three-js-test/node_modules", 310, 402),
    ("playground/svelte-demo/node_modules", 188, 377),
    ("playground/svelte-demo/.svelte-kit", 4, 377),
    ("playground/räksmörgås/node_modules", 64, 30),
    ("playground/日本語プロジェクト/node_modules", 52, 12),
    ("blog/node_modules", 143, 58),
    ("blog/.next", 71, 58),
    ("tools/release-bot/node_modules", 22, 0),
    ("tools/Recorder.app/Contents/node_modules", 80, 90),
    ("rust/raytracer/target", 2410, 120),
    ("rust/cli/target", 780, 1),
    ("ml/notebooks/.venv", 1210, 300),
    ("ml/notebooks/__pycache__", 3, 300),
    ("ios/Camera/.build", 540, 64),
    ("webshop/.claude/worktrees/fix-login/node_modules", 1790, 21),
    (
        "webshop/.claude/worktrees/new-checkout/node_modules",
        1801,
        34,
    ),
    (
        "webshop/.claude/worktrees/review-2412/node_modules",
        1795,
        1,
    ),
];

/// Path, size, age, branch, and what would be lost ("" = nothing).
const WORKTREES: &[(&str, u64, u64, Option<&str>, &str)] = &[
    (
        "webshop/.claude/worktrees/fix-login",
        1832,
        21,
        Some("fix-login"),
        "",
    ),
    (
        "webshop/.claude/worktrees/new-checkout",
        1846,
        34,
        Some("new-checkout"),
        "3 files not committed",
    ),
    (
        "webshop/.claude/worktrees/review-2412",
        1838,
        1,
        Some("review-2412"),
        "",
    ),
    (
        "webshop/.claude/worktrees/spike",
        41,
        90,
        None,
        "2 commits on no branch",
    ),
];

/// What `-t` or `-p` asked for, by name only: there is no disk to check rules on.
pub fn scan(opts: Arc<Opts>, tx: Sender<Event>) {
    thread::spawn(move || {
        let t0 = Instant::now();
        let root = Path::new(ROOT);
        let days_ago = |days: u64| Some(now_secs().saturating_sub(days * 86400));
        let wanted = |p: &str| {
            let name = p.rsplit('/').next().unwrap_or(p).as_bytes();
            opts.targets.iter().any(|t| t.name == name)
        };
        // 60 more, so that there is something to scroll in
        let small = (1..=60).map(|i| {
            (
                format!("experiments/exp-{i:02}/node_modules"),
                61 - i,
                i * 9,
            )
        });
        let folders: Vec<(String, u64, u64)> = FOLDERS
            .iter()
            .map(|f| (f.0.to_string(), f.1, f.2))
            .chain(small)
            .filter(|f| wanted(&f.0))
            .collect();
        for (id, (path, mb, days)) in folders.iter().enumerate() {
            thread::sleep(Duration::from_millis(25));
            let path = root.join(path);
            let _ = tx.send(Event::Found(id, path.clone(), 0));
            let _ = tx.send(Event::Known(id, path, 0, mb * MB, days_ago(*days)));
        }
        let trees = if opts.worktrees { WORKTREES } else { &[] };
        for (i, (path, mb, days, branch, lost)) in trees.iter().enumerate() {
            let (id, path) = (folders.len() + i, root.join(path));
            let tree = worktree::Worktree {
                path: path.clone(),
                repo: root.join("webshop/.git"),
                branch: branch.map(str::to_string),
                mtime: days_ago(*days),
            };
            let _ = tx.send(Event::Worktree(id, tree));
            thread::sleep(Duration::from_millis(150));
            let _ = tx.send(Event::Known(id, path, 0, mb * MB, days_ago(*days)));
            let _ = tx.send(Event::Checked(
                id,
                match *lost {
                    "" => Work::Saved,
                    lost => Work::Unsaved(lost.into()),
                },
            ));
        }
        let _ = tx.send(Event::ScanDone(t0.elapsed()));
    });
}

/// Pretend to free a folder, about 2 GB a second.
pub fn delete(id: usize, path: &Path, bytes: u64, tx: &Sender<Event>) {
    if path == Path::new(ROOT).join(STUCK) {
        let why = format!("{}: Permission denied (this is the demo)", path.display());
        let _ = tx.send(Event::Deleted(id, Err(why)));
        return;
    }
    let mut left = bytes;
    while left > 0 && !LEAVE.load(SeqCst) {
        thread::sleep(Duration::from_millis(20));
        let now = left.min(40 * MB);
        left -= now;
        let _ = tx.send(Event::Freed(id, now));
    }
    let _ = tx.send(match left {
        0 => Event::Deleted(id, Ok(())),
        _ => Event::Pending(id),
    });
}
