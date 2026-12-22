//! A whole scan: the walker together with the change journal, project ages and filters.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use crate::batch::npkill_result;
use crate::event::Event;
use crate::options::{Format, Opts, Sort};
use crate::project::{now_secs, project_mtime, Ages};
use crate::risk::{risk_reason, Subject};
use crate::targets::is_pnpm_store;
use crate::text::{human, json_str};
use crate::walk::{start_search, Start};
use crate::worktree::Work;
use crate::{cache, index, worktree};

/// Search `opts.root` for TARGET folders. Uses the change journal when an index from an
/// earlier run is valid (macOS), and writes a fresh index when the search is done.
/// Sends `Index` first, then `Found` + `Known` per folder (never `Sized`), then `ScanDone`.
/// With `Opts::ages`, `Known` comes again for a project that turns out to be younger.
pub fn start_scan(opts: Arc<Opts>, tx: Sender<Event>) {
    let t0 = Instant::now(); // reading the journal is part of the scan
    thread::spawn(move || {
        // Captured before the walk: whatever changes from here on is replayed next time.
        let stamp = index::enabled(&opts)
            .then(|| index::stamp(&opts.root))
            .flatten();
        let plan = stamp.as_ref().and_then(|st| index::plan(&opts, st));
        let _ = tx.send(Event::Index(match (&stamp, &plan) {
            (None, _) => "off",
            (Some(_), None) => "full",
            (Some(_), Some(_)) => "incremental",
        }));
        let (itx, irx) = channel();
        let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
        let mut changed: BTreeMap<PathBuf, u64> = BTreeMap::new();
        let (start, walked) = match plan {
            Some((mut p, walked)) => {
                repos.append(&mut p.repos);
                changed.append(&mut p.changed);
                (Start::Incremental(p), walked)
            }
            None => (Start::Scan(opts.root.clone()), now_secs()),
        };
        let mut next_id = 0;
        start_search(opts.clone(), itx, start);
        let mut pending: HashMap<usize, (PathBuf, u64)> = HashMap::new();
        let mut done: Vec<(PathBuf, u64, u64, Option<u64>)> = Vec::new();
        let mut ids: Vec<usize> = Vec::new(); // of `done`
        for ev in irx {
            match ev {
                Event::Changed(dir, newest) => {
                    changed.insert(dir, newest);
                }
                Event::Repo(dir) => {
                    repos.insert(dir);
                }
                Event::Found(id, p, sig) => {
                    next_id = next_id.max(id + 1);
                    pending.insert(id, (p.clone(), sig));
                    let _ = tx.send(Event::Found(id, p, sig));
                }
                Event::Sized(id, bytes) => {
                    if let Some((p, sig)) = pending.remove(&id) {
                        let m = project_mtime(&p);
                        done.push((p.clone(), sig, bytes, m));
                        ids.push(id);
                        let _ = tx.send(Event::Known(id, p, sig, bytes, m));
                    }
                }
                Event::Known(id, p, sig, bytes, m) => {
                    pending.remove(&id);
                    done.push((p.clone(), sig, bytes, m));
                    ids.push(id);
                    let _ = tx.send(Event::Known(id, p, sig, bytes, m));
                }
                Event::ScanDone(_) => {
                    // Written before ScanDone is passed on: the caller may exit right after.
                    repos.retain(|d| fs::symlink_metadata(d.join(".git")).is_ok());
                    if let Some(st) = &stamp {
                        index::save(&opts, st, walked, &done, &repos, &changed);
                    }
                    let mut ages = Ages::new(&opts.root, changed, &repos);
                    if opts.ages {
                        for (id, (p, sig, bytes, m)) in ids.into_iter().zip(done) {
                            let real = match p.parent() {
                                Some(dir) if !is_pnpm_store(&p) => ages.of(dir, m),
                                _ => m,
                            };
                            if real != m {
                                let _ = tx.send(Event::Known(id, p, sig, bytes, real));
                            }
                        }
                    }
                    if opts.worktrees {
                        worktree::report(&opts, &repos, &mut ages, next_id, &tx);
                    }
                    let _ = tx.send(Event::ScanDone(t0.elapsed()));
                    break;
                }
                other => {
                    let _ = tx.send(other);
                }
            }
        }
    });
}

pub struct Hit {
    pub path: PathBuf,
    pub bytes: u64,
    /// when the project was last changed. None = unknown
    pub mtime: Option<u64>,
    pub risk: Option<&'static str>,
    /// it is a git worktree
    pub tree: Option<Tree>,
}

#[derive(Clone)]
pub struct Tree {
    /// None = on no branch
    pub branch: Option<String>,
    /// what deleting it would lose
    pub unsaved: Option<String>,
}

impl Hit {
    pub fn risky(&self) -> bool {
        self.risk.is_some()
    }

