//! The prompt editor.

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    style::Style,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::text::{Row, wrap};

#[derive(Default)]
pub struct Composer {
    pub text: String,
    /// Byte offset, always on a character boundary.
    cursor: usize,
    history: Vec<String>,
    /// Position in the history and the draft to come back to.
    recall: Option<(usize, String)>,
}

impl Composer {
    /// Whether no movement goes further left, as in an empty prompt.
    pub fn at_start(&self) -> bool {
        self.cursor == 0
    }

    pub fn set(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.recall = None;
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        text
    }

    /// Make sure ↑ can bring this back.
    pub fn remember(&mut self, text: &str) {
        if !self.history.iter().any(|h| h == text) {
            self.history.push(text.to_owned());
        }
    }

    /// Handle an editing key. True if it typed a character.
    pub fn key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let (head, tail) = self.text.split_at(self.cursor);
        match k.code {
            // Held down, they move through the prompt. Bringing back another takes a new press.
            KeyCode::Up if k.kind == KeyEventKind::Repeat && !head.contains('\n') => {}
            KeyCode::Down if k.kind == KeyEventKind::Repeat && !tail.contains('\n') => {}
            KeyCode::Enter => self.insert("\n"),
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Backspace if alt || ctrl => self.delete(Composer::word_left),
            KeyCode::Backspace => self.delete(Composer::back),
            KeyCode::Delete => self.delete(Composer::right),
            KeyCode::Char('w') if ctrl => self.delete(Composer::word_left),
            KeyCode::Char('u') if ctrl => self.delete(Composer::home),
            KeyCode::Char('k') if ctrl => self.delete(Composer::end),
            KeyCode::Char('d') if ctrl => self.delete(Composer::right),
            KeyCode::Char('a') if ctrl => self.home(),
            KeyCode::Char('e') if ctrl => self.end(),
            KeyCode::Left if alt || ctrl => self.word_left(),
            KeyCode::Right if alt || ctrl => self.word_right(),
            KeyCode::Char('b') if alt => self.word_left(),
            KeyCode::Char('f') if alt => self.word_right(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            KeyCode::Up => self.up(),
            KeyCode::Down => self.down(),
            KeyCode::Char(c) if !ctrl && !alt => {
                self.insert(c.encode_utf8(&mut [0; 4]));
                return true;
            }
            _ => {}
        }
        false
    }

    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn before(&self) -> usize {
        self.text[..self.cursor].graphemes(true).next_back().map_or(0, str::len)
    }

    pub fn left(&mut self) {
        self.cursor -= self.before();
    }

