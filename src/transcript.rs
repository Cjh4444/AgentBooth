//! The conversation: what agents and the user said, and how it is drawn.

use std::{collections::HashMap, ops::Range, sync::Arc};

use agent_client_protocol::v1::schema::{
    ContentBlock, PlanEntryStatus, SessionUpdate, ToolCallContent, ToolCallStatus, ToolCallUpdateFields,
};
use ratatui::style::{Color, Modifier, Style};
use similar::{ChangeTag, TextDiff};

use crate::{
    text::{Action, Row, clean, dim, markdown, one_line, plain, spans_width, wrap},
    thumb::{Thumb, strip},
};

const DIFF_PREVIEW: usize = 20;
const IMAGE_ROWS: usize = 16;

pub enum Item {
    User(String),
    /// Previews of what the message above it had attached.
    Images(Vec<Arc<Thumb>>),
    Agent(String),
    Thought(String),
    Tool(Tool),
    Todo(Vec<(PlanEntryStatus, String)>),
    Notice(String),
    Error(String),
}

pub struct Tool {
    /// The agent's internal name for the tool.
    name: Option<String>,
    title: String,
    status: ToolCallStatus,
    text: String,
    diffs: Vec<(String, String, String)>,
}

struct Entry {
    item: Item,
    open: bool,
    /// Rows for one width, dropped whenever the entry changes.
    rows: Option<(usize, Vec<Row>)>,
}

/// A position in the transcript: row, then column.
pub type Point = (usize, usize);

#[derive(Default)]
pub struct Transcript {
    entries: Vec<Entry>,
    tools: HashMap<String, usize>,
    width: usize,
}

fn block_text(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(t) => clean(&t.text),
        ContentBlock::Image(_) => "[image]".into(),
        ContentBlock::Audio(_) => "[audio]".into(),
        ContentBlock::ResourceLink(l) => format!("[{}]", one_line(&l.uri)),
        ContentBlock::Resource(_) => "[attached file]".into(),
        _ => "[unsupported content]".into(),
    }
}

impl Transcript {
    pub fn push(&mut self, item: Item) {
        self.entries.push(Entry { item, open: false, rows: None });
    }

