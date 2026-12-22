//! The whole screen: what is around the body of a step.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use crate::delete::Request;
use crate::options::{Sort, World};
use crate::term::{bar, trunc_left, trunc_right, width, Line, Look};
use crate::text::human;
use crate::tui::amount::Amount;
use crate::tui::kinds::{about_kind, KindRow};
use crate::tui::{Prompt, Status, Step, Tui};

/// The part of `lines` that fits in `h`, with line `at` in it.
pub(super) fn window(mut lines: Vec<String>, at: usize, h: usize) -> Vec<String> {
    let from = (at + 1).saturating_sub(h);
    lines.drain(..from);
    lines.truncate(h);
    lines
}

pub(super) const MANUAL_KEYS: &[(&str, &str)] = &[
    (
        "space  d  del",
        "delete this folder now, or the selected ones if there are any",
    ),
    ("t", "select or unselect this folder"),
];

pub(super) const CHECKLIST_KEYS: &[(&str, &str)] = &[
    ("space  t", "choose or unchoose this folder"),
    ("enter  d  del", "delete what is chosen, after a question"),
];

pub(super) const KEYS: &[(&str, &str)] = &[
    ("↑ ↓  k j", "move"),
    ("PgUp PgDn", "move a page"),
    ("g G", "first / last"),
    ("a", "select or unselect everything in the list"),
    ("/", "filter by path"),
    ("s", "sort by size, path, age or in the order found"),
    ("o", "open the project in the file manager"),
    ("esc  ←", "clear the filter, or go back a step"),
    (
        "q",
        "quit; space still being freed goes on in the background",
    ),
];

pub(super) fn folders(n: usize) -> String {
    format!("{n} folder{}", if n == 1 { "" } else { "s" })
}

fn short_time(d: Duration) -> String {
    match d.as_millis() {
        ms @ 0..=999 => format!("{ms} ms"),
        _ => format!("{:.1} s", d.as_secs_f64()),
    }
}

impl Tui {
    pub(super) fn line(&self, max: usize) -> Line {
        Line::new(max, if self.color { Look::Color } else { Look::Mono })
    }

    /// One line with something at both ends. The right side goes first when room is short.
    fn sides(
        &self,
        cols: usize,
        left: impl FnOnce(&mut Line),
        right: impl FnOnce(&mut Line),
    ) -> String {
        let mut r = self.line(cols.saturating_sub(12));
        right(&mut r);
        let mut l = self.line(cols.saturating_sub(r.used + 2));
        left(&mut l);
        let gap = cols.saturating_sub(l.used + r.used + 1);
        format!("{}{}{}", l.text, " ".repeat(gap), r.text)
    }

