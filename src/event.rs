//! What the workers report, to the batch modes and to the TUI.

use std::path::PathBuf;
use std::time::Duration;

use crate::worktree;

pub enum Event {
    /// A folder was found: id, path, size-cache signature. Its size follows.
    Found(usize, PathBuf, u64),
    /// Size of a found folder (from the walker; `start_scan` turns it into `Known`).
    Sized(usize, u64),
    /// Everything about a found folder: id, path, signature, bytes, project mtime.
    Known(usize, PathBuf, u64, u64, Option<u64>),
    /// A folder with a `.git` in it (only with `Opts::worktrees` or `Opts::ages`).
    Repo(PathBuf),
    /// A folder that may not be opened (only with `Opts::worktrees`).
    Closed,
    /// When the newest file in this folder was changed (only with `Opts::ages`).
    Changed(PathBuf, u64),
    /// A git worktree was found. `Known` and `Checked` follow.
    Worktree(usize, worktree::Worktree),
    /// Whether deleting this worktree would lose work.
    Checked(usize, worktree::Work),
    /// How this scan was done: "incremental" (change journal), "full" or "off".
    Index(&'static str),
    ScanDone(Duration),
    Key(Vec<u8>),
    /// Files of this size were just deleted from folder id.
    Freed(usize, u64),
    /// The folder is gone and its space is free, or why not.
    Deleted(usize, Result<(), String>),
    /// The folder is gone; its space is being freed in the background.
    Pending(usize),
}