    pub fn json(&self) -> String {
        let or_null = |v: Option<String>| v.unwrap_or("null".into());
        let age = |m| (now_secs().saturating_sub(m) / 86400).to_string();
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let (target, tree) = match &self.tree {
            None => (json_str(&name), String::new()),
            Some(t) => {
                let text = |s: &Option<String>| or_null(s.as_deref().map(json_str));
                let (branch, unsaved) = (text(&t.branch), text(&t.unsaved));
                let tree = format!(",\"branch\":{branch},\"unsaved\":{unsaved}");
                (json_str("worktree"), tree)
            }
        };
        format!("{{\"path\":{},\"target\":{target},\"bytes\":{},\"size\":{},\"risky\":{},\"project_mtime\":{},\"age_days\":{}{tree}}}",
            json_str(&self.path.to_string_lossy()),
            self.bytes, json_str(&human(self.bytes)), self.risky(),
            or_null(self.mtime.map(|m| m.to_string())), or_null(self.mtime.map(age)))
    }
}

/// How big `hits` are together. What lies in another one of them counts once.
pub fn total(hits: &[Hit]) -> u64 {
    let all: HashSet<&Path> = hits.iter().map(|h| h.path.as_path()).collect();
    let inside = |h: &&Hit| h.path.ancestors().skip(1).any(|a| all.contains(a));
    hits.iter().filter(|h| !inside(h)).map(|h| h.bytes).sum()
}

/// `--min-size` and `--older-than`.
pub fn passes(opts: &Opts, bytes: u64, mtime: Option<u64>) -> bool {
    if bytes < opts.min_size {
        return false;
    }
    if let Some(days) = opts.older_than_days {
        match mtime {
            Some(m) if now_secs().saturating_sub(m) >= days.saturating_mul(86400) => {}
            _ => return false,
        }
    }
    true
}

pub struct Collected {
    pub hits: Vec<Hit>,
    /// worktrees with unsaved work, also those the filters leave out
    pub unsaved: Vec<PathBuf>,
    pub took: Duration,
    pub seen: usize,
    pub index: &'static str,
}

/// Run a search to completion and return every hit that passes the filters, sorted and limited.
/// With `--ndjson`, also prints each hit. That has to wait for the end of the walk: until
/// then, nobody knows whether the project has a newer file.
pub fn collect_all(opts: &Arc<Opts>) -> Collected {
    let (tx, rx) = channel();
    start_scan(opts.clone(), tx);
    let mut found: BTreeMap<usize, (Hit, u64)> = BTreeMap::new(); // and signature
    let mut took = Duration::ZERO;
    let mut index = "off";
    for ev in rx {
        match ev {
            Event::Index(i) => index = i,
            Event::Found(id, path, sig) => {
                let hit = Hit {
                    risk: risk_reason(&path, Subject::Folder),
                    path,
                    bytes: 0,
                    mtime: None,
                    tree: None,
                };
                found.insert(id, (hit, sig));
            }
            Event::Worktree(id, w) => {
                let hit = Hit {
                    risk: risk_reason(&w.path, Subject::Worktree),
                    path: w.path,
                    bytes: 0,
                    mtime: w.mtime,
                    tree: Some(Tree {
                        branch: w.branch,
                        unsaved: None,
                    }),
                };
                found.insert(id, (hit, 0));
            }
            Event::Known(id, _, _, bytes, mtime) => {
                if let Some((h, _)) = found.get_mut(&id) {
                    (h.bytes, h.mtime) = (bytes, mtime);
                }
            }
            Event::Checked(id, Work::Unsaved(what)) => {
                if let Some(t) = found.get_mut(&id).and_then(|f| f.0.tree.as_mut()) {
                    t.unsaved = Some(what);
                }
            }
            Event::ScanDone(d) => {
                took = d;
                break;
            }
            _ => {}
        }
    }
    if !opts.no_size && !opts.no_cache {
        let measured = found
            .values()
            .map(|(h, sig)| (h.path.clone(), *sig, h.bytes));
        cache::save(&opts.root, &measured.collect::<Vec<_>>());
    }
    let seen = found.len();
    let mut hits: Vec<Hit> = found.into_values().map(|f| f.0).collect();
    let unsaved = |h: &&Hit| h.tree.as_ref().is_some_and(|t| t.unsaved.is_some());
    let unsaved = hits.iter().filter(unsaved).map(|h| h.path.clone());
    let unsaved = unsaved.collect();
    hits.retain(|h| passes(opts, h.bytes, h.mtime) && (opts.include_sensitive || !h.risky()));
    match opts.sort {
        Sort::Size => hits.sort_by_key(|h| std::cmp::Reverse(h.bytes)),
        Sort::Path => hits.sort_by(|a, b| a.path.cmp(&b.path)),
        Sort::Age => hits.sort_by_key(|h| h.mtime.unwrap_or(0)),
        Sort::None => {}
    }
    if let Some(n) = opts.limit {
        hits.truncate(n);
    }
    if opts.format == Format::Ndjson {
        let mut out = io::BufWriter::new(io::stdout().lock());
        for h in &hits {
            let _ = match opts.npkill_format {
                true => writeln!(
                    out,
                    "{{\"version\":1,\"result\":{}}}",
                    npkill_result(h, None)
                ),
                false => writeln!(out, "{{\"event\":\"result\",{}", &h.json()[1..]),
            };
        }
    }
    Collected {
        hits,
        unsaved,
        took,
        seen,
        index,
    }
}
