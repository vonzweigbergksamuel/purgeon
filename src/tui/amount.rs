//! Step 2: how much of it.

use std::collections::HashSet;

use crate::project::{now_secs, RECENT_SECS};
use crate::term::Key;
use crate::text::human;
use crate::tui::screen::{folders, window};
use crate::tui::{Kind, Status, Step, Tui};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Amount {
    Safe,
    Unsafe,
    Manual,
}

const AMOUNTS: [Amount; 3] = [Amount::Safe, Amount::Unsafe, Amount::Manual];

impl Tui {
    /// What Safe or Unsafe would delete.
    pub(super) fn preset(&self, how: Amount) -> Vec<usize> {
        let old = |m: Option<u64>| m.is_some_and(|m| now_secs().saturating_sub(m) >= RECENT_SECS);
        let ids = self.chosen_ids().into_iter().filter(|&i| {
            let it = &self.items[i];
            how == Amount::Unsafe
                || (it.risk.is_none() && old(it.mtime) && self.unsaved(i).is_none())
        });
        self.outermost(&ids.collect::<Vec<_>>())
    }

    pub(super) fn amount_key(&mut self, key: Key) {
        let at = AMOUNTS.iter().position(|a| *a == self.amount).unwrap_or(0);
        match key {
            Key::Up | Key::Char('k') => self.amount = AMOUNTS[at.saturating_sub(1)],
            Key::Down | Key::Char('j') => self.amount = AMOUNTS[(at + 1).min(2)],
            Key::Char('\r' | '\n') => self.go(self.amount),
            Key::Char('s') => self.go(Amount::Safe),
            Key::Char('u') => self.go(Amount::Unsafe),
            Key::Char('m') => self.go(Amount::Manual),
            Key::Esc | Key::Left => self.step = Step::Kinds,
            Key::Char('q' | '\x03') => self.quitting = true,
            _ => {}
        }
    }

    /// On to step 3: every folder of the chosen types, or a checklist of what a preset picks.
    fn go(&mut self, how: Amount) {
        self.amount = how;
        if how != Amount::Manual {
            let ids: HashSet<usize> = self.preset(how).into_iter().collect();
            if self.scanning || ids.is_empty() {
                return; // the screen says so
            }
            for (i, it) in self.items.iter_mut().enumerate() {
                it.selected = ids.contains(&i);
            }
            self.only = Some(ids);
        }
        self.step = Step::List;
        self.filter.clear();
        self.resort_from_top();
    }

    pub(super) fn back_to_amount(&mut self) {
        if self.only.take().is_some() {
            // What a preset picked is not a choice for the list of Manual.
            let all = self.opts.select_all;
            for it in &mut self.items {
                it.selected = all && it.risk.is_none() && it.status == Status::Idle;
            }
        }
        self.step = Step::Amount;
    }

    pub(super) fn amount_body(&self, h: usize, cols: usize) -> Vec<String> {
        let chosen = self.chosen_ids();
        let unsaved = chosen.iter().filter(|&&i| self.unsaved(i).is_some());
        let unsaved = unsaved.count();
        let trees = self.chosen.contains(&Kind::Worktree);
        let mut lines = Vec::new();
        let mut at = 0;
        for how in AMOUNTS {
            let cursor = how == self.amount;
            if cursor {
                at = lines.len();
            }
            let mut l = self.line(cols);
            if cursor {
                l.under_cursor();
            }
            let name = match how {
                Amount::Safe => "Safe",
                Amount::Unsafe => "Unsafe",
                Amount::Manual => "Manual",
            };
            l.put("1;36", if cursor { "▸ " } else { "  " });
            l.put("1", &format!("{name:<8}"));
            if how != Amount::Manual {
                let (n, bytes) = self.sum(&self.preset(how));
                if !self.opts.no_size {
                    l.put("1", &format!("{:>10}", human(bytes)));
                }
                l.put("", &format!("  {}", folders(n)));
            }
            if cursor {
                l.put("", &" ".repeat(l.room()));
            }
            lines.push(l.text);
            if h < 8 {
                continue; // no room to explain
            }
            let mut l = self.line(cols);
            l.put("", "          ");
            match how {
                Amount::Safe if trees => {
                    l.put(
                        "2",
                        "Keeps projects changed in the last 7 days and worktrees with unsaved work",
                    );
                }
                Amount::Safe => {
                    l.put("2", "Keeps projects changed in the last 7 days");
                }
                Amount::Unsafe => {
                    if unsaved > 0 {
                        let what = match unsaved {
                            1 => "1 folder".into(),
                            n => format!("{n} folders"),
                        };
                        l.put("31", &format!("Unsaved work in {what} is lost. "));
                    }
                    l.put("2", "Everything of the types you chose");
                }
                Amount::Manual => {
                    l.put("2", "One list of everything: space deletes right away");
                }
            }
            lines.push(l.text);
            if h >= 11 {
                lines.push(String::new());
            }
        }
        window(lines, at, h)
    }
}
