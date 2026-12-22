//! The modes without a TUI: `scan`, `delete` and `delete-all`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, io};

use crate::cache;
use crate::delete::{
    check_deletable, delete_paths, leave_on_signals, Grounds, NotDeletable, Request, LEAVE,
};
use crate::event::Event;
use crate::options::{die, target_names, Format, Opts, World};
use crate::os::is_tty;
use crate::project::now_secs;
use crate::risk::{is_risky, risk_reason, Subject};
use crate::scan::{collect_all, total, Collected, Hit, Tree};
use crate::text::{human, json_str};
use crate::walk::{is_checkout, start_search, Start};
use crate::worktree;

/// One result in npkill 1.0's JSON shape (cli/services/json-output.service.js).
pub fn npkill_result(h: &Hit, deletion: Option<&Result<(), String>>) -> String {
    let unsaved = h.tree.as_ref().and_then(|t| t.unsaved.as_ref());
    let risk = h.risk.map(str::to_string);
    let risk = match risk.or(unsaved.map(|u| format!("Unsaved work: {u}"))) {
        Some(r) => format!("{{\"isSensitive\":true,\"reason\":{}}}", json_str(&r)),
        None => "{\"isSensitive\":false}".to_string(),
    };
    let del = match deletion {
        None => String::new(),
        Some(Ok(())) => ",\"deletion\":{\"success\":true}".to_string(),
        Some(Err(e)) => format!(
            ",\"deletion\":{{\"success\":false,\"error\":{}}}",
            json_str(e)
        ),
    };
    format!(
        "{{\"path\":{},\"size\":{},\"projectModificationTime\":{},\"riskAnalysis\":{risk}{del}}}",
        json_str(&h.path.to_string_lossy()),
        h.bytes,
        h.mtime
            .map(|m| (m * 1000).to_string())
            .unwrap_or("null".into())
    )
}

fn npkill_document(results: &[String], took: Duration) -> String {
    format!(
        "{{\"version\":1,\"results\":[{}],\"meta\":{{\"resultsCount\":{},\"runDuration\":{}}}}}",
        results.join(","),
        results.len(),
        took.as_millis()
    )
}

pub fn run_scan(opts: &Arc<Opts>) -> i32 {
    let Collected {
        hits,
        took,
        seen,
        index,
        ..
    } = collect_all(opts);
    if opts.npkill_format && opts.format != Format::Text {
        let rs: Vec<String> = hits.iter().map(|h| npkill_result(h, None)).collect();
        if opts.format == Format::Json {
            println!("{}", npkill_document(&rs, took));
        }
        return 0;
    }
    let total = total(&hits);
    let mut out = io::BufWriter::new(io::stdout().lock());
    match opts.format {
        Format::Json => {
            let _ = write!(out, "{{\"root\":{},\"target\":{},\"count\":{},\"total_bytes\":{},\"total\":{},\"scanned_matches\":{},\"elapsed_ms\":{},\"index\":{},\"results\":[",
                json_str(&opts.root.to_string_lossy()), json_str(&target_names(opts)),
                hits.len(), total, json_str(&human(total)), seen, took.as_millis(), json_str(index));
            for (i, h) in hits.iter().enumerate() {
                let _ = write!(out, "{}{}", if i > 0 { "," } else { "" }, h.json());
            }
            let _ = writeln!(out, "]}}");
        }
        Format::Ndjson => {
            let _ = writeln!(
                out,
                "{{\"event\":\"done\",\"count\":{},\"total_bytes\":{},\"elapsed_ms\":{},\"index\":{}}}",
                hits.len(),
                total,
                took.as_millis(),
                json_str(index)
            );
        }
        Format::Text => {
            for h in &hits {
                let age = h
                    .mtime
                    .map(|m| format!("{:>5}d", now_secs().saturating_sub(m) / 86400))
                    .unwrap_or("     ?".into());
                let _ = writeln!(
                    out,
                    "{:>10}  {}  {}{}{}",
                    human(h.bytes),
                    age,
                    h.path.display(),
                    if h.risky() { "  ⚠" } else { "" },
                    h.tree.as_ref().map(about_tree).unwrap_or_default()
                );
            }
            let _ = out.flush();
            eprintln!(
                "{} folders, {} total, searched in {:.0?}{}",
                hits.len(),
                human(total),
                took,
                if index == "incremental" {
                    " (change journal)"
                } else {
                    ""
                }
            );
        }
    }
    0
}

