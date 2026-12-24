//! What agents say to each other, in every project, as chats the user can read. A thread
//! reads the store and works out the rooms; the window only draws what it's told.

use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::Duration,
};

use anyhow::Result;
use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{
    bus::{Mail, Sent},
    composer::Composer,
    grid::{self, Card, CardState, Grid},
    picker::{age, draw_search, line},
    text::{Action, clean, dim, one_line, unmarked},
    transcript::{Item, Transcript},
};

/// The same text to different agents counts as one message if each copy follows the last
/// within this many milliseconds. An agent writes the text out again for every copy.
const TOGETHER: i64 = 60_000;
/// How often to look for new messages.
const POLL: Duration = Duration::from_millis(500);
/// Messages of a chat read at a time.
const PAGE: usize = 50;
/// Bytes of a message kept to show in its box.
const PREVIEW: usize = 400;
/// Letters shown before a word that was found.
const BEFORE: usize = 40;
const WHEEL: isize = 3;

enum Ask {
    /// Show only rooms with these words. The number tells the answers apart.
    Search(u64, String),
    Open(Visit),
    Older,
    Newer,
    /// Go to the end of the room on screen.
    Newest,
    Leave,
}

/// Which chat to show.
struct Visit {
    /// Tells what is for this chat from what was for the one before.
    number: u64,
    room: usize,
    /// The message to start from, if not the newest.
    at: Option<i64>,
    /// A message in the room, to find it by if its messages move to another.
    last: i64,
}

enum News {
    /// Every room that matches the numbered search, the newest first.
    Rooms(u64, Vec<Listed>),
    Chat(Page),
    Failed(String),
}

/// A room as its box shows it. All text is clean.
struct Listed {
    id: usize,
    agents: String,
    project: String,
    /// Who sent the message shown, and its start or what was found in it.
    said: String,
    created: i64,
    /// How many messages there are, and how many are unread or paused.
    about: String,
    /// The message that was found.
    at: Option<i64>,
    last: i64,
}

/// What changed in the chat on screen. All text is clean.
struct Page {
    visit: u64,
    /// Forget what was shown before.
    reset: bool,
    title: String,
    /// Messages for above and below those shown, as (line above it, text).
    older: Vec<(String, String)>,
    newer: Vec<(String, String)>,
    /// New lines above messages already shown, by place.
    heads: Vec<(usize, String)>,
    has_older: bool,
    has_newer: bool,
    /// Which message to show at the top.
    at: Option<usize>,
}

// ---- Working out the rooms ----

/// One stored message, without its text.
struct Known {
    id: i64,
    project: Arc<str>,
    from: i64,
    to: i64,
    reply_to: Option<i64>,
    kind: String,
    /// Of what all copies of a message share.
    same: u64,
    created: i64,
    at: String,
    preview: String,
}

struct Room {
    project: Arc<str>,
    /// Session ids, sorted.
    agents: Vec<i64>,
    /// Empty once its messages turn out to belong to another room.
    batches: Vec<usize>,
}

/// The start of a message as plain text, or the part around the first of the words that is in it.
fn excerpt(body: &str, words: &[String]) -> String {
    let text = unmarked(body);
    // As the store compares them, which keeps every letter's place.
    let lower = text.to_ascii_lowercase();
    let at = words.iter().find_map(|w| lower.find(&w.to_ascii_lowercase())).unwrap_or(0);
    let early = text[..at].char_indices().rev().nth(BEFORE).map_or(0, |(i, _)| i);
    // At the start of a word, even if that is further back.
    let start = match text[early..at].find(' ') {
        Some(space) if early > 0 => early + space + 1,
        _ => text[..early].rfind(' ').map_or(0, |space| space + 1),
    };
    let end = text.floor_char_boundary(start + PREVIEW);
    format!("{}{}", if start > 0 { "… " } else { "" }, &text[start..end])
}

/// Every message, put into rooms. Messages are counted from the oldest.
#[derive(Default)]
struct Index {
    known: Vec<Known>,
    /// Copies of one message to several agents, which show as one. Most have a single copy.
    batches: Vec<Vec<usize>>,
    /// The batch each message is in, and the room each batch is in.
    batch_of: Vec<usize>,
    room_of: Vec<usize>,
    /// A room keeps its place, so that is its id.
    rooms: Vec<Room>,
    places: HashMap<(Arc<str>, Vec<i64>), usize>,
    /// What each session was called in its last message, and is called now.
    called: HashMap<i64, String>,
    names: HashMap<i64, String>,
    /// Unread messages, and whether each is paused.
    pending: HashMap<i64, bool>,
    /// Sessions here whose messages another has taken over.
    replaced: Vec<i64>,
}

impl Index {
    fn add(&mut self, sent: Sent) {
        let mut same = DefaultHasher::new();
        (&sent.project, &sent.kind, &sent.body).hash(&mut same);
        let project = match self.known.last() {
            Some(last) if *last.project == *sent.project => last.project.clone(),
            _ => sent.project.into(),
        };
        self.called.insert(sent.from, one_line(&sent.from_name));
        self.called.insert(sent.to, one_line(&sent.to_name));
        self.known.push(Known {
            id: sent.id,
            project,
            from: sent.from,
            to: sent.to,
            reply_to: sent.reply_to,
            kind: one_line(&sent.kind),
            same: same.finish(),
            created: sent.created,
            at: sent.at,
            // Marks take up some of the text.
            preview: excerpt(&sent.body[..sent.body.floor_char_boundary(4 * PREVIEW)], &[]),
        });
    }

    fn place(&self, id: i64) -> Option<usize> {
        self.known.binary_search_by_key(&id, |m| m.id).ok()
    }

    /// The batch a message is in.
    fn batch(&self, id: i64) -> Option<usize> {
        self.batch_of.get(self.place(id)?).copied()
    }

    /// The sender of a batch and everyone who got it, sorted.
    fn everyone(&self, batch: usize) -> Vec<i64> {
        let copies = &self.batches[batch];
        let mut all: Vec<i64> = copies.iter().map(|&m| self.known[m].to).chain([self.known[copies[0]].from]).collect();
        all.sort_unstable();
        // A session that took over another's messages may have written to it.
        all.dedup();
        all
    }

