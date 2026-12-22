//! Full-screen review: read a plan, comment on its lines, send every comment at once.

use std::time::{Duration, Instant};

use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    style::{Color, Modifier, Style},
};
use similar::{DiffOp, TextDiff};

use crate::{
    composer::Composer,
    text::{Row, clean, dim, plain, wrap},
};

/// Keys typed as a plan opens were meant for the prompt.
const SETTLE: Duration = Duration::from_millis(500);

/// How long the second press of approve counts for.
const CONFIRM: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Origin {
    /// The agent is waiting on an approval request.
    Approval,
    /// The agent wrote a plan file and ended its turn.
    File,
    /// Something the user chose to comment on.
    Other,
}

/// A row and the source line it belongs to.
type Line = (Row, Option<usize>);

struct Comment {
    from: usize,
    to: usize,
    /// The lines as they were when commented on, and the heading above them.
    quote: String,
    heading: String,
    text: String,
}

pub struct Review {
    pub origin: Origin,
    pub name: String,
    original: String,
    source: String,
    cursor: usize,
    anchor: Option<usize>,
    comments: Vec<Comment>,
    /// The comment being written, and the lines it is about.
    draft: Option<(Composer, usize, usize)>,
    pub scroll: usize,
    /// Move the view to the cursor on the next draw.
    follow: bool,
    /// When approve was first pressed. A second press only counts for a moment.
    approve_armed: Option<Instant>,
    ready: Instant,
}

#[derive(PartialEq, Debug)]
pub enum Verdict {
    Open,
    Close,
    Send(String),
    Approve,
    Edit(String),
    Say(String),
}

/// Mark every line as quoted, so that an `@path` the agent wrote never attaches a file.
fn quoted(text: &str) -> String {
    text.split('\n').map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n")
}

impl Review {
    pub fn new(origin: Origin, name: String, source: String) -> Self {
        Self {
            origin,
            name,
            original: source.clone(),
            source,
            cursor: 0,
            anchor: None,
            comments: Vec::new(),
            draft: None,
            scroll: 0,
            follow: true,
            approve_armed: None,
            ready: Instant::now() + if origin == Origin::Other { Duration::ZERO } else { SETTLE },
        }
    }

    pub fn is_about(&self, source: &str) -> bool {
        self.original == source
    }

    pub fn unsent(&self) -> bool {
        !self.comments.is_empty() || self.source != self.original
    }

    /// What the user has written here: the message it would send, and a comment not saved yet.
    pub fn written(&self) -> impl Iterator<Item = String> {
        let draft = self.draft.as_ref().map(|(comment, ..)| comment.text.clone());
        self.message().into_iter().chain(draft)
    }

    /// Actions for the footer: key and label.
    pub fn actions(&self) -> Vec<(char, &'static str)> {
        if self.draft.is_some() {
            return Vec::new();
        }
        let mut list = vec![('c', "comment"), ('s', "send"), ('v', "select"), ('d', "delete"), ('e', "edit")];
        if self.origin != Origin::Other {
            list.insert(2, ('a', "approve"));
        }
        list
    }

    /// Whether one more press approves.
    pub fn armed(&self) -> bool {
        self.approve_armed.is_some_and(|t| t.elapsed() < CONFIRM)
    }

    /// Ignore keys and buttons for a moment: the user is only now seeing this.
    pub fn unsettle(&mut self) {
        self.approve_armed = None;
        if self.origin != Origin::Other {
            self.ready = Instant::now() + SETTLE;
        }
    }

    /// False while what the user does may still be meant for something else. Each such try restarts the wait.
    pub fn settled(&mut self) -> bool {
        let now = Instant::now();
        if now < self.ready {
            self.ready = now + SETTLE;
            return false;
        }
        true
    }

    pub fn status(&self) -> String {
        if self.armed() {
            let without = if self.unsent() { " without your comments" } else { "" };
            return format!("Press a again within 5 seconds to approve{without}");
        }
        match (&self.draft, self.comments.len(), self.source != self.original) {
            (Some(_), ..) => "enter saves · shift+enter new line · esc discards".into(),
            (_, 0, false) => "esc closes".into(),
            (_, n, edited) => {
                format!(
                    "{n} comment{}{} · esc keeps them for later",
                    if n == 1 { "" } else { "s" },
                    if edited { ", edited" } else { "" }
                )
            }
        }
    }

