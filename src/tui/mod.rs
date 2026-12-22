//! The interactive mode. `run` is all that the rest of the program sees. `Tui` decides what
//! is offered, chosen and asked about, and draws it. It never deletes anything itself: folders
//! come in as events (`Tui::apply`), and `delete` hands what has to go to `delete_paths`.

mod amount;
mod keys;
mod kinds;
mod list;
mod screen;
mod state;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{io, thread};

use crate::delete::{delete_paths, leave_on_signals, Grounds, Request, LEAVE};
use crate::event::Event;
use crate::options::{Opts, Sort, World};
use crate::os::term_size;
use crate::scan::start_scan;
use crate::term::stty;
use crate::text::human;
use crate::tui::amount::Amount;
use crate::tui::kinds::{Group, KindRow};
use crate::{cache, demo, worktree};

#[derive(PartialEq)]
enum Status {
    Idle,
    Deleting,
    Deleted,
    /// gone, its space is being freed in the background
    Pending,
    /// gone with the folder it was in
    GoneAlong,
    Failed(String),
}

/// What step 1 chooses from.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Kind {
    /// folders of this name
    Folder(String),
    /// whole git worktrees
    Worktree,
}

impl Kind {
    fn name(&self) -> &str {
        match self {
            Kind::Folder(name) => name,
            Kind::Worktree => "worktree",
        }
    }
}

struct Item {
    path: PathBuf,
    kind: Kind,
    bytes: Option<u64>,
    mtime: Option<u64>,
    status: Status,
    /// why apps may need it
    risk: Option<&'static str>,
    selected: bool,
    sig: u64,
    /// how much of it is deleted so far
    freed: u64,
    /// it is a git worktree
    tree: Option<Tree>,
}

struct Tree {
    branch: Option<String>,
    work: worktree::Work,
}

impl Item {
    /// What deleting it would lose.
    fn unsaved(&self) -> Option<String> {
        match &self.tree.as_ref()?.work {
            worktree::Work::Unsaved(what) => Some(what.clone()),
            worktree::Work::Checking => Some("not checked yet, kept if there is any".into()),
            worktree::Work::Saved => None,
        }
    }

    fn gone(&self) -> bool {
        matches!(
            self.status,
            Status::Deleted | Status::Pending | Status::GoneAlong
        )
    }

    /// On what grounds it may be deleted, and what the user agrees to by saying yes now.
    fn request(&self) -> Request {
        let grounds = match &self.tree {
            None => Grounds::Target,
            Some(t) => Grounds::Worktree {
                agreed: match &t.work {
                    worktree::Work::Unsaved(what) => Some(what.clone()),
                    // Nobody can agree to what is not known yet: the last check decides.
                    worktree::Work::Checking | worktree::Work::Saved => None,
                },
            },
        };
        Request {
            path: self.path.clone(),
            grounds,
        }
    }
}

/// Folders to delete, by id, as they were when the user was asked.
type Batch = Vec<(usize, Request)>;

/// What an event means for the screen.
#[derive(Default)]
struct Redraw {
    now: bool,
    sort: bool,
}

enum Prompt {
    None,
    Filter(String),
    Confirm(Batch),
    Help,
}

struct Tui {
    opts: Arc<Opts>,
    items: Vec<Item>,
    order: Vec<usize>, // visible items, sorted
    cursor: usize,     // index into `order`
    scroll: usize,
    sort: Sort,
    filter: String,
    prompt: Prompt,
    scanning: bool,
    took: Duration,
    started: Instant,
    quitting: bool,
    tx: Sender<Event>,
    /// results came from the change journal
    journal: bool,
    /// rows in the list when it was last drawn
    list_h: usize,
    step: Step,
    groups: Vec<Group>,
    /// the types chosen in step 1
    chosen: HashSet<Kind>,
    at_kind: KindRow,
    amount: Amount,
    /// what Safe or Unsafe picked: step 3 shows nothing else
    only: Option<HashSet<usize>>,
    home: Option<PathBuf>,
    color: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    /// 1: which types of folders
    Kinds,
    /// 2: safe, unsafe or manual
    Amount,
    /// 3: the folders themselves
    List,
}

// Only these two know whether the folders are real.

fn scan_world(opts: Arc<Opts>, tx: Sender<Event>) {
    match opts.world {
        World::Demo => demo::scan(opts, tx),
        World::Disk | World::DryRun => start_scan(opts, tx),
    }
}