fn about_tree(t: &Tree) -> String {
    let branch = t.branch.as_deref().unwrap_or("no branch");
    match &t.unsaved {
        None => format!("  (worktree, {branch})"),
        Some(what) => format!("  (worktree, {branch}, unsaved work: {what})"),
    }
}

/// `delete -p worktrees`: the worktree at `p`, or why it stays. None = it is not one.
fn worktree_at(opts: &Opts, p: &Path) -> Option<Result<Tree, String>> {
    let w = worktree::at(p)?;
    if !opts.worktrees {
        // Without the check for unsaved work, only --force will do.
        let why = "is a git worktree (use -p worktrees, which checks it for unsaved work)";
        return (!opts.force).then(|| Err(why.into()));
    }
    if !opts.force && risk_reason(p, Subject::Worktree).is_some() {
        return Some(Err("risky location (use --force)".into()));
    }
    let unsaved = worktree::unsaved(&w);
    Some(match unsaved {
        Some(what) if !opts.force => Err(format!("unsaved work: {what} (use --force to lose it)")),
        unsaved => Ok(Tree {
            branch: w.branch,
            unsaved,
        }),
    })
}

/// Why a path must not be deleted (None = fine).
fn refuse_reason(opts: &Arc<Opts>, p: &Path) -> Option<String> {
    let request = Request {
        path: p.to_path_buf(),
        grounds: grounds(opts.force),
    };
    match check_deletable(opts, &request) {
        Err(NotDeletable::NotTarget) if opts.worktrees && is_checkout(p) => {
            Some("is a git checkout, but not a worktree that can be deleted: it is the main one, or locked".into())
        }
        Err(NotDeletable::NotTarget) => Some(format!(
            "not one of the targets {} (use --force or -t)",
            target_names(opts)
        )),
        Err(e @ (NotDeletable::RulesFail(_) | NotDeletable::Checkout)) => {
            Some(format!("{e} (use --force)"))
        }
        Err(e) => Some(e.to_string()),
        Ok(_) if !opts.force && is_risky(p) => Some("risky location (use --force)".into()),
        Ok(_) => None,
    }
}

pub fn grounds(any_dir: bool) -> Grounds {
    match any_dir {
        true => Grounds::AnyDir,
        false => Grounds::Target,
    }
}

/// Measure sizes of `paths` in parallel.
fn measure(opts: &Arc<Opts>, paths: &[PathBuf]) -> Vec<u64> {
    let (tx, rx) = channel();
    start_search(opts.clone(), tx, Start::Measure(paths.to_vec()));
    let mut sizes = vec![0u64; paths.len()];
    for ev in rx {
        match ev {
            Event::Sized(id, b) => sizes[id] = b,
            Event::ScanDone(_) => break,
            _ => {}
        }
    }
    sizes
}

/// Folders in a worktree go before it, and each counts only what is left when its turn comes.
fn inner_first(mut hits: Vec<Hit>) -> Vec<Hit> {
    if hits.iter().all(|h| h.tree.is_none()) {
        return hits; // build folders are never inside each other
    }
    let sizes: HashMap<PathBuf, u64> = hits.iter().map(|h| (h.path.clone(), h.bytes)).collect();
    let mut inside: HashMap<&Path, u64> = HashMap::new();
    for (p, bytes) in &sizes {
        let mut up = p.ancestors().skip(1);
        if let Some(outer) = up.find(|a| sizes.contains_key(*a)) {
            *inside.entry(outer).or_default() += bytes;
        }
    }
    for h in &mut hits {
        let less = inside.get(h.path.as_path()).copied().unwrap_or(0);
        h.bytes = h.bytes.saturating_sub(less);
    }
    hits.sort_by_key(|h| std::cmp::Reverse(h.path.components().count()));
    hits
}

