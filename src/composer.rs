//! The prompt editor.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Position, Rect},
    style::{Modifier, Style},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::text::{Row, wrap};

/// How soon a second click must follow to select a word.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct Composer {
    pub text: String,
    /// Byte offset, always on a character boundary.
    cursor: usize,
    /// The other end of the selection, if there is one.
    anchor: Option<usize>,
    /// What the mouse button went down on, while it is held.
    pressed: Option<Range<usize>>,
    clicked: Option<(Position, Instant)>,
    /// Where the text was last drawn, the first row shown there, and how many rows there are.
    area: Rect,
    top: usize,
    rows: usize,
    /// Whether the wheel has moved the view, so that it doesn't follow the cursor.
    wheeled: bool,
    history: Vec<String>,
    /// Position in the history and the draft to come back to.
    recall: Option<(usize, String)>,
}

impl Composer {
    /// Whether no movement goes further left, as in an empty prompt.
    pub fn at_start(&self) -> bool {
        self.cursor == 0 && self.selection().is_none()
    }

    pub fn set(&mut self, text: String) {
        self.let_go();
        self.wheeled = false;
        self.cursor = text.len();
        self.text = text;
    }

    pub fn take(&mut self) -> String {
        self.recall = None;
        let text = std::mem::take(&mut self.text);
        self.set(String::new());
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
        let moves = matches!(
            k.code,
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End
        );
        let extends = moves && k.modifiers.contains(KeyModifiers::SHIFT);
        if extends {
            self.anchor.get_or_insert(self.cursor);
        }
        let selected = self.selection().filter(|_| !extends);
        self.pressed = None;
        self.wheeled = false;
        let (head, tail) = self.text.split_at(self.cursor);
        match k.code {
            // A selection never reaches into another prompt.
            KeyCode::Up if extends && !head.contains('\n') => self.cursor = 0,
            KeyCode::Down if extends && !tail.contains('\n') => self.cursor = self.text.len(),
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
            KeyCode::Left => match selected {
                Some(s) => self.cursor = s.start,
                None => self.left(),
            },
            KeyCode::Right => match selected {
                Some(s) => self.cursor = s.end,
                None => self.right(),
            },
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
        if !extends {
            self.anchor = None;
        }
        false
    }

    /// Type or paste, in place of the selection.
    pub fn insert(&mut self, s: &str) {
        self.replace(self.selection().unwrap_or(self.cursor..self.cursor), s);
    }

    fn replace(&mut self, range: Range<usize>, s: &str) {
        self.let_go();
        self.wheeled = false;
        self.cursor = range.start + s.len();
        self.text.replace_range(range, s);
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor.filter(|a| *a != self.cursor)?;
        Some(anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    /// Select nothing, and forget a mouse button that is still down.
    pub fn let_go(&mut self) {
        (self.anchor, self.pressed) = (None, None);
    }

    /// The button goes down: place the cursor, or select a word on a second click.
    /// False if that isn't on the text.
    pub fn press(&mut self, at: Position) -> bool {
        if !self.area.contains(at) {
            return false;
        }
        self.let_go();
        self.wheeled = false;
        let mut on = self.under(at);
        self.cursor = on.start;
        let again = self.clicked.is_some_and(|(last, when)| last == at && when.elapsed() < DOUBLE_CLICK);
        self.clicked = Some((at, Instant::now()));
        if again && !on.is_empty() {
            let mut words = self.text.split_word_bound_indices().map(|(i, w)| i..i + w.len());
            if let Some(word) = words.find(|w| w.contains(&on.start)) {
                (self.anchor, self.cursor) = (Some(word.start), word.end);
                on = word;
            }
        }
        self.pressed = Some(on);
        true
    }

    /// Select from where the button went down. False if that wasn't here.
    pub fn drag(&mut self, at: Position) -> bool {
        let Some(from) = self.pressed.clone() else { return false };
        let to = self.under(at);
        // As in the conversation, both ends are part of the selection.
        if to != from || self.anchor.is_some() {
            // The next click is a new one, even in the same place.
            self.clicked = None;
            let back = to.start < from.start;
            self.anchor = Some(if back { from.end } else { from.start });
            self.cursor = if back { to.start } else { to.end.max(from.end) };
            self.wheeled = false;
        }
        true
    }

    /// The button comes up. The text to copy, if it selected any.
    pub fn release(&mut self) -> Option<String> {
        self.pressed.take()?;
        Some(self.text[self.selection()?].to_owned()).filter(|t| !t.trim().is_empty())
    }

    /// Scroll the text. False if the pointer isn't on it, or all of it shows.
    pub fn wheel(&mut self, at: Position, by: isize) -> bool {
        let hidden = self.rows.saturating_sub(self.area.height.into());
        if !self.area.contains(at) || hidden == 0 {
            return false;
        }
        self.top = self.top.saturating_add_signed(by).min(hidden);
        self.wheeled = true;
        true
    }

    /// Note where the text is drawn, and return the first row to show. `cursor` is the row it is on.
    pub fn show(&mut self, area: Rect, rows: usize, cursor: usize) -> usize {
        let height = usize::from(area.height);
        if !self.wheeled {
            self.top = self.top.min(cursor).max((cursor + 1).saturating_sub(height));
        }
        self.top = self.top.min(rows.saturating_sub(height));
        (self.area, self.rows) = (area, rows);
        self.top
    }

    /// The character drawn at a place, or the end of its row. Above or below the box is
    /// the next row out of view, so that dragging there scrolls.
    fn under(&self, at: Position) -> Range<usize> {
        let rows = self.wrapped(self.area.width.into());
        let row = match at.y.checked_sub(self.area.y) {
            Some(y) => self.top + usize::from(y.min(self.area.height)),
            None => self.top.saturating_sub(1),
        };
        let (start, row) = &rows[row.min(rows.len() - 1)];
        let (mut start, mut right) = (*start, 0);
        let column = usize::from(at.x.saturating_sub(self.area.x));
        for g in row.spans.iter().flat_map(|(s, _)| s.graphemes(true)) {
            right += g.width();
            if column < right {
                return start..start + g.len();
            }
            start += g.len();
        }
        start..start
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
        self.let_go();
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

    /// Delete the selection, or else whatever a movement passes over.
    pub fn delete(&mut self, movement: fn(&mut Self)) {
        let range = self.selection().unwrap_or_else(|| {
            let from = self.cursor;
            movement(self);
            from.min(self.cursor)..from.max(self.cursor)
        });
        self.replace(range, "");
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

    /// Rows for a width, each with where it starts in the text.
    fn wrapped(&self, width: usize) -> Vec<(usize, Row)> {
        let (mut rows, mut start) = (Vec::new(), 0);
        for line in self.text.split('\n') {
            for row in wrap(&vec![(line.replace('\t', " "), Style::new())], width, true) {
                // A space that became a line break isn't in either row.
                start += row.join.map_or(0, str::len);
                let len: usize = row.spans.iter().map(|(s, _)| s.len()).sum();
                rows.push((start, row));
                start += len;
            }
            start += 1;
        }
        // Room for the cursor after a full last row, wherever it is now, so that the box
        // keeps its height while the mouse moves it.
        if rows.last().is_some_and(|(_, row)| row.content.end >= width) {
            rows.push((self.text.len(), Row::default()));
        }
        rows
    }

    /// Rows for a width with the selection marked, and the cursor's column and row.
    pub fn layout(&self, width: usize) -> (Vec<Row>, (usize, usize)) {
        let (mut rows, mut at) = (Vec::new(), (0, 0));
        let selected = self.selection().unwrap_or_default();
        for (start, mut row) in self.wrapped(width) {
            let text: String = row.spans.iter().map(|(s, _)| s.as_str()).collect();
            if let Some(passed) = self.cursor.checked_sub(start) {
                at = (text[..passed.min(text.len())].width(), rows.len());
            }
            let [from, to] = [selected.start, selected.end].map(|end| end.saturating_sub(start).min(text.len()));
            if from < to {
                let marked = Style::new().add_modifier(Modifier::REVERSED);
                let parts = [(&text[..from], Style::new()), (&text[from..to], marked), (&text[to..], Style::new())];
                row.spans = parts.map(|(s, style)| (s.to_owned(), style)).to_vec();
            }
            rows.push(row);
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

    fn key(c: &mut Composer, code: KeyCode, modifiers: KeyModifiers) {
        c.key(KeyEvent::new(code, modifiers));
    }

    /// Draw at the top left. Returns the rows in view.
    fn show(c: &mut Composer, width: u16, height: u16) -> Vec<String> {
        let (rows, (_, cursor)) = c.layout(width.into());
        let top = c.show(Rect::new(0, 0, width, height), rows.len(), cursor);
        let text = rows.iter().map(|r| r.spans.iter().map(|(s, _)| s.as_str()).collect());
        text.skip(top).take(height.into()).collect()
    }

    fn drag(c: &mut Composer, from: (u16, u16), to: (u16, u16)) -> Option<String> {
        c.press(from.into());
        c.drag(to.into());
        c.release()
    }

    #[test]
    fn a_click_lands_on_the_character_drawn_there() {
        let mut c = Composer::default();
        c.insert("one two\nthr\tee 漢字é👍🏽 abcdefgh\n\nabcdef");
        show(&mut c, 6, 20);
        for (text, x, y) in [
            ("one", 0, 0),
            ("e two", 2, 0),
            (" two", 5, 0),
            ("two", 0, 1),
            ("\nthr", 5, 1),
            ("\tee", 3, 2),
            ("漢", 0, 3),
            ("漢", 1, 3),
            ("字", 2, 3),
            ("é👍🏽", 4, 3),
            ("👍🏽 abc", 1, 4),
            (" abc", 2, 4),
            ("abcdefgh", 0, 5),
            ("fgh", 5, 5),
            ("h\n\n", 1, 6),
            ("\nabcdef", 4, 7),
            ("f", 5, 8),
            ("", 0, 9),
        ] {
            assert!(c.press((x, y).into()));
            let rest = &c.text[c.cursor..];
            assert!(rest.starts_with(text) && (!text.is_empty() || rest.is_empty()), "{x} {y}: {rest:?}");
        }
        assert!(!c.press((6, 0).into()) && !c.press((0, 20).into()), "beside the text");
        c.set(String::new());
        show(&mut c, 6, 1);
        assert!(c.press((3, 0).into()) && c.at_start());
    }

    #[test]
    fn dragging_copies_the_original_text_either_way() {
        let mut c = Composer::default();
        let text = "one two\tthree 漢字 abcdefghijkl\nend";
        c.insert(text);
        let last = (2, show(&mut c, 6, 20).len() as u16 - 1);
        assert_eq!(drag(&mut c, (0, 0), last).as_deref(), Some(text));
        assert_eq!(drag(&mut c, last, (0, 0)).as_deref(), Some(text));
        assert_eq!(drag(&mut c, (1, 0), (2, 0)).as_deref(), Some("ne"), "both ends are in it");
        assert_eq!(drag(&mut c, (1, 0), (1, 0)), None, "a click copies nothing");
        assert_eq!(c.release(), None, "nor does a button that went down elsewhere");
        let marked = |c: &Composer| {
            let spans = c.layout(6).0.into_iter().flat_map(|r| r.spans);
            spans.filter(|(_, s)| *s != Style::new()).map(|(s, _)| s).collect::<Vec<_>>()
        };
        assert!(marked(&c).is_empty());
        drag(&mut c, (2, 0), (0, 1));
        assert_eq!(marked(&c), ["e", "t"]);
    }

    #[test]
    fn typing_pasting_and_deleting_replace_the_selection() {
        type Edit = fn(&mut Composer);
        let edits: [(Edit, &str); 4] = [
            (|c| key(c, KeyCode::Char('X'), KeyModifiers::NONE), "aXe"),
            (|c| c.insert("X\nY"), "aX\nYe"),
            (|c| key(c, KeyCode::Backspace, KeyModifiers::NONE), "ae"),
            (|c| key(c, KeyCode::Char('w'), KeyModifiers::CONTROL), "ae"),
        ];
        for (edit, left) in edits {
            let mut c = Composer::default();
            c.insert("abcde");
            show(&mut c, 9, 1);
            drag(&mut c, (3, 0), (1, 0));
            edit(&mut c);
            assert_eq!((c.text.as_str(), c.selection(), c.cursor), (left, None, left.len() - 1));
        }
        // The text can change while the button is down.
        let mut c = Composer::default();
        c.insert("abcde");
        show(&mut c, 9, 1);
        c.press((4, 0).into());
        c.set("é".into());
        assert!(!c.drag((0, 0).into()) && c.release().is_none());
    }

    #[test]
    fn a_double_click_selects_a_word_and_a_drag_goes_on_from_it() {
        let mut c = Composer::default();
        c.insert("see foo_bar, ok");
        show(&mut c, 20, 1);
        c.press((6, 0).into());
        assert_eq!(c.release(), None);
        c.press((6, 0).into());
        assert_eq!(c.release().as_deref(), Some("foo_bar"));
        c.press((6, 0).into());
        c.drag((1, 0).into());
        assert_eq!(c.release().as_deref(), Some("ee foo_bar"));
        // Past the end there is no word.
        (0..2).for_each(|_| _ = c.press((18, 0).into()));
        assert_eq!((c.release(), c.cursor), (None, c.text.len()));
    }

    #[test]
    fn shift_and_an_arrow_extend_the_selection_but_never_leave_the_prompt() {
        let mut c = Composer::default();
        c.insert("old");
        c.take();
        c.insert("one\ntwo");
        let selected = |c: &Composer| c.selection().map(|s| c.text[s].to_owned());
        (0..2).for_each(|_| key(&mut c, KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(selected(&c).as_deref(), Some("wo"));
        (0..3).for_each(|_| key(&mut c, KeyCode::Up, KeyModifiers::SHIFT));
        assert_eq!(selected(&c).as_deref(), Some("one\ntwo"));
        assert!(!c.at_start(), "← drops the selection before it opens the grid");
        key(&mut c, KeyCode::Left, KeyModifiers::NONE);
        assert!(c.at_start() && c.selection().is_none());
        (0..3).for_each(|_| key(&mut c, KeyCode::Down, KeyModifiers::SHIFT));
        assert_eq!(selected(&c).as_deref(), Some("one\ntwo"));
        key(&mut c, KeyCode::Right, KeyModifiers::NONE);
        assert_eq!((c.cursor, c.selection()), (7, None));
    }

    #[test]
    fn the_wheel_and_a_drag_scroll_a_tall_prompt_but_a_click_does_not() {
        let mut c = Composer::default();
        c.insert("a\nb\nc\nd\ne\nf");
        assert_eq!(show(&mut c, 9, 3), ["d", "e", "f"]);
        assert!(c.wheel((0, 0).into(), -2) && !c.wheel((0, 3).into(), -2));
        assert_eq!(show(&mut c, 9, 3), ["b", "c", "d"]);
        c.press((0, 1).into());
        assert_eq!((show(&mut c, 9, 3).concat().as_str(), &c.text[c.cursor..]), ("bcd", "c\nd\ne\nf"));
        for _ in 0..5 {
            c.drag((0, 9).into());
            show(&mut c, 9, 3);
        }
        assert_eq!(show(&mut c, 9, 3), ["d", "e", "f"]);
        assert_eq!(c.release().as_deref(), Some("c\nd\ne\nf"));
        c.wheel((0, 0).into(), -99);
        assert_eq!(show(&mut c, 9, 3), ["a", "b", "c"]);
        key(&mut c, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(show(&mut c, 9, 3), ["d", "e", "f"], "a key shows the cursor");
        show(&mut c, 9, 9);
        assert!(!c.wheel((0, 0).into(), 1), "all of it shows");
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