/// Delete `batch`, whose folders have these `sizes`, all at once: selecting everything is as
/// fast as `delete-all`.
fn delete(opts: Arc<Opts>, batch: Batch, sizes: Vec<u64>, tx: Sender<Event>) {
    let (ids, requests): (Vec<usize>, Vec<Request>) = batch.into_iter().unzip();
    thread::spawn(move || match opts.world {
        World::Demo => {
            let paths = requests.into_iter().map(|r| r.path);
            for (id, (path, bytes)) in ids.into_iter().zip(paths.zip(sizes)) {
                demo::delete(id, &path, bytes, &tx);
            }
        }
        World::DryRun => {
            thread::sleep(Duration::from_millis(300));
            for (id, bytes) in ids.into_iter().zip(sizes) {
                let _ = tx.send(Event::Freed(id, bytes));
                let _ = tx.send(Event::Deleted(id, Ok(())));
            }
        }
        World::Disk => delete_paths(&opts, &requests, false, &mut |ev| {
            let _ = tx.send(match ev {
                Event::Freed(i, b) => Event::Freed(ids[i], b),
                Event::Deleted(i, r) => Event::Deleted(ids[i], r),
                Event::Pending(i) => Event::Pending(ids[i]),
                _ => return,
            });
        }),
    });
}

pub fn run(opts: Arc<Opts>) -> i32 {
    leave_on_signals();
    let saved = stty(&["-g"]);
    stty(&[
        "-icanon", "-echo", "-isig", "-ixon", "min", "1", "time", "0",
    ]);
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J");

    let (tx, rx): (Sender<Event>, Receiver<Event>) = channel();
    {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut b = [0u8; 64];
            while let Ok(n) = stdin.read(&mut b) {
                if n == 0 || tx.send(Event::Key(b[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
    }
    scan_world(opts.clone(), tx.clone());

    let mut ui = Tui::new(opts, tx);
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut dirty = true;
    let mut size = term_size();
    let mut signalled = false;
    loop {
        let first = match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(ev) => Some(ev),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut urgent = false;
        let mut need_sort = false;
        for ev in first
            .into_iter()
            .chain(std::iter::from_fn(|| rx.try_recv().ok()))
        {
            let redraw = ui.apply(ev);
            urgent |= redraw.now;
            need_sort |= redraw.sort;
            dirty = true;
        }
        // A closed terminal or `kill` leaves like `q` does.
        signalled |= !ui.quitting && LEAVE.load(SeqCst);
        ui.quitting |= signalled;
        if ui.quitting {
            LEAVE.store(true, SeqCst); // what is still being freed goes on in the background
            if ui.deleting() == 0 {
                break;
            }
        }
        if need_sort {
            ui.resort();
        }
        if ui.scanning || ui.deleting() > 0 {
            dirty = true; // keep the spinner moving
        }
        if term_size() != size {
            size = term_size();
            let _ = out.write_all(b"\x1b[2J");
            dirty = true;
            urgent = true;
        }
        if dirty && (urgent || last_draw.elapsed() >= Duration::from_millis(50)) {
            ui.draw(size, &mut out);
            last_draw = Instant::now();
            dirty = false;
        }
    }

    let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
    let _ = out.flush();
    if let Some(s) = saved {
        stty(&[&s]);
    }
    if !ui.scanning && !ui.opts.no_size && !ui.opts.no_cache {
        let measured: Vec<(PathBuf, u64, u64)> = ui
            .items
            .iter()
            .filter(|i| i.status == Status::Idle && !i.path.as_os_str().is_empty())
            .filter_map(|i| i.bytes.map(|b| (i.path.clone(), i.sig, b)))
            .collect();
        cache::save(&ui.opts.root, &measured);
    }
    let n_deleted = ui
        .items
        .iter()
        .filter(|i| matches!(i.status, Status::Deleted | Status::Pending))
        .count();
    let pending = ui.items.iter().any(|i| i.status == Status::Pending);
    // Not println!: that panics when the terminal is gone.
    let _ = writeln!(
        out,
        "purgeon: deleted {n_deleted} folder(s), freed {}{}.",
        human(ui.freed()),
        match ui.opts.world {
            World::Demo => " (demo: nothing was)",
            World::DryRun => " (dry run)",
            World::Disk if pending => "; the rest is being freed in the background",
            World::Disk => "",
        }
    );
    match signalled {
        true => 130,
        false => 0,
    }
}
