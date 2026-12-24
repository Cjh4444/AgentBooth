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
    text::{Action, clean, dim, one_line},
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
            preview: one_line(&sent.body[..sent.body.floor_char_boundary(PREVIEW)]),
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
        room.agents.iter().map(|&a| self.name(a)).collect::<Vec<_>>().join(", ")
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

    /// The rooms with messages, or only those where something was `found`, the newest first.
    fn list(&self, found: Option<&[(i64, String)]>) -> Vec<Listed> {
        // They are in order, so this ends with the newest of each room.
        let hits: Option<HashMap<usize, (usize, &str)>> = found.map(|found| {
            let placed = found.iter().filter_map(|(id, text)| Some((self.place(*id)?, text.as_str())));
            placed.map(|(m, text)| (self.room_of[self.batch_of[m]], (m, text))).collect()
        });
        let mut list: Vec<Listed> = Vec::new();
        for (id, room) in self.rooms.iter().enumerate() {
            let hit = hits.as_ref().and_then(|h| h.get(&id));
            if hits.is_some() && hit.is_none() {
                continue;
            }
            let Some(&newest) = room.batches.iter().filter_map(|&b| self.batches[b].last()).max() else { continue };
            let m = &self.known[hit.map_or(newest, |h| h.0)];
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
                said: format!("{}: {}", self.name(m.from), hit.map_or(m.preview.as_str(), |h| h.1)),
                created: m.created,
                about,
                at: hit.map(|_| m.id),
                last: self.known[newest].id,
            });
        }
        list.sort_unstable_by_key(|l| std::cmp::Reverse(l.last));
        list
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
    found: Vec<(i64, String)>,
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
        let mut names = mail.names(&index.called.keys().copied().collect::<Vec<_>>())?;
        names.values_mut().for_each(|name| *name = one_line(name));
        if pending != index.pending || names != index.names {
            (index.pending, index.names, self.stale) = (pending, names, true);
        }
        let words: Vec<&str> = self.words.iter().map(String::as_str).collect();
        while !words.is_empty() && self.searched < last {
            let found = mail.search(&words, self.searched, last)?;
            self.searched = found.last().map_or(last, |(id, _)| *id);
            self.found.extend(found.into_iter().map(|(id, text)| (id, one_line(&text))));
        }
        if self.stale {
            let found = (!words.is_empty()).then_some(self.found.as_slice());
            _ = self.news.send(News::Rooms(self.number, index.list(found)));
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
        let item = |(head, text)| Item::Message { head, text };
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
                        self.grid = Grid::new(false);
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