    /// Put something else in the place of a message that wasn't sent after all, and of its images.
    pub fn replace(&mut self, index: usize, item: Item) {
        if let Some(Entry { item: Item::Images(images), rows, .. }) = self.entries.get_mut(index + 1) {
            images.clear();
            *rows = None;
        }
        if let Some(e) = self.entries.get_mut(index) {
            (e.item, e.rows) = (item, None);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.entries.iter().map(|e| &e.item)
    }

    pub fn toggle(&mut self, index: usize) {
        if let Some(e) = self.entries.get_mut(index) {
            e.open = !e.open;
            e.rows = None;
        }
    }

    /// Append streamed text to the last entry if it is the same kind.
    fn stream(&mut self, item: Item) {
        if let Some(last) = self.entries.last_mut() {
            match (&mut last.item, &item) {
                (Item::User(a), Item::User(b))
                | (Item::Agent(a), Item::Agent(b))
                | (Item::Thought(a), Item::Thought(b)) => {
                    a.push_str(b);
                    last.rows = None;
                    return;
                }
                _ => {}
            }
        }
        self.push(item);
    }

    /// Apply an update that changes the conversation. `replay` is true while an
    /// old session loads; only then do user messages come from the agent.
    pub fn apply(&mut self, update: SessionUpdate, replay: bool) {
        match update {
            SessionUpdate::UserMessageChunk(c) if replay => self.stream(Item::User(block_text(&c.content))),
            SessionUpdate::AgentMessageChunk(c) => self.stream(Item::Agent(block_text(&c.content))),
            SessionUpdate::AgentThoughtChunk(c) => self.stream(Item::Thought(block_text(&c.content))),
            SessionUpdate::ToolCall(c) => {
                let mut fields = ToolCallUpdateFields::new().title(c.title).status(c.status);
                fields.content = Some(c.content);
                fields.name = c.name;
                self.tool(c.tool_call_id.to_string(), fields);
            }
            SessionUpdate::ToolCallUpdate(u) => self.tool(u.tool_call_id.to_string(), u.fields),
            SessionUpdate::Plan(p) => {
                let todo = p.entries.into_iter().map(|e| (e.status, one_line(&e.content))).collect();
                match self.entries.last_mut() {
                    Some(e) if matches!(e.item, Item::Todo(_)) => (e.item, e.rows) = (Item::Todo(todo), None),
                    _ => self.push(Item::Todo(todo)),
                }
            }
            SessionUpdate::Notice(n) => {
                let detail = n.description.map(|d| format!(": {d}")).unwrap_or_default();
                self.push(Item::Notice(clean(&format!("{}{detail}", n.title))));
            }
            _ => {}
        }
    }

    fn tool(&mut self, id: String, fields: ToolCallUpdateFields) {
        let index = *self.tools.entry(id).or_insert_with(|| {
            self.entries.push(Entry {
                item: Item::Tool(Tool {
                    name: None,
                    title: "Tool".into(),
                    status: ToolCallStatus::Pending,
                    text: String::new(),
                    diffs: Vec::new(),
                }),
                open: false,
                rows: None,
            });
            self.entries.len() - 1
        });
        let entry = &mut self.entries[index];
        let Item::Tool(tool) = &mut entry.item else { return };
        if fields.name.is_some() {
            tool.name = fields.name;
        }
        if let Some(title) = fields.title {
            tool.title = one_line(&title);
        }
        if let Some(status) = fields.status {
            tool.status = status;
        }
        if let Some(content) = fields.content {
            (tool.text, tool.diffs) = tool_body(&content);
        }
        entry.rows = None;
    }

    /// Lay out for a width and return the total number of rows.
    pub fn layout(&mut self, width: usize) -> usize {
        self.width = width;
        for (i, e) in self.entries.iter_mut().enumerate() {
            if e.rows.as_ref().is_none_or(|(w, _)| *w != width) {
                e.rows = Some((width, draw(&e.item, e.open, i, width)));
            }
        }
        self.entries.iter().map(|e| e.rows.as_ref().map_or(0, |(_, r)| r.len())).sum()
    }

    /// The laid out rows in a range, numbered.
    pub fn rows(&self, range: Range<usize>) -> impl Iterator<Item = (usize, &Row)> {
        let mut at = 0;
        self.entries.iter().filter_map(|e| e.rows.as_ref()).flat_map(move |(_, rows)| {
            let first = at;
            at += rows.len();
            let from = range.start.saturating_sub(first).min(rows.len());
            let to = range.end.saturating_sub(first).min(rows.len()).max(from);
            rows[from..to].iter().enumerate().map(move |(i, r)| (first + from + i, r))
        })
    }

    /// The first and last row of the newest line containing `words` (case
    /// ignored) that starts above row `before`. Wrapped rows are joined first,
    /// so a match split by wrapping is still found. Rows must be laid out.
    pub fn find(&self, words: &str, before: usize) -> Option<(usize, usize)> {
        let needle = words.to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let (mut best, mut line): (_, Option<(usize, usize, String)>) = (None, None);
        let mut check = |line: Option<(usize, usize, String)>| {
            if let Some((a, b, _)) = line.filter(|(_, _, t)| t.to_lowercase().contains(&needle)) {
                best = Some((a, b));
            }
        };
        for (n, row) in self.rows(0..usize::MAX) {
            if n >= before && row.join.is_none() {
                break;
            }
            let text = row.slice(0..usize::MAX);
            match (&mut line, row.join) {
                (Some((_, end, all)), Some(join)) => {
                    all.push_str(join);
                    all.push_str(&text);
                    *end = n;
                }
                _ => check(line.replace((n, n, text))),
            }
        }
        check(line);
        best
    }

    /// Selected text with wrapped lines joined back together.
    pub fn selected(&self, from: Point, to: Point) -> String {
        let mut out = String::new();
        for (n, row) in self.rows(from.0..to.0 + 1) {
            if n > from.0 {
                out.push_str(row.join.unwrap_or("\n"));
            }
            let start = if n == from.0 { from.1 } else { 0 };
            let end = if n == to.0 { to.1 + 1 } else { usize::MAX };
            out.push_str(&row.slice(start..end.max(start)));
        }
        out
    }

    /// The internal name of a tool call, if the agent gave one.
    pub fn tool_name(&self, id: &str) -> Option<&str> {
        match &self.entries.get(*self.tools.get(id)?)?.item {
            Item::Tool(t) => t.name.as_deref(),
            _ => None,
        }
    }

    /// The newest message from the agent.
    pub fn last_message(&self) -> Option<String> {
        self.entries.iter().rev().find_map(|e| match &e.item {
            Item::Agent(t) => Some(t.clone()),
            _ => None,
        })
    }

    /// The source of the newest copy box.
    pub fn last_copy(&self) -> Option<String> {
        self.entries.iter().rev().filter_map(|e| e.rows.as_ref()).flat_map(|(_, r)| r.iter().rev()).find_map(|r| {
            r.hits.iter().find_map(|(_, a)| match a {
                Action::Copy(s) => Some(s.to_string()),
                _ => None,
            })
        })
    }
}

/// Split tool output into its text and its file changes.
pub fn tool_body(content: &[ToolCallContent]) -> (String, Vec<(String, String, String)>) {
    let (mut text, mut diffs) = (Vec::new(), Vec::new());
    for c in content {
        match c {
            ToolCallContent::Content(c) => text.push(block_text(&c.content)),
            ToolCallContent::Diff(d) => diffs.push((
                one_line(&d.path.display().to_string()),
                clean(d.old_text.as_deref().unwrap_or("")),
                clean(&d.new_text),
            )),
            _ => {}
        }
    }
    (text.join("\n"), diffs)
}

pub fn diff_rows((path, old, new): &(String, String, String), width: usize) -> Vec<Row> {
    let diff = TextDiff::from_lines(old, new);
    let mut rows = wrap(&vec![(path.clone(), Style::new().add_modifier(Modifier::UNDERLINED))], width, true);
    for (n, group) in diff.grouped_ops(2).iter().enumerate() {
        if n > 0 {
            rows.push(Row::new(vec![("⋯".into(), dim())]));
        }
        for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
            let (mark, style) = match change.tag() {
                ChangeTag::Delete => ("- ", Style::new().fg(Color::Red)),
                ChangeTag::Insert => ("+ ", Style::new().fg(Color::Green)),
                ChangeTag::Equal => ("  ", dim()),
            };
            let line = change.value().trim_end_matches('\n').replace('\t', "    ");
            for mut row in wrap(&vec![(line, style)], width.saturating_sub(2), false) {
                row.indent(vec![(mark.into(), style)]);
                rows.push(row);
            }
        }
    }
    rows
}

