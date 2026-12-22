//! Step 3: the list of folders.

use std::path::Path;

use crate::delete::{Grounds, Request};
use crate::options::{target_names, Sort, World};
use crate::project::now_secs;
use crate::term::{bar, trunc_left, trunc_right, width, BarColor};
use crate::text::{display_path, human};
use crate::tui::screen::{CHECKLIST_KEYS, KEYS, MANUAL_KEYS};
use crate::tui::{Prompt, Status, Tui};

/// The columns of the list that fit; a width of 0 leaves the column out.
pub(super) struct Columns {
    bar: usize,
    age: bool,
    folder: usize,
    /// the size a full bar stands for
    biggest: u64,
}

pub(super) fn name_of(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub(super) fn age_text(mtime: u64) -> String {
    let count = |n: u64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    match now_secs().saturating_sub(mtime) / 86400 {
        0 => "today".into(),
        d @ 1..=59 => count(d, "day"),
        d @ 60..=729 => count(d / 30, "month"),
        d => count(d / 365, "year"),
    }
}

impl Tui {
    pub(super) fn columns(&self, cols: usize) -> Columns {
        let name_w = |&i: &usize| width(self.items[i].kind.name());
        Columns {
            bar: match cols {
                _ if self.opts.no_size => 0,
                0..=71 => 0,
                72..=99 => 6,
                100..=129 => 10,
                _ => 16,
            },
            age: cols >= 44,
            folder: match cols {
                0..=59 => 0,
                _ => self
                    .order
                    .iter()
                    .map(name_w)
                    .max()
                    .unwrap_or(0)
                    .clamp(6, 18),
            },
            biggest: self
                .order
                .iter()
                .filter_map(|&i| self.items[i].bytes)
                .max()
                .unwrap_or(0),
        }
    }

    pub(super) fn heading(&self, c: &Columns, cols: usize) -> String {
        let on = |s: Sort| if self.sort == s { "1" } else { "2" };
        let mark = |s: Sort, up: &'static str| if self.sort == s { up } else { "" };
        let mut l = self.line(cols);
        l.put(
            on(Sort::Size),
            &format!("    {:>9}", format!("{}SIZE", mark(Sort::Size, "▼ "))),
        );
        if c.bar > 0 {
            l.put("", &" ".repeat(c.bar + 2));
        }
        if c.age {
            let age = format!("AGE{}", mark(Sort::Age, " ▼"));
            l.put(on(Sort::Age), &format!("  {age:<9}"));
        }
        if c.folder > 0 {
            l.put("2", &format!("  {:<w$}", "FOLDER", w = c.folder));
        }
        l.put(
            on(Sort::Path),
            &format!("  PROJECT{}", mark(Sort::Path, " ▲")),
        );
        l.text
    }

    fn row(&self, id: usize, cursor: bool, c: &Columns, cols: usize) -> String {
        let it = &self.items[id];
        let mut l = self.line(cols);
        if cursor {
            l.under_cursor();
        }
        let gone = it.gone();
        let (mark_sgr, mark) = match &it.status {
            Status::Idle if matches!(self.prompt, Prompt::Confirm(_)) => ("1;31", "●"),
            Status::Idle if it.selected => ("1;36", "●"),
            Status::Idle => ("2", "○"),
            Status::Deleting => ("33", self.spinner()),
            Status::Deleted | Status::Pending | Status::GoneAlong => ("32", "✓"),
            Status::Failed(_) => ("1;31", "✗"),
        };
        l.put("", if cursor { "▸ " } else { "  " })
            .put(mark_sgr, mark);

        let size = match it.bytes {
            _ if self.opts.no_size => "-".into(),
            Some(b) => human(b),
            None => "…".into(),
        };
        let size_sgr = match it.bytes {
            _ if gone => "2",
            Some(b) if b >= 1 << 30 => "1",
            Some(b) if b >= 10 << 20 => "",
            _ => "2",
        };
        l.put(size_sgr, &format!(" {size:>9}"));

        if c.bar > 0 {
            l.put("", "  ");
            let bytes = it.bytes.unwrap_or(0);
            if it.status == Status::Deleting {
                let (full, rest) = bar(it.freed, bytes, c.bar);
                l.put_bar(BarColor::Freed, &full)
                    .put("2", &"░".repeat(rest));
            } else {
                let show = if gone { 0 } else { bytes };
                let (full, rest) = bar(show, c.biggest, c.bar);
                l.put_bar(BarColor::Size, &full).put("", &" ".repeat(rest));
            }
        }
        if c.age {
            let (sgr, text) = match &it.status {
                Status::Idle => ("", it.mtime.map(age_text).unwrap_or_default()),
                Status::Deleting => ("33", "deleting".into()),
                Status::Pending => ("32", "removed".into()),
                Status::Deleted | Status::GoneAlong => ("32", "deleted".into()),
                Status::Failed(_) => ("1;31", "failed".into()),
            };
            l.put(sgr, &format!("  {text:<9}"));
        }
        let name = it.kind.name();
        if c.folder > 0 {
            let short = trunc_right(name, c.folder);
            let pad = " ".repeat(c.folder - width(&short));
            l.put(if gone { "2" } else { "" }, &format!("  {short}{pad}"));
        }
        l.put("", "  ");
        if it.risk.is_some() || (!gone && self.unsaved(id).is_some()) {
            l.put("1;33", "⚠ ");
        }
        // The project's own name carries the row; the folders above it step back.
        let whole = c.folder == 0 || it.tree.is_some();
        let project = match it.path.parent() {
            Some(p) if !whole => display_path(&self.opts.root, p),
            _ => display_path(&self.opts.root, &it.path),
        };
        let project = trunc_left(&project, l.room());
        let own = match whole && it.tree.is_none() {
            true => project.trim_end_matches(name).trim_end_matches('/'),
            false => &project,
        };
        let split = own.rfind('/').map_or(0, |i| i + 1);
        let (above, own_name) = project.split_at(split);
        l.put("2", above).put(
            match (gone, it.selected) {
                (true, _) => "2",
                (_, true) => "1;36",
                _ => "1",
            },
            own_name,
        );
        l.put("", &" ".repeat(l.room()));
        l.text
    }

    /// The middle of the screen: the folders, or what a prompt puts in their place.
    pub(super) fn list(&mut self, h: usize, cols: usize) -> Vec<String> {
        let c = self.columns(cols);
        let text = |sgr: &str, s: &str| {
            let mut l = self.line(cols);
            l.put(sgr, s);
            l.text
        };
        if let Prompt::Help = self.prompt {
            let first = match self.only {
                Some(_) => CHECKLIST_KEYS,
                None => MANUAL_KEYS,
            };
            return first
                .iter()
                .chain(KEYS)
                .map(|(key, what)| {
                    let mut l = self.line(cols);
                    l.put("1;36", &format!("   {key:<15}")).put("", what);
                    l.text
                })
                .collect();
        }
        if let Prompt::Confirm(batch) = &self.prompt {
            let ids: Vec<usize> = batch.iter().map(|b| b.0).collect();
            // Exactly what is about to go, also when it is scrolled out of the list.
            let n = if ids.len() > h { h - 1 } else { ids.len() };
            let mut out: Vec<String> = ids[..n]
                .iter()
                .map(|&i| self.row(i, false, &c, cols))
                .collect();
            if n < ids.len() {
                let (more, bytes) = self.sum(&ids[n..]);
                out.push(text(
                    "2",
                    &format!("    … and {more} more, {}", human(bytes)),
                ));
            }
            return out;
        }
        if self.order.is_empty() {
            let names = trunc_right(
                &target_names(&self.opts).replace(',', ", "),
                cols.saturating_sub(17),
            );
            return if self.scanning {
                vec![text("2", &format!("   Looking for {names}"))]
            } else if !self.filter.is_empty() {
                vec![text(
                    "",
                    "   No folder matches the filter. Press esc to clear it.",
                )]
            } else {
                vec![
                    text("1", "   Nothing to clean up here."),
                    text("2", &format!("   Looked for {names}")),
                    text(
                        "2",
                        "   Try another folder, or every profile: purgeon ~/code -p all",
                    ),
                ]
            };
        }
        let n = self.order.len();
        self.scroll = self
            .scroll
            .min(self.cursor)
            .max((self.cursor + 1).saturating_sub(h))
            .min(n.saturating_sub(h));
        let bar_at = |row: usize| {
            // The part of the list on screen, as a scroll bar.
            let size = (h * h / n).max(1);
            let top = self.scroll * (h - size) / (n - h);
            if (top..top + size).contains(&row) {
                "█"
            } else {
                "│"
            }
        };
        (0..h.min(n))
            .map(|row| {
                let at = self.scroll + row;
                let line = self.row(self.order[at], at == self.cursor, &c, cols - cols.min(2));
                if n <= h || cols < 8 {
                    return line;
                }
                let mut l = self.line(2);
                l.put("2", &format!(" {}", bar_at(row)));
                line + &l.text
            })
            .collect()
    }

    /// Two lines about the row under the cursor, or about what is being asked.
    pub(super) fn details(&self, cols: usize) -> [String; 2] {
        let (mut a, mut b) = (self.line(cols), self.line(cols));
        if let Prompt::Confirm(batch) = &self.prompt {
            a.put("1;31", &format!(" {}", self.question(batch)));
            // For a worktree, exactly what a yes agrees to.
            let lost = |(i, r): &(usize, Request)| match &r.grounds {
                Grounds::Worktree { agreed: Some(what) } => Some(what.clone()),
                _ => self.unsaved(*i),
            };
            let lost: Vec<String> = batch.iter().filter_map(lost).collect();
            match &lost[..] {
                [] => {}
                [what] => {
                    b.put("1;31", &format!(" ⚠ Unsaved work: {what}."));
                }
                _ => {
                    let n = lost.len();
                    b.put("1;31", &format!(" ⚠ {n} folders have unsaved work."));
                }
            }
            b.put("", " There is no undo.");
            return [a.text, b.text];
        }
        let it = match self.order.get(self.cursor) {
            Some(&i) if !matches!(self.prompt, Prompt::Help) => &self.items[i],
            _ => return [a.text, b.text],
        };
        a.put(
            "",
            &format!(
                " {}",
                trunc_left(&self.full_path(&it.path), cols.saturating_sub(1))
            ),
        );
        match &it.status {
            Status::Idle => {
                let age = match it.mtime.map(age_text) {
                    Some(t) if t == "today" => " Project last changed today".into(),
                    Some(t) => format!(" Project last changed {t} ago"),
                    None => String::new(),
                };
                b.put("2", &age);
                if let Some(t) = &it.tree {
                    let on = t.branch.as_ref().map(|b| format!("on branch {b}"));
                    b.put("2", &format!(", {}", on.unwrap_or("on no branch".into())));
                }
                match self.unsaved(self.order[self.cursor]) {
                    Some(what) => {
                        b.put("33", &format!(" ⚠ Unsaved work: {what}"));
                    }
                    None if it.tree.is_some() => {
                        b.put("32", ", all work is saved");
                    }
                    None => {}
                }
                if let Some(why) = it.risk {
                    b.put("33", &format!(" ⚠ Apps may need this: {why}"));
                }
            }
            Status::Deleting => {
                let (freed, of) = (human(it.freed), human(it.bytes.unwrap_or(0).max(it.freed)));
                b.put("33", &format!(" Freeing its space: {freed} of {of}"));
            }
            Status::Pending => {
                b.put("32", " Removed. Its space is being freed in the background");
            }
            Status::GoneAlong => {
                b.put("32", " Gone with the folder it was in");
            }
            Status::Deleted if self.opts.world == World::DryRun => {
                b.put("32", " Would have been deleted (dry run)");
            }
            Status::Deleted => {
                b.put("32", " Deleted, and its space is free");
            }
            Status::Failed(e) => {
                b.put("31", &format!(" Could not be deleted: {e}"));
            }
        }
        [a.text, b.text]
    }
}
