//! A whole scan: the walker together with the change journal, project ages and filters.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use crate::batch::npkill_result;
use crate::event::Event;
use crate::options::{Format, Opts, Sort};
use crate::project::{now_secs, project_mtime, Ages};
use crate::risk::is_risky;
use crate::text::{human, json_str};
use crate::walk::{start_search, Start};
use crate::{cache, index, worktree};

/// Search `opts.root` for TARGET folders. Uses the change journal when an index from an
/// earlier run is valid (macOS), and writes a fresh index when the search is done.
/// Sends `Index` first, then `Found` + `Known` per folder (never `Sized`), then `ScanDone`.
/// With `Opts::recent`, `Known` comes again for a project that turns out to be younger.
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
        let (start, walked) = match plan {
            Some((mut p, walked)) => {
                repos.append(&mut p.repos);
                (Start::Incremental(p), walked)
            }
            None => (Start::Scan(opts.root.clone()), now_secs()),
        };
        let mut next_id = 0;
        start_search(opts.clone(), itx, start);
        let mut pending: HashMap<usize, (PathBuf, u64)> = HashMap::new();
        let mut done: Vec<(PathBuf, u64, u64, Option<u64>)> = Vec::new();
        let mut ids: Vec<usize> = Vec::new(); // of `done`
        let mut changed: BTreeMap<PathBuf, u64> = BTreeMap::new();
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
                    let mut ages = Ages::new(changed);
                    if opts.recent.is_some() {
                        for (id, (p, sig, bytes, m)) in ids.into_iter().zip(done) {
                            let real = p.parent().map_or(m, |dir| ages.of(dir, m));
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
    pub mtime: Option<u64>,
    pub risky: bool,
}

impl Hit {
    pub fn json(&self) -> String {
        let age = self
            .mtime
            .map(|m| (now_secs().saturating_sub(m) / 86400).to_string())
            .unwrap_or("null".into());
        format!("{{\"path\":{},\"target\":{},\"bytes\":{},\"size\":{},\"risky\":{},\"project_mtime\":{},\"age_days\":{}}}",
            json_str(&self.path.to_string_lossy()), json_str(&self.path.file_name().unwrap_or_default().to_string_lossy()),
            self.bytes, json_str(&human(self.bytes)), self.risky,
            self.mtime.map(|m| m.to_string()).unwrap_or("null".into()), age)
    }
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

/// Run a search to completion and return every hit that passes the filters, sorted and limited.
/// With `--ndjson`, also streams each hit to stdout as soon as its size is known.
pub struct Collected {
    pub hits: Vec<Hit>,
    pub took: Duration,
    pub seen: usize,
    pub index: &'static str,
}

pub fn collect_all(opts: &Arc<Opts>) -> Collected {
    let (tx, rx) = channel();
    start_scan(opts.clone(), tx);
    let mut measured: Vec<(PathBuf, u64, u64)> = Vec::new();
    let mut hits: Vec<Hit> = Vec::new();
    let mut took = Duration::ZERO;
    let mut seen = 0usize;
    let mut index = "off";
    let stream = opts.format == Format::Ndjson;
    let mut out = io::stdout().lock();
    for ev in rx {
        match ev {
            Event::Index(i) => index = i,
            Event::Found(..) => seen += 1,
            Event::Known(_, path, sig, bytes, mtime) => {
                measured.push((path.clone(), sig, bytes));
                let h = Hit {
                    mtime,
                    risky: is_risky(&path),
                    path,
                    bytes,
                };
                if passes(opts, h.bytes, h.mtime) && (opts.include_sensitive || !h.risky) {
                    if stream && opts.npkill_format {
                        let _ = writeln!(
                            out,
                            "{{\"version\":1,\"result\":{}}}",
                            npkill_result(&h, None)
                        );
                        let _ = out.flush();
                    } else if stream {
                        let _ = writeln!(out, "{{\"event\":\"result\",{}", &h.json()[1..]);
                        let _ = out.flush();
                    }
                    hits.push(h);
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
        cache::save(&opts.root, &measured);
    }
    match opts.sort {
        Sort::Size => hits.sort_by_key(|h| std::cmp::Reverse(h.bytes)),
        Sort::Path => hits.sort_by(|a, b| a.path.cmp(&b.path)),
        Sort::Age => hits.sort_by_key(|h| h.mtime.unwrap_or(0)),
        Sort::None => {}
    }
    if let Some(n) = opts.limit {
        hits.truncate(n);
    }
    Collected {
        hits,
        took,
        seen,
        index,
    }
}