fn draw(item: &Item, open: bool, index: usize, width: usize) -> Vec<Row> {
    let inner = width.saturating_sub(2).max(1);
    let mut rows = match item {
        Item::User(t) => {
            let style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
            lead(plain(t, Style::new().add_modifier(Modifier::BOLD), inner), "❯ ", style)
        }
        Item::Images(thumbs) => lead(strip(thumbs, inner, IMAGE_ROWS), "  ", Style::new()),
        Item::Agent(t) => markdown(t, width),
        Item::Thought(t) => {
            let label = if open { "▾ Thinking" } else { "▸ Thinking" };
            let mut rows = vec![button(vec![(label.into(), dim())], index)];
            if open {
                rows.extend(lead(plain(t, dim().add_modifier(Modifier::ITALIC), inner), "  ", dim()));
            }
            rows
        }
        Item::Tool(t) => tool_rows(t, open, index, width),
        Item::Todo(entries) => entries
            .iter()
            .flat_map(|(status, text)| {
                let (mark, style) = match status {
                    PlanEntryStatus::Completed => ("☑ ", dim()),
                    PlanEntryStatus::InProgress => ("▶ ", Style::new().fg(Color::Yellow)),
                    _ => ("☐ ", Style::new()),
                };
                lead(plain(text, style, inner), mark, style)
            })
            .collect(),
        Item::Notice(t) => lead(plain(t, dim(), inner), "· ", dim()),
        Item::Error(t) => {
            let red = Style::new().fg(Color::Red);
            lead(plain(t, red, inner), "✗ ", red)
        }
    };
    rows.push(Row::default());
    rows
}

fn tool_rows(t: &Tool, open: bool, index: usize, width: usize) -> Vec<Row> {
    let (mark, color) = match t.status {
        ToolCallStatus::Completed => ("●", Color::Green),
        ToolCallStatus::Failed => ("●", Color::Red),
        _ => ("○", Color::Yellow),
    };
    let inner = width.saturating_sub(2).max(1);
    let mut rows = lead(plain(&t.title, Style::new(), inner), &format!("{mark} "), Style::new().fg(color));
    let mut body: Vec<Row> = t.diffs.iter().flat_map(|d| diff_rows(d, inner)).collect();
    let diff_len = body.len();
    if !t.text.trim().is_empty() {
        body.extend(markdown(&t.text, inner));
    }
    // Changes and failures are worth seeing without a click; other output isn't.
    let shown = if open {
        body.len()
    } else if diff_len > 0 {
        diff_len.min(DIFF_PREVIEW)
    } else if t.status == ToolCallStatus::Failed {
        body.len().min(5)
    } else {
        0
    };
    let hidden = body.len() - shown;
    body.truncate(shown);
    if hidden > 0 || open {
        let label = match (hidden, shown) {
            (0, _) => "▾ show less".into(),
            (n, 0) => format!("▸ show {n} lines"),
            (n, _) => format!("▸ show {n} more lines"),
        };
        body.push(button(vec![(label, dim())], index));
    }
    rows.extend(lead(body, "  ", Style::new()));
    rows
}

fn button(spans: Vec<(String, Style)>, index: usize) -> Row {
    let width = spans_width(&spans);
    let mut row = Row::new(spans);
    row.content = 0..0;
    row.hits.push((0..width, Action::Toggle(index)));
    row
}

fn lead(rows: Vec<Row>, first: &str, style: Style) -> Vec<Row> {
    let rest = " ".repeat(spans_width(&vec![(first.to_owned(), style)]));
    rows.into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            r.indent(vec![(if i == 0 { first.to_owned() } else { rest.clone() }, style)]);
            r
        })
        .collect()
}