    pub fn key(&mut self, k: KeyEvent) -> Verdict {
        if let Some((mut composer, from, to)) = self.draft.take() {
            self.follow = true;
            match k.code {
                KeyCode::Esc => return Verdict::Open,
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                    self.save(from, to, composer.take());
                    return Verdict::Open;
                }
                _ => composer.key(k),
            };
            self.draft = Some((composer, from, to));
            return Verdict::Open;
        }
        if !self.settled() {
            return Verdict::Open;
        }
        if k.code != KeyCode::Char('a') {
            self.approve_armed = None;
        }
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.go(self.cursor.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.go(self.cursor + 1),
            KeyCode::PageUp => self.go(self.cursor.saturating_sub(20)),
            KeyCode::PageDown => self.go(self.cursor + 20),
            KeyCode::Home => self.go(0),
            KeyCode::End => self.go(usize::MAX),
            KeyCode::Esc if self.anchor.is_some() => self.anchor = None,
            KeyCode::Esc | KeyCode::Char('q') => return Verdict::Close,
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => return self.act(c),
            _ => {}
        }
        Verdict::Open
    }

    pub fn paste(&mut self, text: &str) {
        if let Some((composer, ..)) = &mut self.draft {
            composer.insert(text);
            self.follow = true;
        }
    }

    /// A footer action, by key or click.
    pub fn act(&mut self, key: char) -> Verdict {
        if self.draft.is_some() {
            return Verdict::Open;
        }
        let armed = self.armed();
        self.approve_armed = None;
        match key {
            'v' => self.anchor = if self.anchor.is_some() { None } else { Some(self.cursor) },
            'c' => self.comment(),
            'd' => match self.at_cursor() {
                Some(i) => {
                    self.comments.remove(i);
                }
                None => return Verdict::Say("No comment on this line".into()),
            },
            'e' => return Verdict::Edit(self.source.clone()),
            's' => {
                return match self.message() {
                    Some(m) => Verdict::Send(m),
                    None => Verdict::Say("No comments yet. Press c to add one".into()),
                };
            }
            'a' if self.origin != Origin::Other => {
                // Approving an Approval opens the panel, which asks again. A File starts work at once.
                if (self.unsent() || self.origin == Origin::File) && !armed {
                    self.approve_armed = Some(Instant::now());
                    return Verdict::Open;
                }
                return Verdict::Approve;
            }
            _ => {}
        }
        Verdict::Open
    }

    fn lines(&self) -> Vec<&str> {
        self.source.split('\n').collect()
    }

    pub fn go(&mut self, line: usize) {
        self.cursor = line.min(self.lines().len() - 1);
        self.follow = true;
    }

    /// Mouse: press starts at a line, drag extends to one.
    pub fn point(&mut self, line: usize, drag: bool) {
        if self.draft.is_none() {
            if !drag {
                self.anchor = None;
            } else if self.anchor.is_none() && line != self.cursor {
                self.anchor = Some(self.cursor);
            }
            self.cursor = line;
        }
    }

    fn at_cursor(&self) -> Option<usize> {
        self.comments.iter().position(|c| (c.from..=c.to).contains(&self.cursor))
    }

    fn comment(&mut self) {
        let mut composer = Composer::default();
        let (from, to) = match (self.anchor.take(), self.at_cursor()) {
            (Some(a), _) => (a.min(self.cursor), a.max(self.cursor)),
            (None, Some(i)) => {
                composer.set(self.comments[i].text.clone());
                (self.comments[i].from, self.comments[i].to)
            }
            (None, None) => (self.cursor, self.cursor),
        };
        self.draft = Some((composer, from, to));
        self.follow = true;
    }

    fn save(&mut self, from: usize, to: usize, text: String) {
        if text.trim().is_empty() {
            return;
        }
        if let Some(c) = self.comments.iter_mut().find(|c| (c.from, c.to) == (from, to)) {
            c.text = text;
            return;
        }
        let lines = self.lines();
        let mut fenced = false;
        let mut heading = "";
        for line in &lines[..from] {
            fenced ^= line.trim_start().starts_with("```");
            if !fenced && line.starts_with('#') {
                heading = line.trim_start_matches('#').trim();
            }
        }
        let comment = Comment { from, to, quote: lines[from..=to].join("\n"), heading: heading.to_owned(), text };
        self.comments.push(comment);
        self.comments.sort_by_key(|c| (c.from, c.to));
    }

    /// Take edited text, keeping each comment on the line it was about.
    pub fn edited(&mut self, text: &str) {
        let text = clean(text);
        let text = text.strip_suffix('\n').filter(|_| !self.source.ends_with('\n')).unwrap_or(&text).to_owned();
        let last = text.split('\n').count() - 1;
        let ops = TextDiff::from_lines(&self.source, &text).ops().to_vec();
        let moved = |line: usize| {
            let at = ops.iter().find(|op| op.old_range().contains(&line)).map_or(last, |op| match op {
                DiffOp::Equal { old_index, new_index, .. } => new_index + line - old_index,
                op => op.new_range().start + (line - op.old_range().start).min(op.new_range().len().saturating_sub(1)),
            });
            at.min(last)
        };
        for c in &mut self.comments {
            (c.from, c.to) = (moved(c.from), moved(c.to));
        }
        self.cursor = moved(self.cursor);
        self.anchor = None;
        self.source = text;
        self.follow = true;
    }

    /// Everything to send, or `None` if there is nothing.
    fn message(&self) -> Option<String> {
        if !self.unsent() {
            return None;
        }
        let mut out = format!("My comments on {}:\n", self.name);
        for (i, c) in self.comments.iter().enumerate() {
            let place = match c.heading.as_str() {
                "" => String::new(),
                heading => format!(" Under this heading:\n{}\n\nthese lines:", quoted(heading)),
            };
            let quote = quoted(&c.quote);
            out.push_str(&format!("\n{}.{place}\n{quote}\n\n{}\n", i + 1, c.text.trim()));
        }
        if self.source != self.original {
            let diff = TextDiff::from_lines(&self.original, &self.source);
            let diff = diff.unified_diff().context_radius(2).missing_newline_hint(false).to_string();
            let diff = quoted(&format!("~~~~~diff\n{}\n~~~~~", diff.trim_end()));
            out.push_str(&format!("\nI also edited the text directly:\n\n{diff}\n"));
        }
        if self.origin != Origin::Other {
            out.push_str("\nPlease update the plan and send it for my approval again before you start.");
        }
        Some(out)
    }

    /// Rows for the whole text, each with its source line, scrolled to the cursor if it moved.
    pub fn layout(&mut self, width: usize, height: usize) -> (Vec<Line>, Option<(usize, usize)>) {
        let lines = self.lines();
        let digits = lines.len().to_string().len();
        let gutter = digits + 3;
        let room = width.saturating_sub(gutter).max(4);
        let (low, high) = self.anchor.map_or((self.cursor, self.cursor), |a| (a.min(self.cursor), a.max(self.cursor)));
        let (mut rows, mut caret, mut at) = (Vec::new(), None, 0..0);
        let mut fenced = false;
        for (n, line) in lines.iter().enumerate() {
            let fence = line.trim_start().starts_with("```");
            let style = if fence || fenced {
                Style::new().fg(Color::Yellow)
            } else if line.starts_with('#') {
                Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            fenced ^= fence;
            let on = (low..=high).contains(&n);
            let mark = if on { "▌" } else { " " };
            let start = rows.len();
            for (i, mut row) in wrap(&vec![(line.replace('\t', "    "), style)], room, true).into_iter().enumerate() {
                let number = if i == 0 { format!("{:>digits$}", n + 1) } else { " ".repeat(digits) };
                let number_style = if on { Style::new().fg(Color::Cyan) } else { dim() };
                row.indent(vec![(mark.into(), Style::new().fg(Color::Cyan)), (format!("{number}  "), number_style)]);
                rows.push((row, Some(n)));
            }
            if n == self.cursor {
                at = start..rows.len();
            }
            let lead = |first: bool| {
                vec![(
                    format!("{}{}", " ".repeat(gutter), if first { "└ " } else { "  " }),
                    Style::new().fg(Color::Green),
                )]
            };
            let editing = self.draft.as_ref().filter(|d| d.2 == n);
            for c in self.comments.iter().filter(|c| c.to == n && editing.is_none_or(|d| (d.1, d.2) != (c.from, c.to)))
            {
                for (i, mut row) in plain(&c.text, Style::new().fg(Color::Green), room - 2).into_iter().enumerate() {
                    row.indent(lead(i == 0));
                    rows.push((row, Some(n)));
                }
            }
            if let Some((composer, ..)) = editing {
                let (typed, cursor) = composer.layout(room - 2);
                let start = rows.len();
                caret = Some((gutter + 2 + cursor.0, start + cursor.1));
                for (i, mut row) in typed.into_iter().enumerate() {
                    row.indent(lead(i == 0));
                    rows.push((row, None));
                }
                at = start + cursor.1..start + cursor.1 + 1;
            }
        }
        if std::mem::take(&mut self.follow) {
            self.scroll = self.scroll.min(at.start).max(at.end.saturating_sub(height));
        }
        self.scroll = self.scroll.min(rows.len().saturating_sub(height));
        let caret = caret.and_then(|(x, y)| Some((x, y.checked_sub(self.scroll).filter(|y| *y < height)?)));
        (rows, caret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "# Title\nintro\n## Steps\n1. build\n```\n# not a heading\n```\n2. ship";

    fn review(origin: Origin) -> Review {
        let mut r = Review::new(origin, "your plan".into(), PLAN.into());
        r.ready = Instant::now();
        r
    }

    fn press(r: &mut Review, code: KeyCode) -> Verdict {
        r.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn write(r: &mut Review, text: &str) {
        press(r, KeyCode::Char('c'));
        text.chars().for_each(|c| _ = press(r, KeyCode::Char(c)));
        press(r, KeyCode::Enter);
    }

    #[test]
    fn one_send_has_every_comment_with_its_lines_and_heading() {
        let mut r = review(Origin::Approval);
        r.go(7);
        write(&mut r, "ask first");
        r.go(0);
        press(&mut r, KeyCode::Char('v'));
        press(&mut r, KeyCode::Down);
        write(&mut r, "shorter, as said");
        let Verdict::Send(m) = press(&mut r, KeyCode::Char('s')) else { panic!() };
        assert!(m.contains("1.\n> # Title\n> intro\n\nshorter, as said\n"), "{m}");
        assert!(m.contains("2. Under this heading:\n> Steps\n\nthese lines:\n> 2. ship\n\nask first\n"), "{m}");
    }

    #[test]
    fn approving_takes_two_presses_close_together() {
        let mut r = review(Origin::File);
        write(&mut r, "x");
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Open);
        assert!(r.status().contains("without your comments"));
        press(&mut r, KeyCode::Down);
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Open, "any other key disarms it");
        r.approve_armed = Instant::now().checked_sub(CONFIRM);
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Open, "a late press starts over");
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Approve);
    }

    #[test]
    fn a_plan_file_never_starts_on_one_press() {
        let mut r = review(Origin::File);
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Open);
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Approve);
    }

    #[test]
    fn keys_meant_for_the_prompt_do_nothing_as_a_plan_opens() {
        let mut r = Review::new(Origin::File, "your plan".into(), PLAN.into());
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Open);
        assert_eq!(press(&mut r, KeyCode::Char('a')), Verdict::Open);
    }

    #[test]
    fn edits_keep_comments_on_their_lines_and_are_sent_as_a_diff() {
        let mut r = review(Origin::Approval);
        r.go(7);
        write(&mut r, "why");
        r.edited(&format!("new first line\n{PLAN}\n").replace("1. build", "1. test"));
        assert_eq!(r.lines()[r.comments[0].from], "2. ship");
        let Verdict::Send(m) = r.act('s') else { panic!() };
        assert!(
            m.contains("+new first line") && m.contains("> -1. build\n> +1. test") && m.contains("> 2. ship"),
            "{m}"
        );
        r.edited("");
        r.layout(40, 10);
    }
}