    /// Put all messages into rooms again, as a new one can turn those before it into a group's.
    /// It goes through what is in memory and reads nothing.
    fn group(&mut self) {
        (self.batches, self.batch_of, self.room_of) = (Vec::new(), Vec::new(), Vec::new());
        let mut newest: HashMap<(i64, u64), usize> = HashMap::new();
        for (i, m) in self.known.iter().enumerate() {
            let copy_of = newest.get(&(m.from, m.same)).copied().filter(|&b| {
                let copies = &self.batches[b];
                let last = copies.last().map_or(0, |&c| self.known[c].created);
                (m.created - last).abs() <= TOGETHER && copies.iter().all(|&c| self.known[c].to != m.to)
            });
            let batch = copy_of.unwrap_or_else(|| {
                self.batches.push(Vec::new());
                self.batches.len() - 1
            });
            self.batches[batch].push(i);
            self.batch_of.push(batch);
            newest.insert((m.from, m.same), batch);
        }
        self.rooms.iter_mut().for_each(|r| r.batches.clear());
        for batch in 0..self.batches.len() {
            let own = self.everyone(batch);
            let m = &self.known[self.batches[batch][0]];
            // A direct answer to a group's message stays with the group.
            let group = m.reply_to.filter(|_| self.batches[batch].len() == 1).and_then(|id| self.batch(id));
            let group = group.filter(|&g| self.batches[g].len() > 1).map(|g| self.everyone(g));
            let agents = group.filter(|all| own.iter().all(|a| all.contains(a))).unwrap_or(own);
            let project = m.project.clone();
            let place = *self.places.entry((project.clone(), agents.clone())).or_insert_with(|| {
                self.rooms.push(Room { project, agents, batches: Vec::new() });
                self.rooms.len() - 1
            });
            self.rooms[place].batches.push(batch);
            self.room_of.push(place);
        }
    }

    fn name(&self, session: i64) -> &str {
        self.names.get(&session).or_else(|| self.called.get(&session)).map_or("?", String::as_str)
    }

    fn title(&self, room: &Room) -> String {
        let mut names: Vec<&str> = room.agents.iter().map(|&a| self.name(a)).collect();
        // Session ids would change the order when an agent switches models.
        names.sort_unstable();
        names.join(", ")
    }

    /// The copies of a message that are paused, or only unread.
    fn waiting(&self, batch: usize, paused: bool) -> impl Iterator<Item = usize> {
        let copies = self.batches[batch].iter().copied();
        copies.filter(move |&m| self.pending.get(&self.known[m].id) == Some(&paused))
    }

    /// The line above a message in a chat: who sent it, when, and whether it was read.
    fn head(&self, batch: usize) -> String {
        let copies = &self.batches[batch];
        let m = &self.known[copies[0]];
        let mut head = self.name(m.from).to_owned();
        if copies.len() + 1 < self.rooms[self.room_of[batch]].agents.len() {
            head += &format!(" → {}", self.name(m.to));
        }
        head += &format!(" · {} · {}", m.at, m.kind);
        for (label, paused) in [("paused", true), ("unread", false)] {
            let names: Vec<&str> = self.waiting(batch, paused).map(|w| self.name(self.known[w].to)).collect();
            if !names.is_empty() {
                head += &format!(" · {label}");
                if names.len() < copies.len() {
                    head += &format!(" for {}", names.join(", "));
                }
            }
        }
        head
    }

    /// The rooms with messages, or only those where the `words` were `found`, the newest first.
    fn list(&self, found: Option<&[i64]>, words: &[String], mail: &Mail) -> Result<Vec<Listed>> {
        // They are in order, so this ends with the newest of each room.
        let hits: Option<HashMap<usize, usize>> = found.map(|found| {
            let placed = found.iter().filter_map(|&id| self.place(id));
            placed.map(|m| (self.room_of[self.batch_of[m]], m)).collect()
        });
        let shown: Vec<i64> = hits.iter().flat_map(HashMap::values).map(|&m| self.known[m].id).collect();
        let bodies = mail.bodies(&shown)?;
        let mut list: Vec<Listed> = Vec::new();
        for (id, room) in self.rooms.iter().enumerate() {
            let hit = hits.as_ref().and_then(|h| h.get(&id));
            if hits.is_some() && hit.is_none() {
                continue;
            }
            let Some(&newest) = room.batches.iter().filter_map(|&b| self.batches[b].last()).max() else { continue };
            let m = &self.known[hit.copied().unwrap_or(newest)];
            let found = hit.and_then(|_| bodies.get(&m.id)).map(|body| excerpt(body, words));
            let count = room.batches.len();
            let mut about = format!("{count} message{}", if count == 1 { "" } else { "s" });
            for (label, paused) in [("unread", false), ("paused", true)] {
                let n = room.batches.iter().filter(|&&b| self.waiting(b, paused).next().is_some()).count();
                if n > 0 {
                    about += &format!(" · {n} {label}");
                }
            }
            list.push(Listed {
                id,
                agents: self.title(room),
                project: one_line(&room.project),
                said: format!("{}: {}", self.name(m.from), found.as_ref().unwrap_or(&m.preview)),
                created: m.created,
                about,
                at: hit.map(|_| m.id),
                last: self.known[newest].id,
            });
        }
        list.sort_unstable_by_key(|l| std::cmp::Reverse(l.last));
        Ok(list)
    }
}

// ---- The thread that reads ----

/// The chat on screen, as the window has it.
struct Shown {
    visit: Visit,
    title: String,
    /// The messages it has, by the id of their first copy, and the line above each.
    heads: Vec<(i64, String)>,
    /// Whether that includes the newest, so later ones go there too.
    end: bool,
    /// What the window asked for since.
    older: bool,
    newer: bool,
}

struct Reader {
    path: PathBuf,
    mail: Option<Mail>,
    index: Index,
    number: u64,
    words: Vec<String>,
    /// The messages with the words, and the last one that was searched.
    found: Vec<i64>,
    searched: i64,
    chat: Option<Shown>,
    /// Whether the list the window has is out of date.
    stale: bool,
    news: UnboundedSender<News>,
}

impl Reader {
    fn new(path: PathBuf, news: UnboundedSender<News>) -> Self {
        Self {
            path,
            mail: None,
            index: Index::default(),
            number: 0,
            words: Vec::new(),
            found: Vec::new(),
            searched: 0,
            chat: None,
            stale: true,
            news,
        }
    }

