//! What the keys do in the list, and in every step.

use std::process::{Command, Stdio};

use crate::options::{Sort, World};
use crate::term::{parse_keys, Key};
use crate::tui::{Prompt, Step, Tui};

impl Tui {
    pub(super) fn handle_keys(&mut self, bytes: &[u8]) {
        for key in parse_keys(bytes) {
            match self.prompt {
                Prompt::None => match self.step {
                    Step::Kinds => self.kinds_key(key),
                    Step::Amount => self.amount_key(key),
                    Step::List => self.list_key(key),
                },
                Prompt::Filter(_) => self.filter_key(key),
                Prompt::Confirm(_) => {
                    let prompt = std::mem::replace(&mut self.prompt, Prompt::None);
                    if let (Prompt::Confirm(batch), Key::Char('y' | 'Y')) = (prompt, key) {
                        self.start_delete(batch);
                    }
                }
                Prompt::Help => self.prompt = Prompt::None,
            }
        }
    }

    /// Typing a filter: the list follows every letter, and the arrows still move in it.
    fn filter_key(&mut self, key: Key) {
        let Prompt::Filter(text) = &mut self.prompt else {
            return;
        };
        match key {
            Key::Char('\r' | '\n') => {
                self.prompt = Prompt::None;
                return;
            }
            Key::Esc | Key::Char('\x03') => {
                self.prompt = Prompt::None;
                self.filter.clear();
            }
            Key::Char('\x7f' | '\x08') => {
                text.pop();
                self.filter = text.clone();
            }
            Key::Char(c) if !c.is_control() => {
                text.push(c);
                self.filter = text.clone();
            }
            Key::Char(_) => return,
            _ => return self.move_cursor(key),
        }
        self.resort();
    }

    fn move_cursor(&mut self, key: Key) {
        let last = self.order.len().saturating_sub(1);
        self.cursor = match key {
            Key::Up => self.cursor.saturating_sub(1),
            Key::Down => (self.cursor + 1).min(last),
            Key::PageUp => self.cursor.saturating_sub(self.list_h),
            Key::PageDown => (self.cursor + self.list_h).min(last),
            Key::Home => 0,
            Key::End => last,
            _ => self.cursor,
        };
    }

    fn list_key(&mut self, key: Key) {
        match key {
            Key::Up | Key::Char('k') => self.move_cursor(Key::Up),
            Key::Down | Key::Char('j') => self.move_cursor(Key::Down),
            Key::PageUp | Key::Char('u' | '\x15') => self.move_cursor(Key::PageUp),
            Key::PageDown | Key::Char('\x04') => self.move_cursor(Key::PageDown),
            Key::Home | Key::Char('g') => self.move_cursor(Key::Home),
            Key::End | Key::Char('G') => self.move_cursor(Key::End),
            // Safe and Unsafe: a checklist. Space only chooses, and Enter asks.
            Key::Char(' ' | 't' | 'v') if self.only.is_some() => self.toggle_row(),
            Key::Delete | Key::Char('d' | '\r' | '\n') if self.only.is_some() => {
                let ids = self.selected_ids();
                if !ids.is_empty() {
                    self.ask(ids);
                }
            }
            Key::Delete | Key::Char(' ' | 'd') => self.request_delete(),
            Key::Char('t' | 'v') => {
                self.toggle_row();
                self.move_cursor(Key::Down);
            }
            Key::Char('a') => self.toggle_all(),
            Key::Char('s') => {
                self.sort = match self.sort {
                    Sort::Size => Sort::Path,
                    Sort::Path => Sort::Age,
                    Sort::Age => Sort::None,
                    Sort::None => Sort::Size,
                };
                self.resort_from_top(); // a new order is read from its start
            }
            Key::Char('/') => {
                self.filter.clear();
                self.prompt = Prompt::Filter(String::new());
                self.resort();
            }
            Key::Char('?') => self.prompt = Prompt::Help,
            Key::Char('o') => self.open_project(),
            Key::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.resort();
            }
            Key::Esc | Key::Left => self.back_to_amount(),
            Key::Char('q' | '\x03') => self.quitting = true,
            Key::Right | Key::Char(_) => {}
        }
    }

    fn open_project(&self) {
        if self.opts.world == World::Demo {
            return;
        }
        let project = self
            .order
            .get(self.cursor)
            .and_then(|&id| self.items[id].path.parent());
        if let Some(project) = project {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let _ = Command::new(opener)
                .arg(project)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}
