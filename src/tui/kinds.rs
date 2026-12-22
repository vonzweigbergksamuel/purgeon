//! Step 1: which types.

use std::collections::HashMap;

use crate::options::{Opts, TargetsFrom};
use crate::targets::{parse_entry, profile_targets, profiles, Target};
use crate::term::{bar, trunc_right, width, BarColor, Key};
use crate::text::human;
use crate::tui::screen::{folders, window};
use crate::tui::{Kind, Step, Tui};

/// Types that are chosen together in step 1.
pub(super) struct Group {
    name: &'static str,
    pub(super) about: &'static str,
    pub(super) kinds: Vec<Kind>,
    open: bool,
    /// one type, that is the group itself: no rows below it
    solo: bool,
    /// listed also when nothing was found
    always: bool,
}

#[derive(Clone, PartialEq)]
pub(super) enum KindRow {
    Group(usize),
    Kind(Kind),
}

/// The groups of step 1. The first one is chosen from the start.
pub(super) fn groups(o: &Opts) -> Vec<Group> {
    let kinds =
        |ts: &[Target]| -> Vec<Kind> { ts.iter().map(|t| Kind::Folder(t.label())).collect() };
    let group = |name, about, kinds| Group {
        name,
        about,
        kinds,
        open: true,
        solo: false,
        always: false,
    };
    let all = kinds(&o.targets);
    let mut groups = if o.targets_from != TargetsFrom::Default {
        let about = "The types given on the command line";
        vec![group("All types", about, all)]
    } else {
        let default = kinds(&profile_targets("node").unwrap());
        let more = all.into_iter().filter(|k| !default.contains(k)).collect();
        let about = "JavaScript and TypeScript folders that an install or a build brings back";
        let default = group("Default", about, default);
        let about =
            "Build and cache folders of Python, Rust, Java, Swift and others, and the pnpm store";
        vec![default, group("Other languages", about, more)]
    };
    groups[0].always = true;
    if groups[0].kinds.is_empty() {
        groups.clear(); // `-p worktrees`
    }
    if o.worktrees {
        let about = "Whole git worktrees, not only their build folders. Branches are kept";
        let mut trees = group("Worktrees", about, vec![Kind::Worktree]);
        (trees.solo, trees.always) = (true, true);
        groups.insert(groups.len().min(1), trees);
    }
    groups
}

/// Which languages a type belongs to.
pub(super) fn about_kind(kind: &str) -> String {
    let of: Vec<&str> = profiles()
        .filter(|p| p.2.iter().any(|e| parse_entry(e).label() == kind))
        .map(|p| p.1.trim_end_matches(" (default)"))
        .collect();
    of.join(", ")
}

impl Tui {
    /// Everything found that is still there and may be offered, by type.
    pub(super) fn by_kind(&self) -> HashMap<&Kind, Vec<usize>> {
        let mut kinds: HashMap<&Kind, Vec<usize>> = HashMap::new();
        for (i, it) in self.items.iter().enumerate() {
            if self.is_idle(i) && self.offered(i) {
                kinds.entry(&it.kind).or_default().push(i);
            }
        }
        kinds
    }

    /// The rows of step 1: groups with their types below them, biggest first.
    pub(super) fn kind_rows(&self, kinds: &HashMap<&Kind, Vec<usize>>) -> Vec<KindRow> {
        let mut rows = Vec::new();
        for (g, group) in self.groups.iter().enumerate() {
            let mut found: Vec<(&Kind, u64)> = group
                .kinds
                .iter()
                .filter_map(|k| Some((k, self.sum(kinds.get(k)?).1)))
                .collect();
            if group.always || !found.is_empty() {
                rows.push(KindRow::Group(g));
            }
            if group.open && !group.solo {
                found.sort_by_key(|f| std::cmp::Reverse(f.1));
                rows.extend(found.iter().map(|f| KindRow::Kind(f.0.clone())));
            }
        }
        rows
    }

    pub(super) fn kind_cursor(&self, rows: &[KindRow]) -> usize {
        rows.iter().position(|r| *r == self.at_kind).unwrap_or(0)
    }

    /// The types a row of step 1 stands for.
    fn kinds_of<'a>(&'a self, row: &'a KindRow) -> &'a [Kind] {
        match row {
            KindRow::Group(g) => &self.groups[*g].kinds,
            KindRow::Kind(k) => std::slice::from_ref(k),
        }
    }

    /// Choose all of `kinds`, or none when all are chosen already.
    fn toggle_kinds(&mut self, kinds: Vec<Kind>) {
        if kinds.iter().all(|k| self.chosen.contains(k)) {
            kinds.iter().for_each(|k| {
                self.chosen.remove(k);
            });
        } else {
            self.chosen.extend(kinds);
        }
    }