    /// Left by one character, or over a whole `[image 1]`.
    fn back(&mut self) {
        let head = &self.text[..self.cursor];
        let image = head.rfind("[image ").filter(|i| {
            let number = head[i + 7..].strip_suffix(']');
            number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        match image {
            Some(start) => self.cursor = start,
            None => self.left(),
        }
    }

    /// What was typed so far after an `@`, with the cursor at its end.
    pub fn mention(&self) -> Option<&str> {
        let (head, tail) = self.text.split_at(self.cursor);
        let word = head.rsplit(char::is_whitespace).next()?;
        let ends = tail.chars().next().is_none_or(char::is_whitespace);
        word.strip_prefix('@').filter(|_| ends && !self.text.starts_with(':'))
    }

    /// Replace the word at the cursor.
    pub fn complete(&mut self, word: &str) {
        self.delete(Composer::word_left);
        self.insert(word);
    }

    pub fn right(&mut self) {
        self.cursor += self.text[self.cursor..].graphemes(true).next().map_or(0, str::len);
    }

    pub fn word_left(&mut self) {
        let head = self.text[..self.cursor].trim_end();
        self.cursor =
            head.rfind(char::is_whitespace).map_or(0, |i| i + head[i..].chars().next().map_or(0, char::len_utf8));
    }

    pub fn word_right(&mut self) {
        let tail = &self.text[self.cursor..];
        let skip = tail.len() - tail.trim_start().len();
        self.cursor += skip + tail[skip..].find(char::is_whitespace).unwrap_or(tail.len() - skip);
    }

    pub fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
    }

    pub fn end(&mut self) {
        self.cursor += self.text[self.cursor..].find('\n').unwrap_or(self.text.len() - self.cursor);
    }

    /// Delete whatever a movement passes over.
    pub fn delete(&mut self, movement: fn(&mut Self)) {
        let from = self.cursor;
        movement(self);
        let (a, b) = (from.min(self.cursor), from.max(self.cursor));
        self.text.replace_range(a..b, "");
        self.cursor = a;
    }

    pub fn up(&mut self) {
        let line = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        if line == 0 {
            let at = self.recall.as_ref().map_or(self.history.len(), |r| r.0);
            if at > 0 {
                let draft = self.recall.take().map_or_else(|| self.text.clone(), |r| r.1);
                self.set(self.history[at - 1].clone());
                self.recall = Some((at - 1, draft));
            }
            return;
        }
        let column = self.text[line..self.cursor].chars().count();
        self.cursor = line - 1;
        self.home();
        self.advance(column);
    }

    pub fn down(&mut self) {
        let line = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let column = self.text[line..self.cursor].chars().count();
        if let Some(next) = self.text[self.cursor..].find('\n') {
            self.cursor += next + 1;
            self.advance(column);
        } else if let Some((at, draft)) = self.recall.take() {
            if let Some(next) = self.history.get(at + 1).cloned() {
                self.set(next);
                self.recall = Some((at + 1, draft));
            } else {
                self.set(draft);
            }
        }
    }

    fn advance(&mut self, column: usize) {
        for c in self.text[self.cursor..].chars().take(column).take_while(|c| *c != '\n').collect::<Vec<_>>() {
            self.cursor += c.len_utf8();
        }
    }

    /// Rows for a width, and the cursor's column and row.
    pub fn layout(&self, width: usize) -> (Vec<Row>, (usize, usize)) {
        let (mut rows, mut at, mut start) = (Vec::new(), (0, 0), 0);
        for line in self.text.split('\n') {
            for row in wrap(&vec![(line.replace('\t', " "), Style::new())], width, true) {
                let text: String = row.spans.iter().map(|(s, _)| s.as_str()).collect();
                // A space that became a line break isn't in either row.
                start += row.join.map_or(0, str::len);
                if let Some(passed) = self.cursor.checked_sub(start) {
                    at = (text[..passed.min(text.len())].width(), rows.len());
                }
                start += text.len();
                rows.push(row);
            }
            start += 1;
        }
        // Past the end of a full last row.
        if at.0 >= width && self.cursor == self.text.len() {
            at = (0, rows.len());
            rows.push(Row::default());
        }
        (rows, at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_up_or_down_stops_at_the_edge_of_the_prompt() {
        let mut c = Composer::default();
        let press = |c: &mut Composer, code, kind| c.key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
        c.insert("old");
        c.take();
        c.insert("one\ntwo\nthree");
        (0..9).for_each(|_| _ = press(&mut c, KeyCode::Up, KeyEventKind::Repeat));
        assert_eq!((c.text.as_str(), c.cursor), ("one\ntwo\nthree", 3));
        press(&mut c, KeyCode::Up, KeyEventKind::Press);
        assert_eq!(c.text, "old");
        press(&mut c, KeyCode::Down, KeyEventKind::Repeat);
        assert_eq!(c.text, "old");
        press(&mut c, KeyCode::Down, KeyEventKind::Press);
        assert_eq!(c.text, "one\ntwo\nthree");
    }

    #[test]
    fn edits_moves_and_recalls() {
        let mut c = Composer::default();
        c.insert("first é👍🏽");
        c.delete(Composer::left);
        c.delete(Composer::left);
        assert_eq!(c.take(), "first ");
        c.insert("two words");
        c.delete(Composer::word_left);
        assert_eq!(c.text, "two ");
        c.up();
        assert_eq!(c.text, "first ");
        c.down();
        assert_eq!(c.text, "two ");
        c.set("ab\ncdef".into());
        c.up();
        c.insert("X");
        assert_eq!(c.text, "abX\ncdef");
        c.down();
        c.insert("Y");
        assert_eq!(c.text, "abX\ncdeYf");
    }

    #[test]
    fn cursor_wraps_with_the_text() {
        let mut c = Composer::default();
        c.insert("abcd");
        assert_eq!(c.layout(4).1, (0, 1));
        c.left();
        assert_eq!(c.layout(4).1, (3, 0));
    }

    #[test]
    fn words_move_to_the_next_row_whole_and_the_cursor_follows() {
        let mut c = Composer::default();
        c.insert("one two\nthree é👍🏽 abcdefghij");
        let shown = |c: &Composer| {
            let (rows, at) = c.layout(6);
            let rows = rows.iter().map(|r| r.spans.iter().map(|(s, _)| s.as_str()).collect::<String>());
            (rows.collect::<Vec<_>>(), at)
        };
        assert_eq!(shown(&c), (["one", "two", "three", "é👍🏽", "abcdef", "ghij"].map(String::from).to_vec(), (4, 5)));
        // Every step back lands on the character it is before.
        let mut seen = Vec::new();
        while c.cursor > 0 {
            seen.push(shown(&c).1);
            c.left();
        }
        seen.reverse();
        assert_eq!(seen[..8], [(1, 0), (2, 0), (3, 0), (0, 1), (1, 1), (2, 1), (3, 1), (0, 2)]);
        assert!(seen.is_sorted_by_key(|(x, y)| (*y, *x)) && seen.windows(2).all(|w| w[0] != w[1]));
    }
}
