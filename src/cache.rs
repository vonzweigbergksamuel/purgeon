//! Sizes of unchanged node_modules folders are remembered between runs.
//!
//! The signature is the mtime of the folder plus the mtime of the lockfile the
//! package manager writes *inside* node_modules on every install (npm, pnpm, yarn).
//! Folders without such a lockfile are never cached.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const LOCKS: [&str; 4] = [
    ".package-lock.json",
    ".modules.yaml",
    ".yarn-state.yml",
    ".yarn-integrity",
];

pub fn dir() -> Option<PathBuf> {
    file().and_then(|f| f.parent().map(Path::to_path_buf))
}

fn file() -> Option<PathBuf> {
    // The XDG spec: an empty or relative value counts as not set. The trash lives here
    // too, so it must never depend on the current directory.
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|h| h.join(".cache")))?;
    Some(base.join("purgeon").join("sizes.tsv"))
}

fn mix(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x100_0000_01b3)
}

const INNER_DIRS: [&str; 5] = [".bin", ".vite", ".vite-temp", ".cache", ".vitest-cache"];

const PROJECT_LOCKS: [&str; 6] = [
    "bun.lock",
    "bun.lockb",
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "npm-shrinkwrap.json",
];

fn stamp(h: u64, m: &fs::Metadata) -> u64 {
    mix(
        mix(h, (m.mtime() as u64) << 32 ^ m.mtime_nsec() as u64),
        m.size(),
    )
}

/// 0 = "don't cache". Only node_modules-style folders with a lockfile somewhere get a signature.
pub fn signature(dir: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(dir) else {
        return 0;
    };
    let mut h = stamp(0xcbf2_9ce4_8422_2325, &m);
    let mut any_lock = false;
    for (i, name) in LOCKS.iter().chain(INNER_DIRS.iter()).enumerate() {
        if let Ok(lm) = fs::symlink_metadata(dir.join(name)) {
            any_lock |= i < LOCKS.len();
            h = stamp(mix(h, i as u64 + 1), &lm);
        }
    }
    // Workspace packages / bun projects: use the nearest project lockfile up the tree.
    let mut p = dir.parent();
    for _ in 0..6 {
        let Some(d) = p else { break };
        let mut found = false;
        for (i, l) in PROJECT_LOCKS.iter().enumerate() {
            if let Ok(lm) = fs::symlink_metadata(d.join(l)) {
                found = true;
                h = stamp(mix(h, 100 + i as u64), &lm);
            }
        }
        if found {
            any_lock = true;
            break;
        }
        p = d.parent();
    }
    if any_lock {
        h.max(1)
    } else {
        0
    }
}

pub fn load() -> HashMap<PathBuf, (u64, u64)> {
    let mut m = HashMap::new();
    let Some(f) = file() else { return m };
    let Ok(text) = fs::read_to_string(f) else {
        return m;
    };
    for line in text.lines() {
        let mut it = line.splitn(3, '\t');
        if let (Some(sig), Some(bytes), Some(path)) = (it.next(), it.next(), it.next()) {
            if let (Ok(sig), Ok(bytes)) = (sig.parse(), bytes.parse()) {
                m.insert(PathBuf::from(path), (sig, bytes));
            }
        }
    }
    m
}

/// Replace everything we knew below `root` with what this run measured.
pub fn save(root: &Path, measured: &[(PathBuf, u64, u64)]) {
    let Some(f) = file() else { return };
    let mut all = load();
    all.retain(|p, _| !p.starts_with(root));
    for (p, sig, bytes) in measured {
        if *sig != 0 {
            all.insert(p.clone(), (*sig, *bytes));
        }
    }
    let mut out = String::with_capacity(all.len() * 100);
    for (p, (sig, bytes)) in &all {
        let ps = p.to_string_lossy();
        if !ps.contains('\n') && !ps.contains('\t') {
            out.push_str(&format!("{sig}\t{bytes}\t{ps}\n"));
        }
    }
    if let Some(dir) = f.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = f.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&tmp, out).is_ok() {
        let _ = fs::rename(&tmp, &f);
    }
}
