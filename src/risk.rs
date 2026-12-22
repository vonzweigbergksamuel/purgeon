//! Folders that apps may need.

use std::fs;
use std::path::{Path, PathBuf};

use crate::options::Opts;
use crate::targets::is_pnpm_store;
use crate::walk::{classify, Class};

/// Folders whose node_modules would be hidden as sensitive anyway: don't even walk them.
pub fn sensitive_dir(o: &Opts, parent: &Path, name: &[u8]) -> bool {
    name.ends_with(b".app")
        || (name == b"Library" && o.home_library.as_deref() == Some(&parent.join("Library")))
}

pub fn is_risky(p: &Path) -> bool {
    risk_reason(p, Subject::Folder).is_some()
}

/// Where pnpm keeps its store below the home folder. Those places are off limits for all
/// else, but a store that nothing links into is only downloads.
const PNPM_STORES: [&str; 3] = [LIBRARY_STORE, ".local/share/pnpm/store", ".pnpm-store"];
const LIBRARY_STORE: &str = "Library/pnpm/store";

fn is_home_store(p: &Path) -> bool {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    let rel = home.as_ref().and_then(|h| p.strip_prefix(h).ok());
    rel.is_some_and(|r| PNPM_STORES.iter().any(|s| r == Path::new(s))) && is_pnpm_store(p)
}

/// The pnpm store in ~/Library, when a scan should report it. ~/Library itself is not walked.
pub fn library_store(o: &Opts) -> Option<PathBuf> {
    let lib = o.home_library.as_ref()?;
    let store = lib.parent()?.join(LIBRARY_STORE);
    let wanted = !o.include_sensitive // then the walk gets there itself
        && lib.starts_with(&o.root)
        && *lib != o.root
        && !["Library", "pnpm"]
            .iter()
            .any(|n| o.excludes.iter().any(|e| e == n.as_bytes()));
    let found = |s: &PathBuf| classify(o, s.parent().unwrap_or(s), b"store") == Class::Found;
    let real = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    Some(store).filter(|s| {
        wanted
            && real(lib)
            && s.parent().is_some_and(real)
            && real(s)
            && is_pnpm_store(s)
            && found(s)
    })
}

/// What a path is judged as.
#[derive(Clone, Copy, PartialEq)]
pub enum Subject {
    /// a build folder
    Folder,
    /// Agents keep worktrees in hidden folders of the home folder. Those are only a risk for
    /// folders nobody can check, and a worktree is checked with git. All other rules hold.
    Worktree,
}

/// npkill 1.0's sensitivity rules (core/services/files/files.service.js:75-178),
/// plus three extra purgeon rules marked (purgeon) and one exception (`PNPM_STORES`).
pub fn risk_reason(p: &Path, what: Subject) -> Option<&'static str> {
    if what == Subject::Folder && is_home_store(p) {
        return None;
    }
    let s = p.to_string_lossy().to_lowercase().replace('\\', "/");
    let home = std::env::var("HOME")
        .ok()
        .map(|h| h.to_lowercase().trim_end_matches('/').to_string());
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        if let Some(rel) = s.strip_prefix(&format!("{home}/")) {
            let under = |d: &str| rel == d || rel.starts_with(&format!("{d}/"));
            if under(".config") {
                return Some("Contains user configuration data (~/.config)");
            }
            if under(".local/share") {
                return Some("User data folder (~/.local/share)");
            }
            if under("library") {
                return Some("macOS user library (~/Library)");
            }
            if under(".cache") {
                return Some("System-wide cache directory (~/.cache)");
            }
            if under(".npm") || under(".pnpm") {
                return None;
            }
            if rel.starts_with('.') && what == Subject::Folder {
                return Some("Contains unsafe hidden folder");
            }
        }
    }
    let app = s
        .find("/applications/")
        .map(|i| &s[i + 14..])
        .and_then(|r| r.split('/').next())
        .is_some_and(|seg| seg.ends_with(".app"))
        && s.contains(".app/");
    if app {
        return Some("Inside macOS .app package");
    }
    if s.starts_with("//")
        && s.split('/')
            .any(|seg| seg.starts_with('.') && seg.len() > 1)
    {
        return Some("Hidden path in network share");
    }
    if s.contains("/appdata/roaming") {
        return Some("Inside Windows AppData Roaming folder");
    }
    if s.contains("/appdata/local")
        && !(s.contains("/.cache") || s.contains("/.npm") || s.contains("/.pnpm"))
    {
        return Some("Inside Windows AppData Local folder");
    }
    if s.contains("program files/") || s.contains("program files (x86)/") {
        return Some("Inside Program Files folder");
    }
    if s.contains(".app/") {
        return Some("Inside an .app bundle (purgeon)");
    }
    if s.contains("/extensions/") {
        return Some("Editor extension folder (purgeon)");
    }
    if s.contains("/lib/node_modules") {
        return Some("Global npm packages (purgeon)");
    }
    None
}