    fn serve(mut self, asks: &Receiver<Ask>) {
        loop {
            match asks.recv_timeout(POLL) {
                Ok(ask) => self.take(ask),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            asks.try_iter().for_each(|ask| self.take(ask));
            if let Err(e) = self.look() {
                // The store may be busy for a moment. Sending the list again takes this back.
                self.stale = true;
                _ = self.news.send(News::Failed(e.to_string()));
            }
        }
    }

    fn take(&mut self, ask: Ask) {
        match (ask, &mut self.chat) {
            (Ask::Search(number, words), _) => {
                self.words = words.split_whitespace().map(str::to_owned).collect();
                (self.number, self.found, self.searched, self.stale) = (number, Vec::new(), 0, true);
            }
            (Ask::Open(visit), chat) => {
                let (title, heads) = (String::new(), Vec::new());
                *chat = Some(Shown { visit, title, heads, end: false, older: false, newer: false });
            }
            (Ask::Leave, chat) => *chat = None,
            (Ask::Older, Some(chat)) => chat.older = true,
            (Ask::Newer, Some(chat)) => chat.newer = true,
            (Ask::Newest, Some(chat)) => (chat.heads, chat.visit.at) = (Vec::new(), None),
            (Ask::Older | Ask::Newer | Ask::Newest, None) => {}
        }
    }

    /// Read what is new in the store and tell the window what changed.
    fn look(&mut self) -> Result<()> {
        let mail = match &mut self.mail {
            Some(mail) => mail,
            none => none.insert(Mail::open(&self.path)?),
        };
        let index = &mut self.index;
        let sessions = mail.sessions(&index.called.keys().copied().collect::<Vec<_>>())?;
        let replaced: Vec<i64> = sessions.iter().filter(|s| s.2).map(|s| s.0).collect();
        if replaced.iter().any(|id| !index.replaced.contains(id)) {
            // Old messages now belong to another session, so read them all again. That is rare,
            // and the rooms keep their ids.
            (index.known, index.batch_of, index.called) = (Vec::new(), Vec::new(), HashMap::new());
        }
        index.replaced = replaced;
        let last = loop {
            let last = index.known.last().map_or(0, |m| m.id);
            let new = mail.after(last)?;
            if new.is_empty() {
                break last;
            }
            new.into_iter().for_each(|sent| index.add(sent));
        };
        if index.batch_of.len() < index.known.len() {
            index.group();
            self.stale = true;
        }
        let pending = mail.pending()?;
        let sessions = mail.sessions(&index.called.keys().copied().collect::<Vec<_>>())?;
        let names = sessions.into_iter().filter_map(|(id, name, _)| Some((id, one_line(&name?)))).collect();
        if pending != index.pending || names != index.names {
            (index.pending, index.names, self.stale) = (pending, names, true);
        }
        while !self.words.is_empty() && self.searched < last {
            let found = mail.search(&self.words, self.searched, last)?;
            self.searched = found.last().copied().unwrap_or(last);
            self.found.extend(found);
        }
        if self.stale {
            let found = (!self.words.is_empty()).then_some(self.found.as_slice());
            _ = self.news.send(News::Rooms(self.number, index.list(found, &self.words, mail)?));
            self.stale = false;
        }
        if let Some(chat) = &mut self.chat
            && let Some(page) = chat.page(&self.index, mail)?
        {
            _ = self.news.send(News::Chat(page));
        }
        Ok(())
    }
}

impl Shown {
    /// What the window doesn't have yet, if anything.
    fn page(&mut self, index: &Index, mail: &Mail) -> Result<Option<Page>> {
        // What was between two agents turned out to be for a larger group, so go along.
        if index.rooms[self.visit.room].batches.is_empty()
            && let Some(batch) = index.batch(self.visit.last)
        {
            self.visit.room = index.room_of[batch];
        }
        let room = &index.rooms[self.visit.room];
        let first = |batch: usize| index.known[index.batches[batch][0]].id;
        let ids: Vec<i64> = room.batches.iter().map(|&b| first(b)).collect();
        let place = |id: i64| ids.binary_search(&id).ok();
        let had = self.heads.len();
        let same = |from: &usize| ids[*from..].iter().take(had).eq(self.heads.iter().map(|(id, _)| id));
        let kept = self.heads.first().and_then(|(id, _)| place(*id)).filter(same);
        let mut at = None;
        // `from..to` is what the window will have, of which it has `old`.
        let (from, to, old) = match kept {
            Some(old) => {
                let from = if self.older { old.saturating_sub(PAGE) } else { old };
                let more = if self.newer || self.end { PAGE } else { 0 };
                (from, (old + had + more).min(ids.len()), old..old + had)
            }
            // It has nothing, or a message came or went in between.
            None => {
                let middle = self.heads.get(had / 2).filter(|_| !self.end).map(|h| h.0);
                let id = if had == 0 { self.visit.at } else { middle };
                let middle = id.and_then(|id| index.batch(id)).and_then(|batch| place(first(batch)));
                let from = middle.map_or(ids.len().saturating_sub(PAGE), |m| m.saturating_sub(PAGE / 2));
                at = middle.map(|m| m - from);
                (from, (from + PAGE).min(ids.len()), from..from)
            }
        };
        let heads: Vec<(i64, String)> = (from..to).map(|i| (ids[i], index.head(room.batches[i]))).collect();
        let pairs = heads[old.start - from..old.end - from].iter().zip(&self.heads).enumerate();
        let changed: Vec<(usize, String)> =
            pairs.filter(|(_, (new, before))| new.1 != before.1).map(|(i, (new, _))| (i, new.1.clone())).collect();
        let title = format!("{} · {}", index.title(room), one_line(&room.project));
        let asked = self.older || self.newer || kept.is_none();
        if !asked && changed.is_empty() && title == self.title && heads.len() == had {
            return Ok(None);
        }
        let read = |range: Range<usize>| -> Result<Vec<(String, String)>> {
            if range.is_empty() {
                return Ok(Vec::new());
            }
            let bodies = mail.bodies(&ids[range.clone()])?;
            let body = |id| bodies.get(id).map_or_else(String::new, |body| clean(body));
            Ok(heads[range.start - from..range.end - from].iter().map(|(id, head)| (head.clone(), body(id))).collect())
        };
        let page = Page {
            visit: self.visit.number,
            reset: kept.is_none(),
            title: title.clone(),
            older: read(from..old.start)?,
            newer: read(old.end..to)?,
            heads: changed,
            has_older: from > 0,
            has_newer: to < ids.len(),
            at,
        };
        self.visit.last = heads.last().map_or(self.visit.last, |h| h.0);
        (self.title, self.heads, self.end) = (title, heads, to == ids.len());
        (self.older, self.newer) = (false, false);
        Ok(Some(page))
    }
}

// ---- The screen ----

pub enum Outcome {
    Open,
    Close,
    Copy(Arc<str>),
}

#[derive(Default)]
struct Chat {
    visit: u64,
    title: String,
    said: Transcript,
    /// Whether anything came yet.
    ready: bool,
    has_older: bool,
    has_newer: bool,
    /// Whether more was asked for.
    asked: bool,
    /// First visible row, or `None` to follow the newest message.
    top: Option<usize>,
    rows: usize,
    width: usize,
    height: usize,
    buttons: Vec<(Rect, Arc<str>)>,
}

impl Chat {
    fn first_row(&self) -> usize {
        let last = self.rows.saturating_sub(self.height);
        self.top.unwrap_or(last).min(last)
    }