    pub(super) fn spinner(&self) -> &'static str {
        ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
            [(self.started.elapsed().as_millis() / 80) as usize % 10]
    }

    /// The full path, with the home folder as `~`.
    pub(super) fn full_path(&self, p: &Path) -> String {
        match self.home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
            Some(rel) if rel.as_os_str().is_empty() => "~".into(),
            Some(rel) => format!("~/{}", rel.display()),
            None => p.display().to_string(),
        }
    }

    /// Where the user is: done steps, this one, and what is left.
    fn stepper(&self, cols: usize) -> String {
        let mut l = self.line(cols);
        let now = match self.step {
            Step::Kinds => 0,
            Step::Amount => 1,
            Step::List => 2,
        };
        l.put("", " ");
        for (i, name) in ["Types", "How much", "Delete"].iter().enumerate() {
            if i > 0 {
                l.put("2", " ── ");
            }
            let (sgr, mark) = match i.cmp(&now) {
                std::cmp::Ordering::Less => ("32", "✓"),
                std::cmp::Ordering::Equal => ("1;36", "●"),
                std::cmp::Ordering::Greater => ("2", "○"),
            };
            l.put(sgr, &format!("{mark} {name}"));
        }
        l.text
    }

    /// The two lines below steps 1 and 2.
    fn step_details(&self, cols: usize) -> [String; 2] {
        let (mut a, mut b) = (self.line(cols), self.line(cols));
        let (n, bytes) = self.sum(&self.chosen_ids());
        if self.chosen.is_empty() {
            a.put("33", " Nothing chosen yet");
        } else if self.opts.no_size {
            a.put("1", &format!(" {} chosen", folders(n)));
        } else {
            a.put("1", &format!(" {}", human(bytes)))
                .put("", &format!(" in {} chosen", folders(n)));
        }
        if self.step == Step::Amount {
            if self.scanning {
                b.put(
                    "33",
                    " Still searching. Safe and Unsafe can be chosen when it is done",
                );
            } else if self.amount != Amount::Manual && self.preset(self.amount).is_empty() {
                b.put("33", " There is nothing to delete this way");
            }
            return [a.text, b.text];
        }
        let rows = self.kind_rows(&self.by_kind());
        b.put(
            "2",
            &match &rows[self.kind_cursor(&rows)] {
                KindRow::Group(g) => format!(" {}", self.groups[*g].about),
                KindRow::Kind(k) => format!(" {}", about_kind(k.name())),
            },
        );
        [a.text, b.text]
    }

    fn title(&self, cols: usize) -> String {
        self.sides(
            cols,
            |l| {
                l.put("1;35", " purgeon");
                let room = l.room().saturating_sub(2);
                l.put(
                    "",
                    &format!("  {}", trunc_left(&self.full_path(&self.opts.root), room)),
                );
            },
            |r| {
                let world = match self.opts.world {
                    World::Disk => "",
                    World::DryRun => "DRY RUN, nothing is deleted   ",
                    World::Demo => "DEMO, nothing is real   ",
                };
                r.put("1;33", world);
                if self.scanning {
                    let t = short_time(self.started.elapsed());
                    r.put("33", &format!("{} searching… {t}", self.spinner()));
                } else {
                    let how = if self.journal { "rescanned" } else { "scanned" };
                    r.put("32", &format!("✓ {how} in {}", short_time(self.took)));
                }
            },
        )
    }

    /// The headline: how much there is to win.
    fn totals(&self, cols: usize) -> String {
        let idle = |&i: &usize| self.is_idle(i);
        let left: Vec<usize> = self.order.iter().copied().filter(idle).collect();
        let (n, bytes) = self.sum(&left);
        let mut l = self.line(cols);
        if n == 0 && !self.order.is_empty() {
            l.put("1", " Nothing left to delete here");
        } else if self.only.is_some() {
            let (chosen, bytes) = self.sum(&self.selected_ids());
            let count = format!("{chosen} of {} will be deleted", folders(n));
            if chosen == 0 {
                l.put("1", " Nothing chosen")
                    .put("", &format!(", {} left", folders(n)));
            } else if self.opts.no_size {
                l.put("1", &format!(" {count}"));
            } else {
                l.put("1", &format!(" {}", human(bytes)))
                    .put("", &format!(" in {count}"));
            }
        } else if self.opts.no_size {
            l.put("1", &format!(" {}", folders(n)))
                .put("", " can be deleted");
        } else {
            l.put("1", &format!(" {}", human(bytes)))
                .put("", &format!(" can be freed in {}", folders(n)));
        }
        let sensitive = self.items.iter().filter(|i| i.risk.is_some()).count();
        if sensitive > 0 && !self.opts.include_sensitive {
            l.put("2", &format!(" · {sensitive} sensitive hidden"));
        }
        l.text
    }

    /// What is going on right now: freed space, the selection, the filter. None = nothing.
    fn activity(&self, cols: usize) -> Option<String> {
        let mut parts: Vec<Vec<(&str, String)>> = Vec::new();
        let freed = self.freed();
        if self.deleting() > 0 {
            let of = self.goal();
            let (full, rest) = bar(freed, of, 20.min(cols / 4));
            parts.push(vec![
                ("33", format!("{} freeing ", self.spinner())),
                ("32", full),
                ("2", "░".repeat(rest)),
                ("", format!(" {} of {}", human(freed), human(of))),
            ]);
        } else if freed > 0 {
            parts.push(vec![("1;32", format!("✓ {} freed", human(freed)))]);
        }
        let failed: Vec<&String> = self
            .items
            .iter()
            .filter_map(|i| match &i.status {
                Status::Failed(e) => Some(e),
                _ => None,
            })
            .collect();
        match failed[..] {
            [] => {}
            [e] => parts.push(vec![
                ("1;31", "✗ 1 failed".into()),
                ("31", format!(": {e}")),
            ]),
            _ => parts.push(vec![("1;31", format!("✗ {} failed", failed.len()))]),
        }
        let (n, bytes) = self.sum(&self.selected_ids());
        if n > 0 && self.only.is_none() {
            let size = match self.opts.no_size {
                true => String::new(),
                false => format!(", {}", human(bytes)),
            };
            parts.push(vec![("1;36", format!("● {n} selected{size}"))]);
        }
        if !self.filter.is_empty() {
            parts.push(vec![
                ("", "filter ".into()),
                ("1;36", self.filter.clone()),
                ("", format!(" ({})", folders(self.order.len()))),
            ]);
        }
        if parts.is_empty() {
            return None;
        }
        let mut l = self.line(cols);
        for (i, part) in parts.iter().enumerate() {
            l.put("", if i == 0 { " " } else { "   " });
            for (sgr, text) in part {
                l.put(sgr, text);
            }
        }
        Some(l.text)
    }

    pub(super) fn question(&self, batch: &[(usize, Request)]) -> String {
        let what = match batch {
            [(_, one)] => self.full_path(&one.path),
            _ => folders(batch.len()),
        };
        let bytes = batch.iter().filter_map(|b| self.items[b.0].bytes);
        let bytes: u64 = bytes.sum();
        let size = match self.opts.no_size {
            true => String::new(),
            false => format!(" ({})", human(bytes)),
        };
        let dry = match self.opts.world {
            World::Disk => "",
            World::DryRun => " (dry run)",
            World::Demo => " (demo)",
        };
        format!("Delete {what}{size}?{dry}")
    }

    /// The bottom line: the keys that matter now, and what they will do.
    fn keys(&self, compact: bool, cols: usize) -> String {
        let hint = |l: &mut Line, key: &str, what: &str| {
            let gap = if l.used == 0 { " " } else { "   " };
            if width(gap) + width(key) + 1 + width(what) <= l.room() {
                l.put("", gap).put("1;36", key).put("", &format!(" {what}"));
            }
        };
        match &self.prompt {
            Prompt::Filter(t) => self.sides(
                cols,
                |l| {
                    l.put("1;36", " / ").put("1", t).put("", "▏");
                },
                |r| {
                    hint(r, "enter", "keep");
                    hint(r, "esc", "clear");
                },
            ),
            Prompt::Confirm(batch) => {
                let mut l = self.line(cols);
                if compact {
                    let room = cols.saturating_sub(18);
                    l.put(
                        "1;31",
                        &trunc_right(&format!(" {}", self.question(batch)), room),
                    );
                }
                hint(&mut l, "y", "delete");
                hint(&mut l, "n", "cancel");
                l.text
            }
            Prompt::Help => {
                let mut l = self.line(cols);
                hint(&mut l, "any key", "back to the list");
                l.text
            }
            Prompt::None if self.quitting && self.deleting() > 0 => {
                let mut l = self.line(cols);
                let what = folders(self.deleting());
                l.put("33", &format!(" Leaving: {what} go on in the background…"));
                l.text
            }
            Prompt::None => self.sides(
                cols,
                |l| {
                    match self.step {
                        Step::Kinds => {
                            if !self.chosen.is_empty() {
                                hint(l, "enter", "next");
                            }
                            hint(l, "space", "choose");
                            hint(l, "↑↓", "move");
                            hint(l, "a", "all");
                            hint(l, "←→", "fold");
                            return hint(l, "q", "quit");
                        }
                        Step::Amount => {
                            hint(l, "enter", "next");
                            hint(l, "esc", "back");
                            hint(l, "↑↓", "move");
                            return hint(l, "q", "quit");
                        }
                        Step::List => {}
                    }
                    let selected = self.selected_ids().len();
                    let current = self.order.get(self.cursor).map(|&i| &self.items[i].status);
                    if self.only.is_some() {
                        if selected > 0 {
                            hint(l, "enter", &format!("delete {selected}"));
                        }
                        if current == Some(&Status::Idle) {
                            hint(l, "space", "choose");
                        }
                        hint(l, "↑↓", "move");
                        hint(l, "a", "all");
                        hint(l, "/", "filter");
                        hint(l, "s", "sort");
                        hint(l, "esc", "back");
                        return hint(l, "q", "quit");
                    }
                    hint(l, "↑↓", "move");
                    if selected > 0 {
                        hint(l, "space", &format!("delete {selected} selected"));
                    } else if current == Some(&Status::Idle) {
                        hint(l, "space", "delete this");
                    }
                    hint(l, "t", "select");
                    hint(l, "a", "all");
                    hint(l, "/", "filter");
                    hint(l, "s", "sort");
                    hint(l, "esc", "back");
                    hint(l, "q", "quit");
                },
                |r| {
                    if self.step == Step::List {
                        hint(r, "?", "help");
                    }
                },
            ),
        }
    }

    /// The whole screen as lines, none wider than `cols`.
    pub(super) fn frame(&mut self, rows: usize, cols: usize) -> Vec<String> {
        let compact = rows < 16; // little room: the list matters most
        let activity = self.activity(cols);
        let bold = |text: &str| {
            let mut l = self.line(cols);
            l.put("1", text);
            l.text
        };
        let mut out = vec![self.title(cols)];
        if !compact {
            out.push(self.stepper(cols));
        }
        if rows >= 22 {
            out.push(String::new());
        }
        match self.step {
            Step::Kinds => out.push(bold(" What do you want to clean up?")),
            Step::Amount => out.push(bold(" How much of it should go?")),
            // the warning must be read, also when there is no room for the details
            Step::List if compact && matches!(self.prompt, Prompt::Confirm(_)) => {
                let [_, warning] = self.details(cols);
                out.push(warning);
            }
            Step::List if compact => out.extend(activity.clone().or(Some(self.totals(cols)))),
            Step::List => out.push(self.totals(cols)),
        }
        if !compact {
            out.push(activity.unwrap_or_default());
        }
        if self.step == Step::List {
            out.push(match &self.prompt {
                Prompt::Help => bold(" KEYS"),
                _ => self.heading(&self.columns(cols), cols),
            });
        }
        let foot = if compact { 1 } else { 4 };
        self.list_h = rows.saturating_sub(out.len() + foot).max(1);
        let mut body = match self.step {
            Step::Kinds => self.kinds_body(self.list_h, cols),
            Step::Amount => self.amount_body(self.list_h, cols),
            Step::List => self.list(self.list_h, cols),
        };
        body.resize(self.list_h, String::new());
        out.append(&mut body);
        if !compact {
            let n = self.order.len();
            let order = match self.sort {
                Sort::Size => "largest first",
                Sort::Path => "by path",
                Sort::Age => "oldest first",
                Sort::None => "in the order found",
            };
            let listed = matches!(self.prompt, Prompt::None | Prompt::Filter(_));
            let mut l = self.line(cols);
            if self.step == Step::List && listed && n > 0 {
                let last = (self.scroll + self.list_h).min(n);
                let first = self.scroll + 1;
                l.put("2", &format!("── {first}–{last} of {n}, {order} "));
            }
            l.put("2", &"─".repeat(l.room()));
            out.push(l.text);
            out.extend(match self.step {
                Step::List => self.details(cols),
                _ => self.step_details(cols),
            });
        }
        out.push(self.keys(compact, cols));
        out.truncate(rows);
        out
    }

    pub(super) fn draw(&mut self, (rows, cols): (usize, usize), out: &mut impl Write) {
        // ?2026: terminals that know it show the frame in one go, without flicker.
        let mut s = String::from("\x1b[?2026h\x1b[H");
        for (i, line) in self.frame(rows, cols).iter().enumerate() {
            s.push_str(if i == 0 { "\x1b[2K" } else { "\r\n\x1b[2K" });
            s.push_str(line);
        }
        s.push_str("\x1b[?2026l");
        let _ = out.write_all(s.as_bytes());
        let _ = out.flush();
    }
}
