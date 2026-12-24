//! The conversation: what agents and the user said, and how it is drawn.

use std::{collections::HashMap, ops::Range, sync::Arc};

use agent_client_protocol::v1::schema::{
    ContentBlock, PlanEntryStatus, SessionUpdate, ToolCallContent, ToolCallLocation, ToolCallStatus,
    ToolCallUpdateFields,
};
use ratatui::style::{Color, Modifier, Style};
use similar::{ChangeTag, TextDiff};
use unicode_width::UnicodeWidthStr;

use crate::{
    app::switch,
    grid::{CardState, cut},
    text::{Action, Row, clean, dim, lines, markdown, one_line, plain, spans_width, wrap},
    thumb::{Thumb, strip},
};

const DIFF_PREVIEW: usize = 20;
/// Lines shown around each change.
const CONTEXT: usize = 2;
const IMAGE_ROWS: usize = 16;
/// Rows of a failed call's output that show without a click.
const FAILURE_PREVIEW: usize = 5;
/// How much of a call's input is kept while it hasn't ended, in bytes.
const INPUT_LIMIT: usize = 64 * 1024;
/// This many finished calls in a row fold into one.
const GROUP: usize = 3;
static BLANK: Row = Row { spans: Vec::new(), content: 0..0, join: None, rest: String::new(), hits: Vec::new() };

pub enum Item {
    User(String),
    /// Previews of what the message above it had attached.
    Images(Vec<Arc<Thumb>>),
    /// When the message above it was sent. Only drawn, never copied or searched. No label, no row.
    Time {
        day: String,
        label: String,
    },
    Agent(String),
    Thought(String),
    Tool(Tool),
    Todo(Vec<(PlanEntryStatus, String)>),
    /// Subagents started together, as (name, state).
    Subagents(Vec<(String, CardState)>),
    /// What one session said to another, under a line that says which.
    Message {
        head: String,
        text: String,
    },
    /// The same in a box of its own, where a conversation is only such messages.
    Boxed {
        head: String,
        text: String,
    },
    /// An earlier conversation that came with a prompt when the model changed.
    Moved(String),
    Notice(String),
    Error(String),
}

pub struct Tool {
    /// The agent's internal name for the tool.
    name: Option<String>,
    pub title: String,
    pub status: ToolCallStatus,
    pub text: String,
    pub diffs: Vec<(String, String, String)>,
    /// What it was called with, as JSON and not cleaned, for an approval to show.
    pub input: Kept,
    /// The files it says it touches, one on each line.
    pub places: Kept,
}

/// Text kept only up to `INPUT_LIMIT` and until its call ends.
#[derive(Default)]
pub struct Kept {
    pub text: String,
    /// Whether some of it was left out.
    pub cut: bool,
}

impl Kept {
    fn new(mut text: String) -> Self {
        let cut = text.len() > INPUT_LIMIT;
        text.truncate(text.floor_char_boundary(INPUT_LIMIT));
        text.shrink_to_fit();
        Self { text, cut }
    }

    fn forget(&mut self) {
        self.cut |= !self.text.is_empty();
        self.text = String::new();
    }
}

struct Entry {
    item: Item,
    /// The day the agent said or began it, and the time as shown. Never copied or searched.
    time: Option<(String, String)>,
    /// What the user chose for it, if anything.
    open: Option<bool>,
    /// What the user chose for the group it is in. The same for the whole group once chosen.
    group: Option<bool>,
    /// Rows for the current width, dropped whenever the entry changes.
    rows: Option<Vec<Row>>,

    // The rest is set by `layout`.
    /// The row that stands for the group starting here.
    head: Option<Row>,
    /// Shown only as part of its group's row.
    hidden: bool,
    /// Whether an empty row follows.
    gap: bool,
    /// Its first row, or where that would be.
    at: usize,
}

impl Entry {
    fn new(item: Item) -> Self {
        Self { item, time: None, open: None, group: None, rows: None, head: None, hidden: false, gap: false, at: 0 }
    }

    fn finished(&self) -> bool {
        matches!(&self.item, Item::Tool(t) if t.status == ToolCallStatus::Completed)
    }

    /// The row that holds only a time, if it has one. Rows must be laid out.
    fn time_row(&self) -> Option<usize> {
        let rows = self.rows.as_ref().map_or(0, Vec::len);
        match self.item {
            Item::Time { .. } => Some(self.at),
            Item::Agent(_) if self.time.is_some() && rows > 1 => Some(self.at + rows - 1),
            _ => None,
        }
    }

    fn len(&self) -> usize {
        usize::from(self.head.is_some()) + self.rows.as_ref().map_or(0, Vec::len) + usize::from(self.gap)
    }

    fn all_rows(&self) -> impl Iterator<Item = &Row> {
        self.head.iter().chain(self.rows.iter().flatten()).chain(self.gap.then_some(&BLANK))
    }
}

/// Reads the date and time to stamp things with.
pub type Clock = fn() -> Option<(String, String)>;

/// A position in the transcript: row, then column.
pub type Point = (usize, usize);

#[derive(Default)]
pub struct Transcript {
    entries: Vec<Entry>,
    tools: HashMap<String, usize>,
    width: usize,
    /// Whether tool calls and thinking are open where the user didn't choose for one alone.
    all: bool,
    /// Entries before this are laid out.
    dirty: usize,
    /// Rows in all, as of the last layout.
    total: usize,
}

/// What is around a row, to find it again after a layout: entries, whether a
/// group started there, and their first rows.
pub struct Held {
    row: usize,
    near: Vec<(usize, bool, usize)>,
}