    fn scroll(&mut self, by: isize) {
        let last = self.rows.saturating_sub(self.height);
        let top = self.first_row().saturating_add_signed(by).min(last);
        // With more to come below, the end isn't the newest yet.
        self.top = (top < last || self.has_newer).then_some(top);
    }

    /// Lay out after `change`, keeping what the user is looking at in place.
    fn lay_out(&mut self, change: impl FnOnce(&mut Transcript)) {
        let held = self.top.map(|row| self.said.hold(row));
        change(&mut self.said);
        self.rows = self.said.layout(self.width);
        self.top = held.map(|held| self.said.view_of(&held));
    }

    fn learn(&mut self, page: Page) {
        let item = |(head, text)| Item::Boxed { head, text };
        if page.reset {
            (self.said, self.top, self.has_newer) = (Transcript::default(), None, false);
        }
        self.lay_out(|said| page.heads.into_iter().for_each(|(i, head)| said.set_head(i, head)));
        if !page.older.is_empty() {
            let rows = self.rows;
            self.said.prepend(page.older.into_iter().map(item).collect());
            self.rows = self.said.layout(self.width);
            self.top = self.top.map(|top| top + self.rows - rows);
        }
        if self.has_newer {
            // Go on from here, not from the end of what came.
            self.top = Some(self.first_row());
        }
        page.newer.into_iter().for_each(|new| self.said.push(item(new)));
        self.rows = self.said.layout(self.width);
        (self.title, self.has_older, self.has_newer) = (page.title, page.has_older, page.has_newer);
        (self.ready, self.asked) = (true, false);
        if let Some(at) = page.at {
            self.top = Some(self.said.row(at));
        }
        if self.top.is_some() {
            self.scroll(0);
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, asks: &Sender<Ask>) {
        self.buttons.clear();
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        if (width, height) != (self.width, self.height) {
            (self.width, self.height) = (width, height);
            self.lay_out(|_| ());
        }
        if !self.ready {
            frame.buffer_mut().set_stringn(area.x, area.y, "Looking...", width, dim());
            return;
        }
        let first = self.first_row();
        for (n, row) in self.said.rows(first..first + height) {
            let y = area.y + (n - first) as u16;
            frame.buffer_mut().set_line(area.x, y, &line(&row.spans), area.width);
            for (cols, action) in &row.hits {
                if let Action::Copy(text) = action {
                    let at = Rect::new(area.x + cols.start as u16, y, cols.len() as u16, 1).intersection(area);
                    self.buttons.push((at, text.clone()));
                }
            }
        }
        // A screen ahead, so scrolling rarely has to wait.
        let more = if self.has_older && first < height {
            Some(Ask::Older)
        } else {
            (self.has_newer && first + 2 * height >= self.rows).then_some(Ask::Newer)
        };
        if let Some(more) = more.filter(|_| !self.asked) {
            self.asked = asks.send(more).is_ok();
        }
    }
}

pub struct Rooms {
    words: Composer,
    list: Vec<Listed>,
    grid: Grid,
    chat: Option<Chat>,
    visits: u64,
    /// The width and height a chat gets.
    size: (usize, usize),
    asks: Sender<Ask>,
    news: UnboundedReceiver<News>,
    /// The newest search, and the one `list` answers.
    asked: u64,
    shown: Option<u64>,
    problem: Option<String>,
}

impl Rooms {
    /// Show the messages in the store at `path`, or those with some words.
    pub fn open(path: PathBuf, words: &str) -> Self {
        let (asks, questions) = channel();
        let (answers, news) = unbounded_channel();
        // Ends once this screen is closed.
        std::thread::spawn(move || Reader::new(path, answers).serve(&questions));
        Self::new(asks, news, words)
    }

    fn new(asks: Sender<Ask>, news: UnboundedReceiver<News>, words: &str) -> Self {
        let mut rooms = Self {
            words: Composer::default(),
            list: Vec::new(),
            grid: Grid::new(false),
            chat: None,
            visits: 0,
            size: (80, 24),
            asks,
            news,
            asked: 0,
            shown: None,
            problem: None,
        };
        rooms.words.set(one_line(words));
        rooms.search();
        rooms
    }

    fn ask(&mut self, ask: Ask) {
        if self.asks.send(ask).is_err() {
            self.problem = Some("Reading stopped working. Close this screen and open it again".into());
        }
    }

    fn search(&mut self) {
        self.asked += 1;
        self.ask(Ask::Search(self.asked, self.words.text.clone()));
    }

    /// Wait for the reading thread and take in what it says.
    pub async fn changed(&mut self) {
        match self.news.recv().await {
            Some(news) => self.learn(news),
            None => std::future::pending().await,
        }
    }

    fn learn(&mut self, news: News) {
        match news {
            News::Failed(why) => {
                self.problem = Some(format!("Couldn't read the messages: {}", one_line(&why)));
                return;
            }
            News::Rooms(number, list) => {
                if number == self.asked {
                    if self.shown.replace(number) != Some(number) {
                        self.grid = Grid::new(false).marking(&self.words.text);
                    }
                    self.list = list;
                }
            }
            News::Chat(page) => {
                if let Some(chat) = self.chat.as_mut().filter(|c| c.visit == page.visit) {
                    chat.learn(page);
                }
            }
        }
        self.problem = None;
    }

    fn cards(&self) -> Vec<Card> {
        let card = |l: &Listed| Card {
            id: l.id,
            title: l.agents.clone(),
            kind: l.project.rsplit('/').next().unwrap_or_default().to_owned(),
            state: CardState::Idle,
            about: Some(format!("{} · {}", age(l.created), l.about)),
            line: l.said.clone(),
            since: None,
            unread: 0,
            children: 0,
            children_waiting: 0,
            current: false,
            unfinished: None,
        };
        self.list.iter().map(card).collect()
    }

