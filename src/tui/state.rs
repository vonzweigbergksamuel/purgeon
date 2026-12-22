//! What is found, chosen, asked about and deleted.

use std::collections::HashSet;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::event::Event;
use crate::options::{Opts, Sort, TargetsFrom, World};
use crate::risk::{risk_reason, Subject};
use crate::scan::passes;
use crate::targets::Target;
use crate::tui::amount::Amount;
use crate::tui::kinds::{groups, KindRow};
use crate::tui::list::name_of;
use crate::tui::{delete, Batch, Item, Kind, Prompt, Redraw, Status, Step, Tree, Tui};
use crate::{demo, worktree};

impl Tui {
    pub(super) fn new(opts: Arc<Opts>, tx: Sender<Event>) -> Tui {
        let home = match opts.world {
            World::Demo => Some(PathBuf::from(demo::HOME)),
            _ => std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok()),
        };
        let groups = groups(&opts);
        // `-p` has said which ones.
        let all = opts.select_all || opts.targets_from == TargetsFrom::Profiles;
        let from_start = if all { groups.len() } else { 1 };
        let chosen = groups[..from_start].iter().flat_map(|g| g.kinds.clone());
        let chosen: HashSet<Kind> = chosen.collect();
        Tui {
            step: match opts.targets_from {
                TargetsFrom::Names => Step::Amount, // `-t` has answered step 1
                _ => Step::Kinds,
            },
            groups,
            chosen,
            at_kind: KindRow::Group(0),
            amount: Amount::Safe,
            only: None,
            sort: opts.sort,
            opts,
            items: Vec::new(),
            order: Vec::new(),
            cursor: 0,
            scroll: 0,
            filter: String::new(),
            prompt: Prompt::None,
            scanning: true,
            took: Duration::ZERO,
            started: Instant::now(),
            quitting: false,
            tx,
            journal: false,
            list_h: 1,
            home,
            color: std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        }
    }

    /// Take in what the scan, a delete or the keyboard has to say.
    pub(super) fn apply(&mut self, ev: Event) -> Redraw {
        let (mut now, mut sort) = (false, false);
        match ev {
            Event::Found(id, path, sig) => {
                let risk = risk_reason(&path, Subject::Folder);
                let name = path.file_name().unwrap_or_default().as_bytes();
                let target = self.opts.targets.iter().find(|t| t.name == name);
                let kind = target.map_or_else(|| name_of(&path), Target::label);
                self.add(id, Kind::Folder(kind), path, risk).sig = sig;
                sort = true;
            }
            Event::Worktree(id, w) => {
                let risk = risk_reason(&w.path, Subject::Worktree);
                let it = self.add(id, Kind::Worktree, w.path, risk);
                it.mtime = w.mtime;
                it.tree = Some(Tree {
                    branch: w.branch,
                    work: worktree::Work::Checking,
                });
                sort = true;
            }
            Event::Known(id, _, _, bytes, mtime) => {
                let it = &mut self.items[id];
                (it.bytes, it.mtime) = (Some(bytes), mtime);
                sort = true;
            }
            Event::Checked(id, work) => {
                if let Some(t) = &mut self.items[id].tree {
                    t.work = work;
                }
            }
            Event::Index(how) => self.journal = how == "incremental",
            Event::ScanDone(took) => {
                (self.scanning, self.took) = (false, took);
                now = true;
            }
            Event::Key(k) => {
                self.handle_keys(&k);
                now = true;
            }
            Event::Freed(id, bytes) => self.items[id].freed += bytes,
            Event::Pending(id) => {
                self.gone(id, Status::Pending);
                now = true;
            }
            Event::Deleted(id, result) => {
                match result {
                    Ok(()) => self.gone(id, Status::Deleted),
                    Err(why) => {
                        // The row says which folder: leave the room to the reason.
                        let it = &mut self.items[id];
                        let path = format!("{}: ", it.path.display());
                        let why = why.strip_prefix(&path).unwrap_or(&why).to_string();
                        it.status = Status::Failed(why);
                    }
                }
                now = true;
            }
            // only between the walk and `start_scan`
            Event::Sized(..) | Event::Repo(_) | Event::Closed | Event::Changed(..) => {}
        }
        Redraw { now, sort }
    }

    fn add(
        &mut self,
        id: usize,
        kind: Kind,
        path: PathBuf,
        risk: Option<&'static str>,
    ) -> &mut Item {
        if self.items.len() <= id {
            // ids may arrive out of order: one without a path is not there yet
            self.items.resize_with(id + 1, || Item {
                path: PathBuf::new(),
                kind: Kind::Folder(String::new()),
                bytes: None,
                mtime: None,
                status: Status::Idle,
                risk: None,
                selected: false,
                sig: 0,
                freed: 0,
                tree: None,
            });
        }
        let it = &mut self.items[id];
        (it.path, it.kind, it.risk) = (path, kind, risk);
        it.selected = self.opts.select_all && risk.is_none();
        it
    }

    pub(super) fn is_idle(&self, i: usize) -> bool {
        self.items[i].status == Status::Idle
    }

    /// Found, not hidden as something apps need, and let through by `--min-size` and
    /// `--older-than`.
    pub(super) fn offered(&self, i: usize) -> bool {
        let it = &self.items[i];
        !it.path.as_os_str().is_empty()
            && (self.opts.include_sensitive || it.risk.is_none())
            && (!self.is_idle(i) || passes(&self.opts, it.bytes.unwrap_or(0), it.mtime))
    }

    /// In the list of step 3?
    pub(super) fn visible(&self, i: usize) -> bool {
        let path = || self.items[i].path.to_string_lossy().to_lowercase();
        self.offered(i)
            && self.chosen.contains(&self.items[i].kind)
            && self.only.as_ref().is_none_or(|o| o.contains(&i))
            && (self.filter.is_empty() || path().contains(&self.filter.to_lowercase()))
    }

    /// What deleting it would lose, as far as we know: its own work, or that of a worktree
    /// somebody has put inside a build folder.
    pub(super) fn unsaved(&self, i: usize) -> Option<String> {
        let it = &self.items[i];
        if it.tree.is_some() {
            return it.unsaved();
        }
        let inside =
            |o: &Item| o.tree.is_some() && o.status == Status::Idle && o.path.starts_with(&it.path);
        let mut inside = self.items.iter().filter(|o| inside(o));
        inside.find_map(|o| Some(format!("{} in worktree {}", o.unsaved()?, name_of(&o.path))))
    }

    pub(super) fn deleting(&self) -> usize {
        let deleting = |i: &&Item| i.status == Status::Deleting;
        self.items.iter().filter(deleting).count()
    }

    pub(super) fn freed(&self) -> u64 {
        self.items.iter().map(|i| i.freed).sum()
    }

    /// How much space there will be when the deletes so far are done. One that failed only
    /// counts with what it did free.
    pub(super) fn goal(&self) -> u64 {
        let goal = |i: &Item| match i.status {
            Status::Deleting | Status::Deleted | Status::Pending => {
                i.bytes.unwrap_or(0).max(i.freed)
            }
            _ => i.freed,
        };
        self.items.iter().map(goal).sum()
    }

    /// `ids` without what goes along with another of them: the build folders in a worktree,
    /// and a worktree that somebody has put in a build folder.
    pub(super) fn outermost(&self, ids: &[usize]) -> Vec<usize> {
        let is_tree = |i: usize| self.items[i].tree.is_some();
        let path = |&i: &usize| self.items[i].path.as_path();
        let trees = ids.iter().filter(|&&i| is_tree(i));
        let trees: HashSet<&Path> = trees.map(path).collect();
        if trees.is_empty() {
            return ids.to_vec(); // build folders are never inside each other
        }
        let all: HashSet<&Path> = ids.iter().map(path).collect();
        let free = |i: &usize| {
            let outer = if is_tree(*i) { &all } else { &trees };
            !path(i).ancestors().skip(1).any(|a| outer.contains(a))
        };
        ids.iter().copied().filter(free).collect()
    }

    pub(super) fn resort(&mut self) {
        let keep = self.order.get(self.cursor).copied();
        self.order = (0..self.items.len()).filter(|&i| self.visible(i)).collect();
        let items = &self.items;
        match self.sort {
            Sort::Size => self.order.sort_by(|&a, &b| {
                items[b]
                    .bytes
                    .unwrap_or(0)
                    .cmp(&items[a].bytes.unwrap_or(0))
                    .then(a.cmp(&b))
            }),
            Sort::Path => self
                .order
                .sort_by(|&a, &b| items[a].path.cmp(&items[b].path)),
            Sort::Age => self.order.sort_by(|&a, &b| {
                items[a]
                    .mtime
                    .unwrap_or(u64::MAX)
                    .cmp(&items[b].mtime.unwrap_or(u64::MAX))
                    .then(a.cmp(&b))
            }),
            Sort::None => {}
        }
        self.cursor = keep
            .and_then(|k| self.order.iter().position(|&i| i == k))
            .unwrap_or(self.cursor.min(self.order.len().saturating_sub(1)));
    }

    pub(super) fn selected_ids(&self) -> Vec<usize> {
        self.order
            .iter()
            .copied()
            .filter(|&i| self.items[i].selected && self.is_idle(i))
            .collect()
    }

    pub(super) fn resort_from_top(&mut self) {
        self.order.clear();
        self.cursor = 0;
        self.resort();
    }

    /// Space/d: delete the selection, or the current row if nothing is selected.
    pub(super) fn request_delete(&mut self) {
        let sel = self.selected_ids();
        if sel.is_empty() {
            let Some(&id) = self.order.get(self.cursor) else {
                return;
            };
            if !self.is_idle(id) {
                return;
            }
            self.delete_or_ask(vec![id]);
        } else {
            self.delete_or_ask(sel);
        }
    }

    /// One folder goes right away, like in npkill. Several, or unsaved work, only after a yes.
    fn delete_or_ask(&mut self, ids: Vec<usize>) {
        match ids[..] {
            [one] if self.unsaved(one).is_none() => self.start_delete(self.batch(&ids)),
            _ => self.ask(ids),
        }
    }

    /// Choose or unchoose the row under the cursor.
    pub(super) fn toggle_row(&mut self) {
        if let Some(&id) = self.order.get(self.cursor) {
            let it = &mut self.items[id];
            it.selected = !it.selected && it.status == Status::Idle;
        }
    }

    /// The folders of `ids` that can still go, each with its grounds.
    fn batch(&self, ids: &[usize]) -> Batch {
        let ids = self.outermost(ids).into_iter();
        ids.filter(|&i| self.is_idle(i))
            .map(|i| (i, self.items[i].request()))
            .collect()
    }

    pub(super) fn start_delete(&mut self, mut batch: Batch) {
        batch.retain(|(id, _)| self.items[*id].status == Status::Idle);
        if batch.is_empty() {
            return;
        }
        let mut sizes = Vec::new();
        for (id, _) in &batch {
            let it = &mut self.items[*id];
            (it.status, it.selected) = (Status::Deleting, false);
            sizes.push(it.bytes.unwrap_or(0));
        }
        delete(self.opts.clone(), batch, sizes, self.tx.clone());
    }

    pub(super) fn ask(&mut self, ids: Vec<usize>) {
        let mut batch = self.batch(&ids);
        // What would lose work goes first, so it cannot hide below the end of the list.
        batch.sort_by_key(|&(i, _)| self.unsaved(i).is_none());
        self.prompt = Prompt::Confirm(batch);
    }

    /// A folder is out of its project. What it means for the others: those inside it went
    /// along, and a worktree is smaller without one of its folders.
    pub(super) fn gone(&mut self, id: usize, status: Status) {
        let path = std::mem::take(&mut self.items[id].path);
        let bytes = self.items[id].bytes.unwrap_or(0);
        for it in self.items.iter_mut().filter(|i| i.status == Status::Idle) {
            if it.path.starts_with(&path) {
                it.selected = false;
                it.status = Status::GoneAlong;
            } else if it.tree.is_some() && path.starts_with(&it.path) {
                it.bytes = it.bytes.map(|b| b.saturating_sub(bytes));
            }
        }
        self.items[id].path = path;
        self.items[id].status = status;
    }

    pub(super) fn toggle_all(&mut self) {
        let idle: Vec<usize> = self
            .order
            .iter()
            .copied()
            .filter(|&i| self.is_idle(i))
            .collect();
        let all = idle.iter().all(|&i| self.items[i].selected);
        for i in idle {
            self.items[i].selected = !all;
        }
    }

    /// How many folders, and how big together. What lies in a worktree counts once.
    pub(super) fn sum(&self, ids: &[usize]) -> (usize, u64) {
        self.outermost(ids).iter().fold((0, 0), |(n, b), &i| {
            (n + 1, b + self.items[i].bytes.unwrap_or(0))
        })
    }

    /// Everything of the chosen types.
    pub(super) fn chosen_ids(&self) -> Vec<usize> {
        (0..self.items.len())
            .filter(|&i| {
                self.is_idle(i) && self.offered(i) && self.chosen.contains(&self.items[i].kind)
            })
            .collect()
    }
}