pub fn block_text(block: &ContentBlock) -> String {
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
        self.entries.push(Entry::new(item));
    }

    /// Say when the message above was sent, with the date if the last time shown was on another day.
    pub fn push_time(&mut self, (day, time): (String, String)) {
        let label = self.time_label(&day, time);
        self.push(Item::Time { day, label });
    }

    fn time_label(&self, day: &str, time: String) -> String {
        let last = self.entries.iter().rev().find_map(|e| match &e.item {
            Item::Time { day, label } if !label.is_empty() => Some(day),
            _ => e.time.as_ref().map(|(day, _)| day),
        });
        if last.is_some_and(|last| last != day) { format!("{day} {time}") } else { time }
    }

    /// Add something the agent says or does now.
    fn push_timed(&mut self, item: Item, clock: Clock) {
        let time = clock().map(|(day, time)| {
            let label = self.time_label(&day, time);
            (day, label)
        });
        self.entries.push(Entry { time, ..Entry::new(item) });
    }

    /// Put an earlier conversation ahead of this one. Its calls are another agent's, so none is known here.
    pub fn follow(&mut self, old: Self) {
        let new = std::mem::replace(self, old);
        let before = self.entries.len();
        self.tools = new.tools.into_iter().map(|(id, at)| (id, before + at)).collect();
        self.entries.extend(new.entries);
        self.dirty = self.dirty.min(before);
    }

    /// Fold away the conversation that a replayed prompt starts with, once all of it is there.
    fn fold_moved(&mut self) {
        let Some(Entry { item: Item::User(text), .. }) = self.entries.last_mut() else { return };
        let Some(end) = switch::end(text) else { return };
        let rest = text.split_off(end).trim_start().to_owned();
        let moved = Item::Moved(std::mem::take(text));
        self.replace(self.entries.len() - 1, moved);
        if !rest.is_empty() {
            self.push(Item::User(rest));
        }
    }

    /// Note that an entry must be drawn again.
    fn changed(&mut self, index: usize) {
        self.entries[index].rows = None;
        self.dirty = self.dirty.min(index);
    }

    /// Put something else in the place of a message that wasn't sent after all, and of its images and time.
    pub fn replace(&mut self, index: usize, item: Item) {
        for at in index + 1..self.entries.len().min(index + 3) {
            match &mut self.entries[at].item {
                Item::Images(images) => images.clear(),
                Item::Time { label, .. } => label.clear(),
                _ => break,
            }
            self.changed(at);
        }
        if let Some(e) = self.entries.get_mut(index) {
            e.item = item;
            self.changed(index);
        }
    }

    /// Add a subagent to the line at the end, or start one. Returns the entry, and its place there.
    pub fn add_subagent(&mut self, name: String, state: CardState, clock: Clock) -> (usize, usize) {
        if !matches!(self.entries.last(), Some(Entry { item: Item::Subagents(_), .. })) {
            self.push_timed(Item::Subagents(Vec::new()), clock);
        }
        let index = self.entries.len() - 1;
        let Item::Subagents(list) = &mut self.entries[index].item else { return (index, 0) };
        list.push((name, state));
        let place = list.len() - 1;
        self.changed(index);
        (index, place)
    }

    pub fn set_subagent(&mut self, (index, place): (usize, usize), name: &str, state: CardState) {
        let Some(Entry { item: Item::Subagents(list), .. }) = self.entries.get_mut(index) else { return };
        if let Some(now) = list.get_mut(place)
            && (now.0 != name || now.1 != state)
        {
            *now = (name.to_owned(), state);
            self.changed(index);
        }
    }

    /// Change the text of a message between sessions, or add to it.
    pub fn set_message(&mut self, index: usize, new: &str, more: bool) {
        let Some(Entry { item: Item::Message { text, .. }, .. }) = self.entries.get_mut(index) else { return };
        if !more {
            text.clear();
        }
        text.push_str(new);
        self.changed(index);
    }

    /// Change the line at the top of a message in a box.
    pub fn set_head(&mut self, index: usize, new: String) {
        let Some(Entry { item: Item::Boxed { head, .. }, .. }) = self.entries.get_mut(index) else { return };
        *head = new;
        self.changed(index);
    }

    /// Put earlier messages above everything. Only for a transcript without tool calls, which are known by place.
    pub fn prepend(&mut self, items: Vec<Item>) {
        self.entries.splice(0..0, items.into_iter().map(Entry::new));
        self.dirty = 0;
    }

    /// An entry's first row. Rows must be laid out.
    pub fn row(&self, index: usize) -> usize {
        self.entries.get(index).map_or(self.total, |e| e.at)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn items(&self) -> impl DoubleEndedIterator<Item = &Item> {
        self.entries.iter().map(|e| &e.item)
    }

    /// Open or fold one entry.
    pub fn toggle(&mut self, index: usize) {
        if let Some(e) = self.entries.get_mut(index) {
            e.open = Some(!e.open.unwrap_or(self.all));
            self.changed(index);
        }
    }

    /// Open or fold the group an entry is in.
    pub fn toggle_group(&mut self, index: usize) {
        let run = self.run(index);
        let open = !self.group_open(run.clone());
        for e in &mut self.entries[run] {
            e.group = Some(open);
            if !open {
                // Folding by hand folds what was opened in it too.
                (e.open, e.rows) = (None, None);
            }
        }
        self.dirty = self.dirty.min(index);
    }

    /// Open everything that folds, or fold it all. What comes later follows.
    pub fn toggle_all(&mut self) {
        self.all = !self.all;
        for e in &mut self.entries {
            (e.open, e.group) = (None, None);
            if matches!(e.item, Item::Tool(_) | Item::Thought(_) | Item::Moved(_)) {
                e.rows = None;
            }
        }
        self.dirty = 0;
    }

    /// The finished calls around an entry with nothing between them, or only the entry itself.
    fn run(&self, index: usize) -> Range<usize> {
        if !self.entries.get(index).is_some_and(Entry::finished) {
            return index..(index + 1).min(self.entries.len()).max(index);
        }
        let before = self.entries[..index].iter().rev().take_while(|e| e.finished()).count();
        let after = self.entries[index..].iter().take_while(|e| e.finished()).count();
        index - before..index + after
    }

    /// One part opened by hand keeps a group open that it grew into.
    fn group_open(&self, run: Range<usize>) -> bool {
        self.entries[run].iter().filter_map(|e| e.group).reduce(|a, b| a || b).unwrap_or(self.all)
    }

    /// Append streamed text to the last entry if it is the same kind.
    fn stream(&mut self, item: Item, clock: Clock) {
        if let Some(last) = self.entries.last_mut() {
            match (&mut last.item, &item) {
                (Item::User(a), Item::User(b))
                | (Item::Agent(a), Item::Agent(b))
                | (Item::Thought(a), Item::Thought(b)) => {
                    a.push_str(b);
                    return self.changed(self.entries.len() - 1);
                }
                _ => {}
            }
        }
        match item {
            Item::Agent(_) => self.push_timed(item, clock),
            _ => self.push(item),
        }
    }

    /// Apply an update that changes the conversation. `replay` is true while an
    /// old session loads; only then do user messages come from the agent. `clock` must tell nothing then.
    pub fn apply(&mut self, update: SessionUpdate, replay: bool, clock: Clock) {
        match update {
            SessionUpdate::UserMessageChunk(c) if replay => {
                self.stream(Item::User(block_text(&c.content)), clock);
                self.fold_moved();
            }
            SessionUpdate::AgentMessageChunk(c) => self.stream(Item::Agent(block_text(&c.content)), clock),
            SessionUpdate::AgentThoughtChunk(c) => self.stream(Item::Thought(block_text(&c.content)), clock),
            SessionUpdate::ToolCall(c) => {
                let mut fields = ToolCallUpdateFields::new().title(c.title).status(c.status);
                fields.content = Some(c.content);
                fields.name = c.name;
                fields.raw_input = c.raw_input;
                fields.locations = Some(c.locations);
                self.tool(c.tool_call_id.to_string(), fields, clock);
            }
            SessionUpdate::ToolCallUpdate(u) => self.tool(u.tool_call_id.to_string(), u.fields, clock),
            SessionUpdate::Plan(p) => {
                let todo = p.entries.into_iter().map(|e| (e.status, one_line(&e.content))).collect();
                match self.entries.last_mut() {
                    Some(e) if matches!(e.item, Item::Todo(_)) => {
                        e.item = Item::Todo(todo);
                        self.changed(self.entries.len() - 1);
                    }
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

    fn tool(&mut self, id: String, fields: ToolCallUpdateFields, clock: Clock) {
        let index = self.tools.get(&id).copied().unwrap_or_else(|| {
            let new = Item::Tool(Tool {
                name: None,
                title: "Tool".into(),
                status: ToolCallStatus::Pending,
                text: String::new(),
                diffs: Vec::new(),
                input: Kept::default(),
                places: Kept::default(),
            });
            self.push_timed(new, clock);
            self.tools.insert(id, self.entries.len() - 1);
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
        // One that says nothing takes nothing back.
        if let Some(input) = fields.raw_input.filter(|i| !blank(i)) {
            tool.input = Kept::new(input.to_string());
        }
        if let Some(places) = fields.locations.filter(|l| !l.is_empty()) {
            tool.places = Kept::new(places_text(&places));
        }
        // Approvals come before a call ends, and conversations have thousands that did.
        if matches!(tool.status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
            tool.input.forget();
            tool.places.forget();
        }
        self.changed(index);
    }

    /// Lay out for a width and return the total number of rows. Only entries
    /// from the first changed one on are looked at, with the one before it.
    pub fn layout(&mut self, width: usize) -> usize {
        if self.width != width {
            self.entries.iter_mut().for_each(|e| e.rows = None);
            (self.width, self.dirty) = (width, 0);
        }
        let count = self.entries.len();
        if self.dirty >= count {
            return self.total;
        }
        // The row between two entries depends on both.
        let mut next = self.run(self.dirty).start;
        next = self.run(next.saturating_sub(1)).start;
        let mut total = self.entries[next].at;
        // The newest entry with rows, and whether it ends in the single row of a call or group.
        let mut above: Option<(usize, bool)> = None;
        while next < count {
            let run = next..self.run(next).end;
            next = run.end;
            let grouped = run.len() >= GROUP;
            let open = !grouped || self.group_open(run.clone());
            let mut head = grouped.then(|| group_row(run.len(), &self.entries[run.end - 1], open, run.start, width));
            for i in run {
                let e = &mut self.entries[i];
                e.head = head.take();
                e.hidden = !open && e.open != Some(true);
                e.gap = false;
                if e.hidden {
                    e.rows = None;
                } else if e.rows.is_none() {
                    e.rows = Some(draw(e, e.open.unwrap_or(self.all), i, width));
                }
                let own = e.rows.as_ref().map_or(0, Vec::len);
                let single = own == 1 && matches!(e.item, Item::Tool(_));
                let (len, starts_single) = (e.len(), e.head.is_some() || single);
                if len > 0
                    && let Some((last, ends_single)) = above
                    && !(ends_single && starts_single)
                    // A time stays with its message.
                    && !matches!(self.entries[i].item, Item::Time { .. })
                {
                    self.entries[last].gap = true;
                    total += 1;
                }
                self.entries[i].at = total;
                total += len;
                if len > 0 {
                    above = Some((i, single || own == 0));
                }
            }
        }
        if let Some((last, _)) = above {
            self.entries[last].gap = true;
            total += 1;
        }
        (self.dirty, self.total) = (count, total);
        total
    }

    /// The entry a row belongs to. Rows must be laid out.
    fn entry_at(&self, row: usize) -> usize {
        let mut i = self.entries.partition_point(|e| e.at <= row).saturating_sub(1);
        while i > 0 && self.entries[i].len() == 0 {
            i -= 1;
        }
        i
    }

    /// Remember what is at a row and below it, before a layout moves it.
    pub fn hold(&self, row: usize) -> Held {
        let from = self.entry_at(row).min(self.entries.len());
        let near = self.entries[from..].iter().enumerate().filter(|(_, e)| e.len() > 0).take(100);
        Held { row, near: near.map(|(i, e)| (from + i, e.head.is_some(), e.at)).collect() }
    }

    /// An entry's first row if what was held of it still shows.
    fn still(&self, (index, head, _): (usize, bool, usize)) -> Option<usize> {
        let e = &self.entries[index];
        let shows = if head { e.head.is_some() } else { !e.hidden && e.len() > 0 };
        shows.then(|| e.at + usize::from(!head && e.head.is_some()))
    }

    /// Where a held row is now, if it's still there.
    pub fn row_of(&self, held: &Held) -> Option<usize> {
        let near = *held.near.first()?;
        let row = self.still(near)? + held.row - near.2;
        let e = &self.entries[near.0];
        (row < e.at + e.len()).then_some(row)
    }

    /// Where the view must start so that what was below a held row stays in
    /// place, going by the first of it that still shows.
    pub fn view_of(&self, held: &Held) -> usize {
        let (_, near) = match held.near.split_first() {
            Some((first, rest)) => match self.still(*first) {
                Some(at) => {
                    let e = &self.entries[first.0];
                    return (at + held.row - first.2).min((e.at + e.len()).saturating_sub(1));
                }
                None => (first, rest),
            },
            None => return held.row,
        };
        let below = near.iter().find_map(|n| Some(self.still(*n)?.saturating_sub(n.2 - held.row)));
        below.unwrap_or(held.row)
    }

    /// The laid out rows in a range, numbered.
    pub fn rows(&self, range: Range<usize>) -> impl Iterator<Item = (usize, &Row)> {
        self.entries[self.entry_at(range.start).min(self.entries.len())..]
            .iter()
            .take_while(move |e| e.at < range.end)
            .flat_map(move |e| {
                let skip = range.start.saturating_sub(e.at);
                let take = range.end - e.at;
                e.all_rows().enumerate().skip(skip).take(take.saturating_sub(skip)).map(|(i, r)| (e.at + i, r))
            })
    }

    /// The first and last row of the newest line containing `words` (case
    /// ignored) that starts above row `before`. A folded call is opened if the
    /// line is in it, which moves the rows below. Rows must be laid out.
    pub fn find(&mut self, words: &str, before: usize) -> Option<(usize, usize)> {
        let needle = words.to_lowercase();
        // Drawing every folded call to search it is slow, so skip those without all the words.
        let words: Vec<&str> = needle.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        if needle.is_empty() {
            return None;
        }
        // Folded entries share their first row with what follows, so the row alone doesn't give the order.
        let from = if before < self.total { self.entry_at(before) } else { self.entries.len() };
        for i in (0..self.entries.len().min(from + 1)).rev() {
            let e = &self.entries[i];
            if let Item::Tool(t) = &e.item
                && !(e.open.unwrap_or(self.all) && !e.hidden)
            {
                if i == from || !words.iter().all(|w| t.mentions(w)) {
                    continue;
                }
                let Some((from, to)) = find_in(&draw(e, true, i, self.width), &needle, usize::MAX) else {
                    continue;
                };
                self.entries[i].open = Some(true);
                self.changed(i);
                self.layout(self.width);
                let e = &self.entries[i];
                let first = e.at + usize::from(e.head.is_some());
                return Some((first + from, first + to));
            }
            let first = e.at + usize::from(e.head.is_some());
            let hit = e.rows.as_ref().and_then(|rows| find_in(rows, &needle, before.saturating_sub(first)));
            if let Some((from, to)) = hit {
                return Some((first + from, first + to));
            }
        }
        None
    }

    /// Selected text with wrapped lines joined back together.
    pub fn selected(&self, from: Point, to: Point) -> String {
        let (mut out, mut started) = (String::new(), false);
        for (n, row) in self.rows(from.0..to.0 + 1) {
            let e = &self.entries[self.entry_at(n)];
            // A time is booth's, so not even its line is copied.
            if e.time_row() == Some(n) {
                continue;
            }
            if std::mem::replace(&mut started, true) {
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

    /// What is known of a tool call.
    pub fn tool_call(&self, id: &str) -> Option<&Tool> {
        match &self.entries.get(*self.tools.get(id)?)?.item {
            Item::Tool(t) => Some(t),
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
        self.entries.iter().rev().flat_map(|e| e.rows.iter().flatten().rev()).find_map(|r| {
            r.hits.iter().find_map(|(_, a)| match a {
                Action::Copy(s) => Some(s.to_string()),
                _ => None,
            })
        })
    }
}

impl Tool {
    /// Whether a lowercase word is anywhere in it.
    fn mentions(&self, word: &str) -> bool {
        let diffs = self.diffs.iter().flat_map(|(path, old, new)| [path, old, new]);
        [&self.title, &self.text].into_iter().chain(diffs).any(|t| {
            if word.is_ascii() {
                t.as_bytes().windows(word.len()).any(|w| w.eq_ignore_ascii_case(word.as_bytes()))
            } else {
                t.to_lowercase().contains(word)
            }
        })
    }

    /// Lines of output, without the fences agents put around it.
    fn output(&self) -> usize {
        self.text.trim().lines().filter(|l| !l.starts_with("```")).count()
    }
}

/// The newest line with `needle` that starts above row `before`. Wrapped rows are
/// joined first, so a match split by wrapping is still found.
fn find_in(rows: &[Row], needle: &str, before: usize) -> Option<(usize, usize)> {
    let (mut best, mut line): (_, Option<(usize, usize, String)>) = (None, None);
    let mut check = |line: Option<(usize, usize, String)>| {
        if let Some((a, b, _)) = line.filter(|(_, _, t)| t.to_lowercase().contains(needle)) {
            best = Some((a, b));
        }
    };
    for (n, row) in rows.iter().enumerate() {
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

/// Whether a tool's input tells nothing.
pub fn blank(input: &serde_json::Value) -> bool {
    use serde_json::Value;
    match input {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

pub fn places_text(places: &[ToolCallLocation]) -> String {
    places.iter().map(|p| one_line(&p.path.to_string_lossy())).collect::<Vec<_>>().join("\n")
}

/// Whether `diff_rows` shows every line of both texts.
pub fn shows_all((_, old, new): &(String, String, String)) -> bool {
    let diff = TextDiff::from_lines(old, new);
    let ops = diff.grouped_ops(CONTEXT);
    let lines = ops.iter().flatten().map(|op| (op.old_range().len(), op.new_range().len()));
    lines.fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1)) == (diff.old_len(), diff.new_len())
}

pub fn diff_rows((path, old, new): &(String, String, String), width: usize) -> Vec<Row> {
    let diff = TextDiff::from_lines(old, new);
    let mut rows = wrap(&vec![(path.clone(), Style::new().add_modifier(Modifier::UNDERLINED))], width, true);
    for (n, group) in diff.grouped_ops(CONTEXT).iter().enumerate() {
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

/// What to keep free at the end of a row for a time, or nothing if there's no room.
fn time_width(time: &str, width: usize) -> usize {
    let needed = time.width() + 1;
    if needed > 1 && width >= 2 * needed + 8 { needed } else { 0 }
}

/// Put a time at the end of a row that left room for it. Not part of its content.
fn add_time(row: &mut Row, time: &str, width: usize) {
    let used = spans_width(&row.spans) + time.width();
    if time_width(time, width) > 0 && used < width {
        row.spans.push((format!("{}{time}", " ".repeat(width - used)), dim()));
    }
}

fn draw(e: &Entry, open: bool, index: usize, width: usize) -> Vec<Row> {
    let inner = width.saturating_sub(2).max(1);
    let time = e.time.as_ref().map_or("", |(_, label)| label);
    match &e.item {
        Item::User(t) => {
            let style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
            lead(plain(t, Style::new().add_modifier(Modifier::BOLD), inner), "❯ ", style)
        }
        Item::Images(thumbs) => lead(strip(thumbs, inner, IMAGE_ROWS), "  ", Style::new()),
        Item::Time { label, .. } if label.is_empty() => Vec::new(),
        Item::Time { label, .. } => {
            let mut row = Row::new(vec![(cut(label, inner), dim())]);
            row.content = 0..0;
            lead(vec![row], "  ", Style::new())
        }
        Item::Agent(t) => {
            let mut rows = markdown(t, width);
            if !time.is_empty() && !rows.is_empty() {
                let mut row = Row::new(vec![(cut(time, width), dim())]);
                row.content = 0..0;
                rows.push(row);
            }
            rows
        }
        Item::Thought(t) => {
            let label = if open { "▾ Thinking" } else { "▸ Thinking" };
            let mut rows = vec![button(label.into(), Action::Toggle(index))];
            if open {
                rows.extend(lead(plain(t, dim().add_modifier(Modifier::ITALIC), inner), "  ", dim()));
            }
            rows
        }
        Item::Tool(t) => {
            let mut rows = tool_rows(t, open, index, width, time_width(time, width));
            add_time(&mut rows[0], time, width);
            rows
        }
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
        Item::Subagents(list) => {
            let parts: String = list.iter().map(|(name, state)| format!(" · {name} {}", state.label())).collect();
            let label = format!("▸ {} subagent{}{parts}", list.len(), if list.len() == 1 { "" } else { "s" });
            let mut row = button(cut(&label, width), Action::Subagents(index));
            if list.iter().any(|(_, state)| *state == CardState::NeedsYou) {
                row.spans[0].1 = Style::new().fg(Color::Yellow);
            }
            // Only if there's room: how each is doing matters more.
            add_time(&mut row, time, width);
            vec![row]
        }
        Item::Message { head, text } => {
            let style = Style::new().fg(Color::Magenta);
            let mut rows = lead(plain(head, style, inner), "◂ ", style);
            rows.extend(lead(markdown(text, inner), "  ", Style::new()));
            rows
        }
        Item::Boxed { head, text } => boxed(head, text, width),
        Item::Moved(t) => {
            let first = one_line(t.lines().next().unwrap_or(""));
            let label = format!("{} {first} · {} before that", if open { "▾" } else { "▸" }, lines(t.lines().count()));
            let mut rows = vec![button(cut(&label, width), Action::Toggle(index))];
            if open {
                rows.extend(lead(plain(t, dim(), inner), "  ", dim()));
            }
            rows
        }
        Item::Notice(t) => lead(plain(t, dim(), inner), "· ", dim()),
        Item::Error(t) => {
            let red = Style::new().fg(Color::Red);
            lead(plain(t, red, inner), "✗ ", red)
        }
    }
}

/// A message in a box with `head` in its top border, going on inside if it's too long.
fn boxed(head: &str, text: &str, width: usize) -> Vec<Row> {
    // The least that a copy box in it needs.
    let width = width.max(20);
    let (inner, border, style) = (width - 4, dim(), Style::new().fg(Color::Magenta));
    let mut heads = plain(head, style, width - 6).into_iter();
    let first = heads.next().unwrap_or_default().slice(0..width);
    let fill = "─".repeat(width - 5 - first.width());
    let edge = |spans| Row { content: 0..0, ..Row::new(spans) };
    let mut rows = vec![edge(vec![("╭─ ".into(), border), (first, style), (format!(" {fill}╮"), border)])];
    for mut row in heads.chain(markdown(text, inner)) {
        // The screen leaves tabs out, which would move the border.
        row.spans.iter_mut().for_each(|(s, _)| *s = s.replace('\t', " "));
        let pad = " ".repeat(inner.saturating_sub(spans_width(&row.spans)));
        row.spans.push((format!("{pad} │"), border));
        row.indent(vec![("│ ".into(), border)]);
        rows.push(row);
    }
    rows.push(edge(vec![(format!("╰{}╯", "─".repeat(width - 2)), border)]));
    rows
}

/// `free` columns at the end of the title are for the time.
fn tool_rows(t: &Tool, open: bool, index: usize, width: usize, free: usize) -> Vec<Row> {
    let (mark, color) = match t.status {
        ToolCallStatus::Completed => ("● ", Color::Green),
        ToolCallStatus::Failed => ("● ", Color::Red),
        _ => ("○ ", Color::Yellow),
    };
    let (inner, color) = (width.saturating_sub(2).max(1), Style::new().fg(color));
    let titled = inner.saturating_sub(free).max(1);
    let failed = t.status == ToolCallStatus::Failed;
    let clickable = |mut row: Row| {
        row.hits.push((0..spans_width(&row.spans), Action::Toggle(index)));
        row
    };
    if !open && t.diffs.is_empty() && !failed {
        let mut row = title_row(&t.title, t.output(), titled);
        let folds = row.content.end < spans_width(&row.spans);
        row.indent(vec![(mark.into(), color)]);
        return vec![if folds { clickable(row) } else { row }];
    }
    let mut body: Vec<Row> = t.diffs.iter().flat_map(|d| diff_rows(d, inner)).collect();
    // Changes and failures are worth seeing without a click; other output isn't.
    let mut preview = body.len().min(DIFF_PREVIEW);
    if !t.text.trim().is_empty() {
        body.extend(markdown(&t.text, inner));
    }
    if t.diffs.is_empty() && failed {
        preview = body.len().min(FAILURE_PREVIEW);
    }
    let mut title = plain(&t.title, Style::new(), titled);
    let long = t.diffs.is_empty() && title.len() > 1;
    if long && !open {
        title = vec![title_row(&t.title, 0, titled)];
    }
    let hidden = body.len() - preview;
    let mut rows = lead(title, mark, color);
    if hidden > 0 || long {
        rows = rows.into_iter().map(clickable).collect();
    }
    if open && (hidden > 0 || long) {
        body.push(button("▾ show less".into(), Action::Toggle(index)));
    } else if !open && hidden > 0 {
        body.truncate(preview);
        body.push(button(format!("▸ show {} more", lines(hidden)), Action::Toggle(index)));
    }
    rows.extend(lead(body, "  ", Style::new()));
    rows
}

/// A call's title in one row, with how much output it has.
fn title_row(title: &str, output: usize, width: usize) -> Row {
    let mut end = if output > 0 { format!(" ▸ {}", lines(output)) } else { String::new() };
    let mut shown = cut(title, width.saturating_sub(end.width()));
    if shown != title && output == 0 {
        end = " ▸".into();
        shown = cut(title, width.saturating_sub(end.width()));
    }
    let kept = if shown == title { title } else { shown.strip_suffix('…').unwrap_or(&shown) };
    let mut row = Row::new(vec![(shown.clone(), Style::new()), (end, dim())]);
    row.content = 0..kept.width();
    row.rest = title[kept.len()..].to_owned();
    row
}

/// The row that stands for a group of calls.
fn group_row(steps: usize, last: &Entry, open: bool, index: usize, width: usize) -> Row {
    let time = last.time.as_ref().map_or("", |(_, label)| label);
    let label = match &last.item {
        Item::Tool(t) if !open => format!("▸ {steps} steps · last: {}", t.title),
        _ => format!("▾ {steps} steps"),
    };
    let mut row = button(cut(&label, width - time_width(time, width)), Action::Group(index));
    add_time(&mut row, time, width);
    row
}

fn button(label: String, action: Action) -> Row {
    let mut row = Row::new(vec![(label, dim())]);
    row.hits.push((row.content.clone(), action));
    row.content = 0..0;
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;

    use super::*;

    fn call(t: &mut Transcript, id: usize, title: &str, status: &str, output: &str) {
        let content = json!([{"type": "content", "content": {"type": "text", "text": output}}]);
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": format!("t{id}"), "title": title, "status": status,
            "content": if output.is_empty() { json!([]) } else { content }});
        t.apply(serde_json::from_value(call).unwrap(), false, || None);
    }

    fn shown(t: &mut Transcript, width: usize) -> Vec<String> {
        t.layout(width);
        t.rows(0..usize::MAX).map(|(_, r)| r.spans.iter().map(|(s, _)| s.as_str()).collect()).collect()
    }

    /// Laying out only what changed must give what laying out everything does.
    fn check(t: &mut Transcript, width: usize) {
        let rows = shown(t, width);
        let ats: Vec<usize> = t.entries.iter().map(|e| e.at).collect();
        assert_eq!(rows.len(), t.layout(width));
        t.dirty = 0;
        assert_eq!(rows, shown(t, width));
        assert_eq!(ats, t.entries.iter().map(|e| e.at).collect::<Vec<_>>());
        for (n, row) in rows.iter().enumerate() {
            let one: Vec<String> =
                t.rows(n..n + 1).map(|(_, r)| r.spans.iter().map(|(s, _)| s.as_str()).collect()).collect();
            assert_eq!(one, [row.as_str()], "row {n}");
        }
    }

    #[test]
    fn a_folded_call_is_one_clean_row_at_any_width() {
        let title = "echo one\n\x1b[2J\x1b]0;evil\x07 \u{202e}日本語日本語日本語 && rm -rf 'the end'";
        for (status, output) in [("completed", ""), ("completed", "a\nb"), ("in_progress", "a"), ("failed", "")] {
            for width in 12..80 {
                let mut t = Transcript::default();
                call(&mut t, 0, title, status, output);
                let rows = shown(&mut t, width);
                assert_eq!(rows.len(), 2, "{rows:?}");
                assert!(rows[0].width() <= width, "{width}: {rows:?}");
                assert!(!rows[0].contains(|c: char| c.is_control() || c == '\u{202e}') && !rows[0].contains("evil"));
                assert_eq!(t.selected((0, 0), (0, width)), one_line(title), "copies all of it");
                // Opening shows all of it too.
                if rows[0].contains('▸') {
                    t.toggle(0);
                    let open = shown(&mut t, width);
                    assert!(open.concat().replace(' ', "").contains("'theend'"), "{open:?}");
                    t.toggle(0);
                    assert_eq!(shown(&mut t, width), rows);
                }
            }
        }
        for width in 1..60 {
            let mut t = Transcript::default();
            (0..3).for_each(|i| call(&mut t, i, title, "completed", "x"));
            assert!(shown(&mut t, width)[0].width() <= width);
        }
    }

    #[test]
    fn a_boxed_message_fits_its_box_at_any_width() {
        let head = "a-long-agent-name → 日本語 · 2026-12-23 10:00 · task · unread for b, c";
        let text = "`tab\there` 日本語日本語日本語日本語\n\n> - quoted\n\n```sh\nls\t*.rs\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |";
        for width in 0..100 {
            let mut t = Transcript::default();
            t.push(Item::Boxed { head: head.into(), text: text.into() });
            let rows = shown(&mut t, width);
            assert!(rows[..rows.len() - 1].iter().all(|r| r.width() == width.max(20)), "{width}: {rows:#?}");
            assert!(rows[0].starts_with("╭─ a") && rows[rows.len() - 2].starts_with('╰'));
            assert!(rows.concat().replace(['│', ' ', '─', '╮'], "").contains("unreadforb,c"), "{width}: {rows:#?}");
            assert_eq!(t.last_copy().as_deref(), Some("ls\t*.rs"));
        }
        // Messages elsewhere have none.
        let mut t = Transcript::default();
        t.push(Item::Message { head: "from b".into(), text: "hi".into() });
        assert_eq!(shown(&mut t, 40), ["◂ from b", "  hi", ""]);
    }

    #[test]
    fn finished_calls_fold_together_but_never_a_failed_or_running_one() {
        let mut t = Transcript::default();
        for (i, status) in ["completed", "completed", "completed", "failed", "completed", "completed", "in_progress"]
            .into_iter()
            .enumerate()
        {
            call(&mut t, i, &format!("step {i}"), status, if status == "failed" { "it broke" } else { "x" });
        }
        let want = [
            "▸ 3 steps · last: step 2",
            "",
            "● step 3",
            "  it broke",
            "",
            "● step 4 ▸ 1 line",
            "● step 5 ▸ 1 line",
            "○ step 6 ▸ 1 line",
            "",
        ];
        assert_eq!(shown(&mut t, 40), want);
        // The last one finishing makes a second group; one that then fails leaves it.
        call(&mut t, 6, "step 6", "completed", "x");
        assert_eq!(shown(&mut t, 40)[5..], ["▸ 3 steps · last: step 6", ""]);
        call(&mut t, 1, "step 1", "failed", "no");
        assert_eq!(shown(&mut t, 40)[..5], ["● step 0 ▸ 1 line", "", "● step 1", "  no", ""]);
        check(&mut t, 40);
    }

    #[test]
    fn an_edit_shows_its_change_unless_a_folded_group_holds_it() {
        let mut t = Transcript::default();
        let edit = json!({"sessionUpdate": "tool_call", "toolCallId": "e", "title": "Edit", "status": "completed",
            "content": [{"type": "diff", "path": "/a.rs", "oldText": "old\n", "newText": "new\n"}]});
        t.apply(serde_json::from_value(edit).unwrap(), false, || None);
        call(&mut t, 1, "ls", "completed", "");
        let rows = shown(&mut t, 40);
        assert_eq!(rows[..5], ["● Edit", "  /a.rs", "  - old", "  + new", ""]);
        call(&mut t, 2, "ls", "completed", "");
        assert_eq!(shown(&mut t, 40), ["▸ 3 steps · last: ls", ""]);
        t.toggle_group(0);
        assert_eq!(shown(&mut t, 40)[..5], ["▾ 3 steps", "● Edit", "  /a.rs", "  - old", "  + new"]);
    }

    #[test]
    fn what_was_opened_by_hand_stays_open() {
        let mut t = Transcript::default();
        call(&mut t, 0, "zero", "completed", "output 0");
        call(&mut t, 1, "one", "completed", "output 1");
        t.toggle(1);
        for i in 2..6 {
            call(&mut t, i, "more", "completed", "x");
            let rows = shown(&mut t, 40);
            assert!(rows.contains(&"  output 1".into()) && !rows.contains(&"● zero ▸ 1 line".into()), "{rows:?}");
        }
        // A group opened by hand takes in what comes later, and folds as a whole.
        t.toggle_group(3);
        call(&mut t, 6, "newest", "completed", "x");
        assert!(shown(&mut t, 40).contains(&"● newest ▸ 1 line".into()));
        t.toggle_group(0);
        assert_eq!(shown(&mut t, 40), ["▸ 7 steps · last: newest", ""]);
        t.toggle_all();
        call(&mut t, 7, "later", "completed", "output 7");
        assert!(shown(&mut t, 40).contains(&"  output 7".into()), "new calls follow the choice for all");
        t.toggle_all();
        assert_eq!(shown(&mut t, 40).len(), 2);
    }

    #[test]
    fn layout_of_what_changed_equals_a_full_one() {
        let mut t = Transcript::default();
        let mut seed = 7_usize;
        for step in 0..1500 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let (what, at) = ((seed >> 33) % 16, (seed >> 40) % (t.len() + 1));
            let status = ["completed", "completed", "completed", "failed", "in_progress"][(seed >> 50) % 5];
            match what {
                0 => t.stream(Item::Agent("text ".into()), || Some(("d".into(), "9:05am".into()))),
                1 => t.stream(Item::Thought("hm".into()), || None),
                2 => t.replace(at, Item::Notice("taken back".into())),
                3 | 4 => t.toggle(at),
                5 => t.toggle_group(at),
                6 if step % 5 == 0 => t.toggle_all(),
                7 => _ = t.find(&format!("n{at} "), usize::MAX),
                // An old call changes, or a new one starts.
                8 | 9 => call(&mut t, at, "changed", status, "x"),
                _ => call(&mut t, step + 10_000, &format!("n{step} {}", "long ".repeat(at % 9)), status, "a\nb"),
            }
            if step % 3 == 0 {
                check(&mut t, 30 + step / 500);
            }
        }
    }

    #[test]
    fn find_opens_the_folded_call_it_lands_in_and_goes_older() {
        let mut t = Transcript::default();
        for i in 0..6 {
            call(&mut t, i, &format!("run {i}"), "completed", if i % 2 == 0 { "the **Needle** here" } else { "x" });
        }
        t.layout(40);
        let mut before = usize::MAX;
        for want in [4, 2, 0] {
            let (first, _) = t.find("needle here", before).unwrap();
            let rows = shown(&mut t, 40);
            assert!(rows[first].contains("Needle here"), "{rows:?}");
            assert_eq!(t.entries.iter().rposition(|e| e.at <= first && e.len() > 0), Some(want));
            before = first;
        }
        assert!(t.find("needle here", before).is_none());
        assert_eq!(t.entries.iter().filter(|e| e.hidden).count(), 3, "the others stay folded");
        // One row, right below a hidden call that also matches.
        let mut t = Transcript::default();
        ["pin", "pin", "pin"].iter().enumerate().for_each(|(i, title)| call(&mut t, i, title, "completed", ""));
        t.layout(40);
        let mut before = usize::MAX;
        for _ in 0..3 {
            before = t.find("pin", before).expect("each one is found").0;
        }
        assert!(t.find("pin", before).is_none());
    }

    /// `cargo test --release -- --ignored --nocapture 5000_entries`
    #[test]
    #[ignore = "measures time"]
    fn drawing_5000_entries() {
        let mut t = Transcript::default();
        for i in 0..5000 {
            if i % 10 == 9 {
                t.push(Item::Agent(format!("Step {i} went **well**.\n\n- one\n- two\n")));
            } else {
                let output = "test some::name::of_a_test ... ok\n".repeat(40);
                call(&mut t, i, &format!("cargo test {i} {}", "--flag value ".repeat(30)), "completed", &output);
            }
        }
        let time = |what: &str, times: u32, work: &mut dyn FnMut()| {
            let start = Instant::now();
            (0..times).for_each(|_| work());
            println!("{what}: {:?}", start.elapsed() / times);
        };
        let mut width = 100;
        time("layout at a new width", 4, &mut || {
            width += 1;
            t.layout(width);
        });
        time("a frame with nothing new", 200, &mut || {
            let rows = t.layout(width);
            assert!(t.rows(rows - 50..rows).count() == 50);
        });
        time("a frame with streamed text", 200, &mut || {
            t.stream(Item::Agent("word ".into()), || None);
            let rows = t.layout(width);
            assert!(t.rows(rows - 5..rows).count() == 5);
        });
        time("a frame with a change to an old call", 200, &mut || {
            call(&mut t, 10, "task", "in_progress", "x");
            let rows = t.layout(width);
            assert!(t.rows(rows - 5..rows).count() == 5);
        });
        time("find a common word nowhere together", 2, &mut || assert!(t.find("test zzz ok", usize::MAX).is_none()));
        time("open everything", 1, &mut || {
            t.toggle_all();
            t.layout(width);
        });
        time("a frame with everything open", 200, &mut || {
            let rows = t.layout(width);
            assert!(t.rows(rows - 50..rows).count() == 50);
        });
        time("find without a match", 2, &mut || assert!(t.find("no such words", usize::MAX).is_none()));
    }
}
