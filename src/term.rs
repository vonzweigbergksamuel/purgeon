//! Drawing styled lines of the right width, and reading keys. Knows nothing of folders.

use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq)]
pub enum Look {
    Color,
    /// NO_COLOR: only bold and dim
    Mono,
    /// the row under the cursor: reversed, and nothing that could make it hard to read.
    /// Only its bar has a color (not with NO_COLOR).
    Cursor {
        color: bool,
    },
}

#[derive(Clone, Copy)]
pub enum BarColor {
    Size,
    /// the size of something that is not chosen
    Faint,
    Freed,
}

/// A styled line that never gets wider than `max` columns.
pub struct Line {
    pub text: String,
    pub used: usize,
    max: usize,
    look: Look,
}

impl Line {
    pub fn new(max: usize, look: Look) -> Line {
        Line {
            text: String::new(),
            used: 0,
            max,
            look,
        }
    }

    pub fn room(&self) -> usize {
        self.max - self.used
    }

    pub fn under_cursor(&mut self) {
        self.look = Look::Cursor {
            color: self.look == Look::Color,
        };
    }

    /// The filled part of a bar.
    pub fn put_bar(&mut self, color: BarColor, text: &str) -> &mut Line {
        // A reversed cell shows its background color as the text color. A plain color would
        // be lost there: the bar would look like a hole in the row.
        let (sgr, reversed) = match color {
            BarColor::Size => ("35", "45"),
            BarColor::Faint => ("2", "100"),
            BarColor::Freed => ("32", "42"),
        };
        match self.look {
            Look::Cursor { .. } => self.put(reversed, text),
            _ => self.put(sgr, text),
        }
    }

    /// Add text in a style (SGR codes such as "1;36"), cut off where the line ends.
    pub fn put(&mut self, sgr: &str, text: &str) -> &mut Line {
        let text = trunc_right(&printable(text), self.room());
        if text.is_empty() {
            return self;
        }
        self.used += width(&text);
        let mut codes: Vec<&str> = sgr
            .split(';')
            .filter(|c| match self.look {
                Look::Color => !c.is_empty(),
                Look::Mono => matches!(*c, "1" | "2"),
                Look::Cursor { color } => *c == "1" || (color && matches!(*c, "42" | "45" | "100")),
            })
            .collect();
        if matches!(self.look, Look::Cursor { .. }) {
            codes.push("7");
        }
        if codes.is_empty() {
            self.text.push_str(&text);
        } else {
            self.text
                .push_str(&format!("\x1b[{}m{text}\x1b[0m", codes.join(";")));
        }
        self
    }
}

/// Folder names may hold anything. Characters that could steer the terminal are replaced.
pub fn printable(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '�',
            c if c.is_control() => '�',
            c => c,
        })
        .collect()
}

/// How many terminal columns a character takes.
pub fn char_width(c: char) -> usize {
    match c as u32 {
        // combining marks (macOS likes "o" + "¨"), joiners and variation selectors
        0x300..=0x36f | 0x200b..=0x200d | 0x20d0..=0x20ff | 0xfe00..=0xfe0f => 0,
        // East Asian wide and emoji
        0x1100..=0x115f
        | 0x2e80..=0x303e
        | 0x3041..=0xa4cf
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x1f300..=0x1f64f
        | 0x1f680..=0x1f6ff
        | 0x1f900..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

pub fn width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// The start of `s`, at most `w` columns wide.
pub fn trunc_right(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    let mut left = w.saturating_sub(1);
    let mut out: String = s
        .chars()
        .take_while(|&c| {
            let fits = char_width(c) <= left;
            left = left.saturating_sub(char_width(c));
            fits
        })
        .collect();
    if w > 0 {
        out.push('…');
    }
    out
}

/// The end of `s`, at most `w` columns wide.
pub fn trunc_left(s: &str, w: usize) -> String {
    if width(s) <= w {
        return s.to_string();
    }
    let mut left = w.saturating_sub(1);
    let mut from = s.len();
    for (i, c) in s.char_indices().rev() {
        if char_width(c) > left {
            break;
        }
        left -= char_width(c);
        from = i;
    }
    format!("{}{}", if w > 0 { "…" } else { "" }, &s[from..])
}

/// A bar of `part` out of `whole` in `w` columns: the filled part, and the columns left.
pub fn bar(part: u64, whole: u64, w: usize) -> (String, usize) {
    let eighths = match whole {
        0 => 0,
        _ => (part.min(whole) as f64 / whole as f64 * (w * 8) as f64).round() as usize,
    };
    let eighths = eighths.max((part > 0 && w > 0) as usize); // something is never nothing
    let mut s = "█".repeat(eighths / 8);
    if eighths % 8 > 0 {
        s.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths % 8 - 1]);
    }
    (s, w - eighths.div_ceil(8))
}

/// One key press.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Delete,
    Esc,
    Char(char),
}

pub fn parse_keys(mut bytes: &[u8]) -> Vec<Key> {
    const SEQUENCES: &[(&[u8], Key)] = &[
        (b"\x1b[A", Key::Up),
        (b"\x1bOA", Key::Up),
        (b"\x1b[B", Key::Down),
        (b"\x1bOB", Key::Down),
        (b"\x1b[C", Key::Right),
        (b"\x1bOC", Key::Right),
        (b"\x1b[D", Key::Left),
        (b"\x1bOD", Key::Left),
        (b"\x1b[5~", Key::PageUp),
        (b"\x1b[6~", Key::PageDown),
        (b"\x1b[H", Key::Home),
        (b"\x1bOH", Key::Home),
        (b"\x1b[1~", Key::Home),
        (b"\x1b[F", Key::End),
        (b"\x1bOF", Key::End),
        (b"\x1b[4~", Key::End),
        (b"\x1b[3~", Key::Delete),
    ];
    let mut keys = Vec::new();
    while let Some(&first) = bytes.first() {
        let used = if let Some((seq, key)) = SEQUENCES.iter().find(|s| bytes.starts_with(s.0)) {
            keys.push(*key);
            seq.len()
        } else if first == 0x1b {
            if bytes.len() == 1 {
                keys.push(Key::Esc);
            }
            bytes.len() // an escape sequence we do not know: swallow it
        } else {
            let len = match first {
                0xf0.. => 4,
                0xe0.. => 3,
                0xc0.. => 2,
                _ => 1,
            }
            .min(bytes.len());
            if let Ok(s) = std::str::from_utf8(&bytes[..len]) {
                keys.extend(s.chars().map(Key::Char));
            }
            len
        };
        bytes = &bytes[used..];
    }
    keys
}

pub fn stty(args: &[&str]) -> Option<String> {
    let out = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