/// Delete `candidates` (already filtered/validated) and report. Returns exit code.
fn delete_and_report(
    opts: &Arc<Opts>,
    candidates: Vec<Hit>,
    refused: Vec<(PathBuf, String)>,
    any_dir: bool,
) -> i32 {
    let mut deleted: Vec<&Hit> = Vec::new(); // gone from the project
    let mut failed: Vec<(&Hit, String)> = Vec::new();
    let mut pending: u64 = 0; // bytes the background process still has to free
    let mut background = false;
    let mut freed: u64 = 0;
    let candidates = inner_first(candidates);
    let would: u64 = candidates.iter().map(|h| h.bytes).sum();
    let t0 = Instant::now();
    let dry_run = opts.world != World::Disk;
    if !dry_run {
        leave_on_signals();
        let request = |h: &Hit| Request {
            path: h.path.clone(),
            grounds: match &h.tree {
                Some(t) => Grounds::Worktree {
                    agreed: t.unsaved.clone(),
                },
                None => grounds(any_dir),
            },
        };
        let requests: Vec<Request> = candidates.iter().map(request).collect();
        let mut each: Vec<u64> = vec![0; candidates.len()];
        let progress = is_tty(2);
        let mut drawn = Instant::now();
        delete_paths(opts, &requests, true, &mut |ev| match ev {
            Event::Freed(i, b) => {
                freed += b;
                each[i] += b;
                if progress && drawn.elapsed() >= Duration::from_millis(100) {
                    drawn = Instant::now();
                    let of = if would > 0 {
                        format!(" of {}", human(would.max(freed)))
                    } else {
                        String::new()
                    };
                    eprint!(
                        "\r\x1b[2K{}{of} freed · {:.1} s · Ctrl-C: finish in the background",
                        human(freed),
                        t0.elapsed().as_secs_f64()
                    );
                }
            }
            Event::Deleted(i, Ok(())) => deleted.push(&candidates[i]),
            Event::Deleted(i, Err(e)) => failed.push((&candidates[i], e)),
            Event::Pending(i) => {
                background = true;
                pending += candidates[i].bytes.saturating_sub(each[i]);
                deleted.push(&candidates[i]);
            }
            _ => {}
        });
        if progress {
            eprint!("\r\x1b[2K");
        }
    }
    let code = if LEAVE.load(SeqCst) {
        130
    } else if refused.is_empty() && failed.is_empty() {
        0
    } else {
        1
    };
    if opts.npkill_format && opts.format != Format::Text {
        let rs: Vec<String> = candidates
            .iter()
            .map(|h| {
                let r = match failed.iter().find(|(f, _)| f.path == h.path) {
                    Some((_, e)) => Err(e.clone()),
                    None => Ok(()),
                };
                npkill_result(h, Some(&r))
            })
            .chain(refused.iter().map(|(p, why)| {
                let h = Hit {
                    risk: risk_reason(p, Subject::Folder),
                    path: p.clone(),
                    bytes: 0,
                    mtime: None,
                    tree: None,
                };
                npkill_result(&h, Some(&Err(why.clone())))
            }))
            .collect();
        println!("{}", npkill_document(&rs, t0.elapsed()));
        return code;
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    if opts.format == Format::Text {
        for h in &candidates {
            let state = if dry_run {
                "would delete"
            } else if deleted.iter().any(|d| d.path == h.path) {
                "deleted"
            } else {
                "FAILED"
            };
            let _ = writeln!(
                out,
                "{:>10}  {:<12}  {}",
                human(h.bytes),
                state,
                h.path.display()
            );
        }
        for (p, why) in &refused {
            let _ = writeln!(
                out,
                "{:>10}  {:<12}  {}  ({why})",
                "-",
                "refused",
                p.display()
            );
        }
        for (_, e) in &failed {
            let _ = writeln!(out, "error: {e}");
        }
        let _ = out.flush();
        if dry_run {
            eprintln!(
                "dry run: {} folders, {} would be freed",
                candidates.len(),
                human(would)
            );
        } else {
            eprintln!(
                "deleted {} folders, freed {} in {:.0?}{}",
                deleted.len(),
                human(freed),
                t0.elapsed(),
                match (background, pending) {
                    (false, _) => String::new(),
                    (true, 0) => "; the rest is being freed in the background".into(),
                    (true, b) => format!("; {} is still being freed in the background", human(b)),
                }
            );
        }
    } else {
        let list = |v: Vec<String>| v.join(",");
        let _ = writeln!(out,
            "{{\"dry_run\":{},\"background\":{},\"freed_bytes\":{},\"freed\":{},\"pending_bytes\":{},\"would_free_bytes\":{},\"elapsed_ms\":{},\"deleted\":[{}],\"would_delete\":[{}],\"refused\":[{}],\"failed\":[{}]}}",
            dry_run, background, freed, json_str(&human(freed)), pending, would, t0.elapsed().as_millis(),
            list(deleted.iter().map(|h| h.json()).collect()),
            list(if dry_run { candidates.iter().map(|h| h.json()).collect() } else { vec![] }),
            list(refused.iter().map(|(p, r)| format!("{{\"path\":{},\"reason\":{}}}", json_str(&p.to_string_lossy()), json_str(r))).collect()),
            list(failed.iter().map(|(h, e)| format!("{{\"path\":{},\"error\":{}}}", json_str(&h.path.to_string_lossy()), json_str(e))).collect()));
    }
    code
}

pub fn run_delete(opts: &Arc<Opts>) -> i32 {
    let mut ok: Vec<PathBuf> = Vec::new();
    let mut trees: HashMap<PathBuf, Tree> = HashMap::new();
    let mut refused: Vec<(PathBuf, String)> = Vec::new();
    for p in &opts.paths {
        let abs = if p.is_absolute() {
            p.clone()
        } else {
            std::env::current_dir()
                .map(|c| c.join(p))
                .unwrap_or(p.clone())
        };
        // Canonicalize the parent only, so a symlinked final component is still detected.
        let abs = match (
            abs.parent().and_then(|d| fs::canonicalize(d).ok()),
            abs.file_name(),
        ) {
            (Some(d), Some(n)) => d.join(n),
            _ => abs,
        };
        let refuse = match worktree_at(opts, &abs) {
            Some(Err(why)) => Some(why),
            Some(Ok(tree)) => {
                trees.insert(abs.clone(), tree);
                None
            }
            None => refuse_reason(opts, &abs),
        };
        match refuse {
            None if !ok.contains(&abs) => ok.push(abs),
            None => {}
            Some(r) => refused.push((abs, r)),
        }
    }
    // Sizes: from the size cache when the folder is unchanged, else measured.
    let mut sizes: Vec<u64> = vec![0; ok.len()];
    let mut todo: Vec<usize> = Vec::new();
    for (i, p) in ok.iter().enumerate() {
        let sig = if opts.no_cache {
            0
        } else {
            cache::signature(p)
        };
        match opts.cache.get(p).filter(|(s, _)| *s == sig && sig != 0) {
            Some((_, b)) => sizes[i] = *b,
            None => todo.push(i),
        }
    }
    let want: Vec<PathBuf> = todo.iter().map(|&i| ok[i].clone()).collect();
    for (i, b) in todo.into_iter().zip(measure(opts, &want)) {
        sizes[i] = b;
    }
    let hits = ok
        .into_iter()
        .zip(sizes)
        .map(|(path, bytes)| {
            let tree = trees.remove(&path);
            let what = match tree {
                Some(_) => Subject::Worktree,
                None => Subject::Folder,
            };
            Hit {
                mtime: None, // the project is not searched for that
                risk: risk_reason(&path, what),
                path,
                bytes,
                tree,
            }
        })
        .collect();
    delete_and_report(opts, hits, refused, opts.force)
}

pub fn run_delete_all(opts: &Arc<Opts>) -> i32 {
    if !opts.yes && opts.world == World::Disk {
        die("delete-all needs -y (or --dry-run to preview)");
    }
    let Collected { hits, unsaved, .. } = collect_all(opts);
    let mut refused: Vec<(PathBuf, String)> = Vec::new();
    let mut safe: Vec<Hit> = Vec::new();
    for h in hits {
        let lost = h.tree.as_ref().and_then(|t| t.unsaved.as_ref());
        let why = if h.risky() && !opts.force {
            "risky location (use --force)".to_string()
        } else if let Some(lost) = lost {
            // One --force for everything is no agreement to lose the work in each.
            format!("unsaved work: {lost} (only `delete` with --force and its path deletes it)")
        } else if let Some(w) = unsaved.iter().find(|w| w.starts_with(&h.path)) {
            format!("holds a worktree with unsaved work: {}", w.display())
        } else {
            safe.push(h);
            continue;
        };
        refused.push((h.path, why));
    }
    delete_and_report(opts, safe, refused, false)
}