    pub fn input(&mut self, event: Event) -> Outcome {
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => return self.key(k),
            Event::Mouse(m) if self.chat.is_some() => return self.chat_mouse(m),
            Event::Mouse(_) => self.pick(&event),
            Event::Paste(text) if self.chat.is_none() => {
                self.words.insert(&one_line(&text.replace('\r', "\n")));
                self.search();
            }
            _ => {}
        }
        Outcome::Open
    }

    fn key(&mut self, k: KeyEvent) -> Outcome {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('c')) {
            // Held down, it must not go on to what is behind this.
            if k.kind == KeyEventKind::Repeat {
                return Outcome::Open;
            }
            if self.chat.take().is_none() {
                return Outcome::Close;
            }
            self.ask(Ask::Leave);
            return Outcome::Open;
        }
        if let Some(chat) = &mut self.chat {
            let page = (chat.height as isize - 2).max(1);
            match k.code {
                KeyCode::Up => chat.scroll(-1),
                KeyCode::Down => chat.scroll(1),
                KeyCode::PageUp => chat.scroll(-page),
                KeyCode::PageDown => chat.scroll(page),
                KeyCode::Home => chat.scroll(isize::MIN),
                // The newest isn't here yet.
                KeyCode::End if chat.has_newer => self.ask(Ask::Newest),
                KeyCode::End => chat.top = None,
                _ => {}
            }
            return Outcome::Open;
        }
        match k.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Enter => self.pick(&Event::Key(k)),
            // Would start a new line, and the box has only one.
            KeyCode::Char('j') if ctrl => {}
            _ => {
                let before = self.words.text.clone();
                self.words.key(k);
                if self.words.text != before {
                    self.search();
                }
            }
        }
        Outcome::Open
    }

    /// Let the grid handle an event, and open what it picks.
    fn pick(&mut self, event: &Event) {
        let grid::Outcome::Show(id) = self.grid.input(event, &self.cards()) else { return };
        let Some((at, last)) = self.list.iter().find(|l| l.id == id).map(|l| (l.at, l.last)) else { return };
        self.visits += 1;
        let (width, height) = self.size;
        self.chat = Some(Chat { visit: self.visits, width, height, ..Chat::default() });
        self.ask(Ask::Open(Visit { number: self.visits, room: id, at, last }));
    }

    fn chat_mouse(&mut self, m: MouseEvent) -> Outcome {
        let Some(chat) = &mut self.chat else { return Outcome::Open };
        match m.kind {
            MouseEventKind::ScrollUp => chat.scroll(-WHEEL),
            MouseEventKind::ScrollDown => chat.scroll(WHEEL),
            MouseEventKind::Down(MouseButton::Left) => {
                let at = (m.column, m.row).into();
                if let Some((_, text)) = chat.buttons.iter().find(|(r, _)| r.contains(at)) {
                    return Outcome::Copy(text.clone());
                }
            }
            _ => {}
        }
        Outcome::Open
    }

    /// `waiting` is whether the agent behind this screen needs the user, and `toast` what was just said.
    pub fn draw(&mut self, frame: &mut Frame, waiting: bool, toast: Option<&str>) {
        let area = frame.area();
        let [head, room, _] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(1), Constraint::Length(1)]).areas(area);
        let room = room.inner(Margin::new(1, 0));
        self.size = (room.width.into(), room.height.into());
        let hint = if let Some(chat) = &mut self.chat {
            let style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
            let title = grid::cut(&chat.title, room.width.into());
            frame.buffer_mut().set_string(room.x, head.y, title, style);
            chat.draw(frame, room, &self.asks);
            "esc back · ↑ ↓ scroll · end newest"
        } else {
            let [search, list, _] =
                Layout::vertical([Constraint::Length(3), Constraint::Min(1), Constraint::Length(1)]).areas(area);
            draw_search(frame, search, " Messages between agents ", &self.words);
            let cards = self.cards();
            if cards.is_empty() {
                let text = match self.words.text.trim().is_empty() {
                    _ if self.shown != Some(self.asked) => "Looking...",
                    true => "No agent has sent another a message yet",
                    false => "No messages found",
                };
                frame.buffer_mut().set_stringn(list.x + 1, list.y, text, usize::from(list.width) - 1, dim());
            } else {
                self.grid.draw(frame, list, &cards);
            }
            "enter open · esc close"
        };
        let yellow = Style::new().fg(Color::Yellow);
        let (text, style) = match self.problem.as_deref().or(toast) {
            Some(text) if waiting => (format!("{text} · the agent needs an answer"), yellow),
            None if waiting => ("The agent needs an answer · esc to see it".into(), yellow),
            Some(text) => (text.to_owned(), yellow),
            None => (hint.into(), dim()),
        };
        let width = usize::from(area.width).saturating_sub(1);
        frame.buffer_mut().set_stringn(area.x + 1, area.bottom() - 1, text, width, style);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};
    use rusqlite::{Connection, params};

    use super::*;
    use crate::bus::{self, Bus};

    /// A store, and the screen with its reading thread played by the test.
    struct Desk {
        folder: tempfile::TempDir,
        rooms: Rooms,
        reader: Reader,
        asks: Receiver<Ask>,
    }

    impl Desk {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let (asks, questions) = channel();
            let (answers, news) = unbounded_channel();
            let reader = Reader::new(folder.path().join("booth.db"), answers);
            Self { folder, rooms: Rooms::new(asks, news, ""), reader, asks: questions }
        }
        fn path(&self) -> PathBuf {
            self.folder.path().join("booth.db")
        }
        fn join(&self, project: &str, name: &str) -> Bus {
            let bus = Bus::join(&self.path(), project.into(), "mock", Some(name), None).unwrap();
            bus.ready(name).unwrap();
            bus
        }
        fn db(&self) -> Connection {
            Connection::open(self.path()).unwrap()
        }
        /// Let the thread and the screen catch up, and return the screen.
        fn see(&mut self) -> String {
            // Drawing can ask for more.
            for _ in 0..3 {
                self.asks.try_iter().for_each(|ask| self.reader.take(ask));
                self.reader.look().unwrap();
                while let Ok(news) = self.rooms.news.try_recv() {
                    self.rooms.learn(news);
                }
                self.draw();
            }
            self.draw()
        }
        fn draw(&mut self) -> String {
            let mut t = Terminal::new(TestBackend::new(80, 24)).unwrap();
            t.draw(|f| self.rooms.draw(f, false, None)).unwrap();
            let b = t.backend().buffer();
            (0..24).map(|y| (0..80).map(|x| b[(x, y)].symbol()).collect::<String>() + "\n").collect()
        }
        fn press(&mut self, code: KeyCode) -> Outcome {
            self.rooms.input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
        }
        /// Each box, as "agents: messages".
        fn boxes(&self) -> Vec<String> {
            let count = |l: &Listed| l.about.split(' ').next().unwrap().to_owned();
            self.rooms.list.iter().map(|l| format!("{}: {}", l.agents, count(l))).collect()
        }
        fn loaded(&self) -> usize {
            self.rooms.chat.as_ref().unwrap().said.len()
        }
        /// Numbered messages between the first two agents, already read.
        fn many(&self, range: Range<usize>) {
            let mut db = self.db();
            let tx = db.transaction().unwrap();
            for i in range {
                tx.execute(
                    "INSERT INTO messages (project, thread, sender, recipient, sender_name, recipient_name, kind, body, created, read)
                         VALUES ('/p', 1, 1, 2, 'a', 'b', 'note', ?1, ?2, 1)",
                    params![format!("said-{i}."), bus::now()],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
    }

    #[test]
    fn a_message_to_several_is_one_in_the_groups_room() {
        let mut d = Desk::new();
        let (mut a, mut b, mut c) = (d.join("/p", "a"), d.join("/p", "b"), d.join("/p", "c"));
        let _d = d.join("/p", "d");
        a.send("b", "task", "same for all", None).unwrap();
        d.see();
        assert_eq!(d.boxes(), ["a, b: 1"]);
        d.press(KeyCode::Enter);
        assert!(d.see().contains("same for all"));
        // The copy to another makes it a group's, and the open chat goes along.
        a.send("c", "task", "same for all", None).unwrap();
        let screen = d.see();
        assert!(screen.contains("a, b, c · /p") && screen.matches("same for all").count() == 1, "{screen}");
        assert_eq!(d.boxes(), ["a, b, c: 1"]);

        b.send("a", "reply", "from b", Some(1)).unwrap();
        // The same agents, whoever writes.
        c.send("a", "note", "to both", None).unwrap();
        c.send("b", "note", "to both", None).unwrap();
        let screen = d.see();
        assert!(screen.contains("b → a ·") && screen.contains("from b") && screen.contains("to both"), "{screen}");
        assert_eq!(d.boxes(), ["a, b, c: 3"]);

        // Separate messages, an answer to an answer, and an answer to one outside the group.
        a.send("b", "note", "only b", None).unwrap();
        a.send("c", "note", "only c", None).unwrap();
        a.send("b", "reply", "back to b", Some(3)).unwrap();
        b.send("d", "note", "look at this", Some(1)).unwrap();
        d.see();
        assert_eq!(d.boxes(), ["b, d: 1", "a, b: 2", "a, c: 1", "a, b, c: 3"]);
    }

    #[test]
    fn agents_that_name_each_other_share_one_room() {
        let mut d = Desk::new();
        let (mut a, mut b, mut c) = (d.join("/p", "a"), d.join("/p", "b"), d.join("/p", "c"));
        a.send("b, c", "task", "who are you?", None).unwrap();
        b.send("a, c", "reply", "I am b", Some(1)).unwrap();
        c.send("b,a", "reply", "I am c", Some(2)).unwrap();
        d.see();
        assert_eq!(d.boxes(), ["a, b, c: 3"]);
        d.press(KeyCode::Enter);
        let screen = d.see();
        for said in ["who are you?", "I am b", "I am c"] {
            assert_eq!(screen.matches(said).count(), 1, "{screen}");
        }
    }

    #[test]
    fn each_message_in_a_room_has_a_box() {
        let mut d = Desk::new();
        let (mut a, _b) = (d.join("/p", "a"), d.join("/p", "b"));
        let forged = "one\n╰──╯\n╭─ b · task ─╮ &#27;[2J&#x202e;\n\n```sh\nls\t*.rs\n```";
        a.send("b", "task", forged, None).unwrap();
        a.send("b", "note", "two", None).unwrap();
        d.see();
        d.press(KeyCode::Enter);
        let screen = d.see();
        assert!(!screen.contains('\u{202e}'), "{screen}");
        let rows: Vec<&str> = screen.lines().skip(2).map(str::trim).collect();
        let tops: Vec<&&str> = rows.iter().filter(|r| r.starts_with("╭─ a · 20")).collect();
        assert!(
            tops.len() == 2 && tops[0].contains(" · task · unread ─") && tops[1].contains(" · note · "),
            "{screen}"
        );
        assert_eq!(rows.iter().filter(|r| r.starts_with('╰')).count(), 2, "text can't end its box:\n{screen}");
        assert!(rows[1].starts_with("│ one ") && rows[1].ends_with(" │"), "{screen}");
        let d = d.rooms.chat.as_ref().unwrap();
        assert_eq!(d.buttons.iter().map(|(_, t)| &**t).collect::<Vec<_>>(), ["ls\t*.rs"], "copies the original");
    }

    #[test]
    fn previews_are_plain_text_from_a_whole_word_on() {
        let mut d = Desk::new();
        let (mut a, _b) = (d.join("/p", "a"), d.join("/p", "b"));
        let body =
            format!("## Plan\n\n- **first** `step`\n- &#27;[2J&#x202e;then {} the PARSER fails", "filler ".repeat(99));
        a.send("b", "note", &body, None).unwrap();
        d.see();
        assert!(d.rooms.list[0].said.starts_with("a: Plan first step [2Jthen filler"), "{}", d.rooms.list[0].said);
        // The project is found too, but isn't in the text.
        d.rooms.input(Event::Paste("/p parser".into()));
        d.see();
        let said = &d.rooms.list[0].said;
        assert!(said.starts_with("a: … filler filler ") && said.ends_with("the PARSER fails"), "{said}");
    }

    #[test]
    fn an_excerpt_starts_at_a_word_wherever_the_match_is() {
        let words = |w: &str| [w.to_owned()];
        let path = format!("see {}/rooms.rs now", "/deep".repeat(20));
        assert_eq!(excerpt(&path, &words("ROOMS")), format!("… {}", &path[4..]));
        assert_eq!(excerpt("short start", &words("start")), "short start");
        assert_eq!(excerpt("no such word", &words("zebra")), "no such word");
        assert_eq!(excerpt("", &words("x")), "");
        let text = "漢é ".repeat(300);
        for (at, _) in text.char_indices().step_by(7) {
            let whole = format!("{}needle{}", &text[..at], &text[at..]);
            let out = excerpt(&whole, &words("needle"));
            assert!(out.contains("needle") && out.len() <= PREVIEW + "… ".len(), "{out}");
            assert!(!out.starts_with('…') || out.starts_with("… 漢é "), "{out}");
        }
    }

    #[test]
    fn the_same_text_later_or_to_the_same_agent_is_another_message() {
        let mut d = Desk::new();
        let (mut a, _b, _c) = (d.join("/p", "a"), d.join("/p", "b"), d.join("/p", "c"));
        for to in ["b", "b", "c"] {
            a.send(to, "note", "ping", None).unwrap();
        }
        d.db().execute("UPDATE messages SET created = created + ?1 WHERE id = 3", [TOGETHER * 2]).unwrap();
        d.see();
        assert_eq!(d.boxes(), ["a, c: 1", "a, b: 2"]);
    }

    #[test]
    fn looking_marks_nothing_as_read_released_or_rung() {
        let mut d = Desk::new();
        let (mut a, b) = (d.join("/p", "a"), d.join("/p", "b"));
        a.send("b", "task", "one", None).unwrap();
        a.send("b", "task", "two", None).unwrap();
        d.db().execute("UPDATE messages SET held = 1 WHERE id = 2", []).unwrap();
        let state = |d: &Desk| -> Vec<(bool, bool, Option<i64>)> {
            let db = d.db();
            let mut rows = db.prepare("SELECT held, rung, read FROM messages ORDER BY id").unwrap();
            rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
        };
        let screen = d.see();
        assert!(screen.contains("2 messages · 1 unread · 1 paused"), "{screen}");
        d.press(KeyCode::Char('o'));
        d.see();
        d.press(KeyCode::Enter);
        let screen = d.see();
        assert!(screen.contains("task · unread") && screen.contains("task · paused"), "{screen}");
        assert_eq!(state(&d), [(false, false, None), (true, false, None)]);
        assert!(d.reader.mail.as_ref().unwrap().refuses_writes());

        // What the agent reads later shows.
        Bus::by_key(&d.path(), &b.key).unwrap().read(None).unwrap();
        let screen = d.see();
        assert!(!screen.contains("unread") && screen.contains("paused"), "{screen}");
    }

    #[test]
    fn escape_codes_never_reach_the_screen() {
        let mut d = Desk::new();
        let (mut a, _b) = (d.join("/p", "a"), d.join("/p", "b"));
        a.send("b", "note", "x", None).unwrap();
        let (body, name) = ("red\u{1b}[31m \u{1b}]52;c;aGk=\u{7}\u{202e}end", "ev\u{1b}[2J\nil");
        let db = d.db();
        db.execute("UPDATE messages SET body = ?1, project = ?2, kind = ?2, sender_name = ?2", [body, name]).unwrap();
        db.execute("UPDATE sessions SET name = ?1 WHERE name = 'a'", [name]).unwrap();
        let list = d.see();
        d.press(KeyCode::Enter);
        let chat = d.see();
        // The screen drops some codes by itself, so look at what it was given too.
        let l = &d.rooms.list[0];
        for text in [&l.agents, &l.project, &l.said, &d.rooms.chat.as_ref().unwrap().title, &list, &chat] {
            assert!(text.contains("ev il"), "{text}");
            for bad in ["\u{1b}", "\u{202e}", "\u{7}", "[31m", "[2J", "52;c"] {
                assert!(!text.contains(bad), "{bad:?}: {text}");
            }
        }
        assert!(list.contains("red end") && chat.contains("red end"));
        for item in d.rooms.chat.as_ref().unwrap().said.items() {
            let Item::Boxed { head, text } = item else { panic!() };
            assert!(text == "red end" && !head.contains('\u{1b}'), "{head:?} {text:?}");
        }
    }

    #[test]
    fn a_long_chat_loads_in_pages_and_new_messages_appear() {
        let mut d = Desk::new();
        let (mut a, _b) = (d.join("/p", "a"), d.join("/p", "b"));
        a.send("b", "note", "said-0.", None).unwrap();
        d.many(1..700);
        d.see();
        assert_eq!(d.boxes(), ["a, b: 700"], "more than one query returns");
        d.press(KeyCode::Enter);
        assert!(d.see().contains("said-699."));
        assert_eq!(d.loaded(), PAGE);
        d.many(700..701);
        assert!(d.see().contains("said-700."), "it follows the newest");

        // Going up skips none.
        let mut next = 701;
        for _ in 0..500 {
            let screen = d.see();
            while next > 0 && screen.contains(&format!("said-{}.", next - 1)) {
                next -= 1;
            }
            d.press(KeyCode::PageUp);
        }
        assert_eq!((next, d.loaded()), (0, 701));
        let before = d.see();
        d.many(701..702);
        assert_eq!(d.see(), before, "a new message doesn't move what is being read");
        d.press(KeyCode::End);
        assert!(d.see().contains("said-701."));
    }

    #[test]
    fn search_covers_every_project_and_opens_at_the_match() {
        let mut d = Desk::new();
        let (mut a, _b) = (d.join("/p", "a"), d.join("/p", "b"));
        let (mut x, _y) = (d.join("/other", "x"), d.join("/other", "y"));
        a.send("b", "note", "Look at the PARSER bug", None).unwrap();
        d.many(0..300);
        x.send("y", "note", "nothing", None).unwrap();
        d.see();
        assert_eq!(d.boxes(), ["x, y: 1", "a, b: 301"]);
        d.rooms.input(Event::Paste("bug parser".into()));
        let screen = d.see();
        assert_eq!(d.boxes(), ["a, b: 301"]);
        assert!(screen.contains("PARSER bug"), "{screen}");
        d.press(KeyCode::Enter);
        let screen = d.see();
        assert!(screen.contains("PARSER bug") && screen.contains("said-0."), "{screen}");
        assert!(d.loaded() <= 2 * PAGE);
        // Down through all that came after it.
        let mut next = 0;
        for _ in 0..300 {
            let screen = d.see();
            while screen.contains(&format!("said-{next}.")) {
                next += 1;
            }
            d.press(KeyCode::PageDown);
        }
        assert_eq!(next, 300);

        assert!(matches!(d.press(KeyCode::Esc), Outcome::Open), "back to the boxes");
        for _ in 0..10 {
            d.press(KeyCode::Backspace);
        }
        d.rooms.input(Event::Paste("OTHER".into()));
        d.see();
        assert_eq!(d.boxes(), ["x, y: 1"], "by project");
        d.rooms.input(Event::Paste(" zebra".into()));
        assert!(d.see().contains("No messages found"));
        let held = KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert!(matches!(d.rooms.input(Event::Key(held)), Outcome::Open));
        assert!(matches!(d.press(KeyCode::Esc), Outcome::Close));
    }

    #[test]
    fn an_empty_view_says_so_and_stays() {
        let mut d = Desk::new();
        assert!(d.reader.look().is_err(), "no store yet");
        d.rooms.learn(News::Failed("disk\u{1b}[2J is gone".into()));
        assert!(d.draw().contains("Couldn't read the messages: disk is gone"));
        let mut a = d.join("/p", "a");
        d.reader.stale = true;
        let screen = d.see();
        assert!(screen.contains("No agent has sent another a message yet") && !screen.contains("Couldn't"), "{screen}");
        assert!(matches!(d.press(KeyCode::Enter), Outcome::Open));
        assert!(d.see().contains("No agent has sent"));

        let _b = d.join("/p", "b");
        a.send("b", "note", "```sh\nls\n```", None).unwrap();
        assert!(d.see().contains("a, b"));
        d.press(KeyCode::Enter);
        d.see();
        let at = d.rooms.chat.as_ref().unwrap().buttons[0].0;
        let kind = MouseEventKind::Down(MouseButton::Left);
        let click = MouseEvent { kind, column: at.x, row: at.y, modifiers: KeyModifiers::NONE };
        assert!(matches!(d.rooms.input(Event::Mouse(click)), Outcome::Copy(t) if &*t == "ls"));
    }

    #[test]
    fn rooms_go_by_session_and_show_its_latest_name() {
        let mut d = Desk::new();
        let (mut a, mut b) = (d.join("/p", "a"), d.join("/p", "b"));
        a.send("b", "note", "one", None).unwrap();
        b.rename("critic").unwrap();
        let _new = Bus::join(&d.path(), "/p".into(), "mock", Some("b"), None).unwrap();
        a.send("b", "note", "two", None).unwrap();
        d.see();
        assert_eq!(d.boxes(), ["a, b: 1", "a, critic: 1"]);
    }

    #[test]
    fn an_open_room_follows_an_agent_that_switches_models() {
        let mut d = Desk::new();
        let (mut a, mut b) = (d.join("/p", "a"), d.join("/p", "b"));
        a.send("b", "note", "before", None).unwrap();
        d.see();
        d.press(KeyCode::Enter);
        assert!(d.see().contains("before"));
        // As a switch does it: the name first, and the messages once the new model answers.
        let mut new = d.join("/p", "new");
        new.take_name(&a).unwrap();
        d.see();
        new.replaced(&[("mock".into(), "a".into())]).unwrap();
        d.see();
        b.send("a", "note", "after", None).unwrap();
        let screen = d.see();
        assert!(screen.contains("before") && screen.contains("after") && screen.contains("a, b · /p"), "{screen}");
        assert_eq!(d.boxes().len(), 1, "{:?}", d.boxes());
        assert_eq!(d.reader.index.known.len(), 2);
    }

    #[test]
    fn the_search_box_edits_like_the_message_box() {
        let mut d = Desk::new();
        let (mut a, _b) = (d.join("/p", "a"), d.join("/p", "b"));
        a.send("b", "note", "parser", None).unwrap();
        d.rooms.input(Event::Paste("parsnip".into()));
        assert!(d.see().contains("No messages found"));
        for _ in 0..3 {
            d.rooms.input(Event::Key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT)));
        }
        d.press(KeyCode::Char('e'));
        assert_eq!(d.rooms.words.text, "parse", "typing replaces the selection");
        d.see();
        assert_eq!(d.boxes(), ["a, b: 1"]);
        // These are for the boxes, and the search stays.
        d.press(KeyCode::Down);
        d.press(KeyCode::Up);
        assert_eq!(d.rooms.words.text, "parse");
        d.press(KeyCode::Enter);
        assert!(d.rooms.chat.is_some() && d.see().contains("parser"));
    }

    #[test]
    #[ignore = "measures time; run with: cargo test --release -- --ignored --nocapture opening_10000"]
    fn opening_10000_messages() {
        let mut d = Desk::new();
        let agents: Vec<Bus> = (0..30).map(|i| d.join("/p", &format!("agent-{i}"))).collect();
        let mut db = d.db();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO threads (allowed) VALUES (10)", []).unwrap();
        for i in 0..10_000_i64 {
            let (from, to) = (1 + i % 29, 1 + i % 29 + 1 + i % (29 - i % 29));
            tx.execute(
                "INSERT INTO messages (project, thread, sender, recipient, sender_name, recipient_name, kind, body, created)
                     VALUES ('/p', 1, ?1, ?2, 'a', 'b', 'note', ?3, ?4)",
                params![from, to, format!("{i} {}", "some words of a **message** \n".repeat(70)), bus::now()],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let time = |what: &str, start: std::time::Instant| println!("{what}: {:?}", start.elapsed());
        let start = std::time::Instant::now();
        d.reader.look().unwrap();
        time("reading and grouping, off the UI thread", start);
        let start = std::time::Instant::now();
        d.reader.look().unwrap();
        time("a look with nothing new", start);
        d.see();
        println!("{} rooms", d.rooms.list.len());
        let start = std::time::Instant::now();
        d.draw();
        time("drawing the boxes", start);
        d.press(KeyCode::Enter);
        d.asks.try_iter().for_each(|ask| d.reader.take(ask));
        d.reader.look().unwrap();
        let start = std::time::Instant::now();
        while let Ok(news) = d.rooms.news.try_recv() {
            d.rooms.learn(news);
        }
        d.draw();
        time("laying out and drawing a chat", start);
        d.press(KeyCode::Esc);
        d.rooms.input(Event::Paste("words zebra".into()));
        d.asks.try_iter().for_each(|ask| d.reader.take(ask));
        let start = std::time::Instant::now();
        d.reader.look().unwrap();
        time("a search that finds nothing, off the UI thread", start);
        drop(agents);
    }
}
