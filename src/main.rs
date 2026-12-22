//! purgeon — a very fast npkill alternative.
//!
//! * Parallel directory walk (one shared work queue, depth-first, all cores).
//! * On macOS, `getattrlistbulk(2)` reads names, types and allocated sizes of a
//!   whole directory per syscall instead of one `lstat` per file.
//! * Sizes of every found folder are computed in parallel *while* the search
//!   keeps going, and results stream into the UI as they arrive.
//! * Deletion moves folders away first (instant, all or nothing), then frees the
//!   space on several threads, big files first, with real progress.
//!
//! No dependencies beyond `std` (+ a few libc symbols declared by hand).

mod batch;
mod cache;
mod delete;
mod demo;
mod dirfd;
mod event;
mod index;
mod lister;
mod options;
mod os;
mod project;
mod risk;
mod scan;
mod targets;
mod term;
#[cfg(test)]
mod tests;
mod text;
mod tui;
mod walk;
mod worktree;

use std::sync::Arc;

use batch::{run_delete, run_delete_all, run_scan};
use delete::trash;
use options::{parse_args, Mode, World};
use os::raise_fd_limit;

fn main() {
    raise_fd_limit();
    let opts = Arc::new(parse_args());
    if opts.mode != Mode::Reap && opts.world == World::Disk {
        trash::resume_leftovers(&opts);
    }
    let code = match opts.mode {
        Mode::Tui => tui::run(opts),
        Mode::Scan => run_scan(&opts),
        Mode::Delete => run_delete(&opts),
        Mode::DeleteAll => run_delete_all(&opts),
        Mode::Reap => trash::reap(&opts),
    };
    std::process::exit(code)
}