    pub(super) fn kinds_key(&mut self, key: Key) {
        let rows = self.kind_rows(&self.by_kind());
        let at = self.kind_cursor(&rows);
        match key {
            Key::Up | Key::Char('k') => self.at_kind = rows[at.saturating_sub(1)].clone(),
            Key::Down | Key::Char('j') => self.at_kind = rows[(at + 1).min(rows.len() - 1)].clone(),
            Key::Char(' ' | 't' | 'v') => {
                let kinds = self.kinds_of(&rows[at]).to_vec();
                self.toggle_kinds(kinds);
            }
            Key::Char('a') => {
                let kinds: Vec<Kind> = rows
                    .iter()
                    .flat_map(|r| self.kinds_of(r).to_vec())
                    .collect();
                self.toggle_kinds(kinds);
            }
            Key::Left | Key::Right => {
                if let KindRow::Group(g) = rows[at] {
                    self.groups[g].open = key == Key::Right;
                }
            }
            Key::Char('\r' | '\n') if !self.chosen.is_empty() => self.step = Step::Amount,
            Key::Esc | Key::Char('q' | '\x03') => self.quitting = true,
            _ => {}
        }
    }

    pub(super) fn kinds_body(&self, h: usize, cols: usize) -> Vec<String> {
        let kinds = self.by_kind();
        let rows = self.kind_rows(&kinds);
        let at = self.kind_cursor(&rows);
        let name_w = rows
            .iter()
            .map(|r| match r {
                KindRow::Group(g) => width(self.groups[*g].name),
                KindRow::Kind(k) => width(k.name()) + 3,
            })
            .max()
            .unwrap_or(0)
            .min(cols / 2);
        // Rows of one type have a bar; groups only add those up.
        let single = |r: &KindRow| match r {
            KindRow::Group(g) => self.groups[*g].solo,
            KindRow::Kind(_) => true,
        };
        let biggest = rows
            .iter()
            .filter(|r| single(r))
            .filter_map(|r| Some(self.sum(kinds.get(&self.kinds_of(r)[0])?).1))
            .max()
            .unwrap_or(0);
        let lines = rows.iter().enumerate().map(|(i, row)| {
            let names = self.kinds_of(row);
            let ids: Vec<usize> = names
                .iter()
                .filter_map(|k| kinds.get(k))
                .flatten()
                .copied()
                .collect();
            let (n, bytes) = self.sum(&ids);
            let on = names.iter().filter(|k| self.chosen.contains(*k)).count();
            let mut l = self.line(cols);
            if i == at {
                l.under_cursor();
            }
            l.put("1;36", if i == at { "▸ " } else { "  " });
            let (sgr, name) = match row {
                KindRow::Group(g) => {
                    let group = &self.groups[*g];
                    let fold = match (group.solo, group.open) {
                        (true, _) => "  ",
                        (_, true) => "▼ ",
                        (_, false) => "▶ ",
                    };
                    l.put("2", fold);
                    ("1", group.name)
                }
                KindRow::Kind(k) => {
                    let last = !matches!(rows.get(i + 1), Some(KindRow::Kind(_)));
                    l.put("2", if last { "  └─ " } else { "  ├─ " });
                    ("", k.name())
                }
            };
            let (mark_sgr, mark) = match on {
                0 => ("2", "○"),
                _ if on == names.len() => ("1;36", "●"),
                _ => ("36", "◐"),
            };
            l.put(mark_sgr, mark).put("", " ");
            let left = (name_w + 6).saturating_sub(l.used);
            let name = trunc_right(name, left);
            l.put(if on > 0 { sgr } else { "2" }, &name);
            l.put("", &" ".repeat((name_w + 6).saturating_sub(l.used)));
            if n == 0 {
                let none = if self.scanning { "…" } else { "none found" };
                l.put("2", &format!("  {none:>10}"));
            } else {
                let size = match self.opts.no_size {
                    true => "-".into(),
                    false => human(bytes),
                };
                let sgr = if on > 0 { "1" } else { "2" };
                l.put(sgr, &format!("  {size:>10}"));
                l.put("2", &format!("  {:<12}", folders(n)));
                if single(row) && cols >= 72 && !self.opts.no_size {
                    let (full, _) = bar(bytes, biggest, 16);
                    let color = if on > 0 {
                        BarColor::Size
                    } else {
                        BarColor::Faint
                    };
                    l.put_bar(color, &full);
                }
            }
            if i == at {
                l.put("", &" ".repeat(l.room()));
            }
            l.text
        });
        window(lines.collect(), at, h)
    }
}
