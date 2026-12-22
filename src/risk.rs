//! Folders that apps may need.

use std::path::Path;

use crate::options::Opts;

/// Folders whose node_modules would be hidden as sensitive anyway: don't even walk them.
pub fn sensitive_dir(o: &Opts, parent: &Path, name: &[u8]) -> bool {
    name.ends_with(b".app")
        || (name == b"Library" && o.home_library.as_deref() == Some(&parent.join("Library")))
}

pub fn is_risky(p: &Path) -> bool {
    risk_reason(p, Subject::Folder).is_some()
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
/// plus three extra purgeon rules marked (purgeon).
pub fn risk_reason(p: &Path, what: Subject) -> Option<&'static str> {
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
