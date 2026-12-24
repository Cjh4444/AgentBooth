//! The screen that finds an earlier session and opens it again.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
};

use anyhow::{Result, ensure};
use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    bus::{self, Bus},
    composer::Composer,
    config,
    history::{Filter, History, Hit, Session, valid_id},
    text::{Spans, dim, one_line},
};

/// A question for the search thread. Only the newest one matters.
pub struct Ask {
    number: u64,
    words: String,
    agent: Option<String>,
    /// Only sessions from this project.
    here: bool,
}

pub enum News {
    Found(u64, Result<Vec<Hit>, String>),
    /// The index has caught up with the conversations on disk.
    Refreshed(Result<(), String>),
}

#[derive(Debug)]
pub enum Outcome {
    Open,
    Close,
    Resume(Session),
}

#[derive(Clone, Copy)]
enum Target {
    Hit(usize),
    Agent,
    Folder,
}

pub struct Picker {
    words: Composer,
    /// The agents seen so far, this window's first.
    agents: Vec<String>,
    /// Which of them to show, or `None` for all.
    agent: Option<usize>,
    here: bool,
    hits: Vec<Hit>,
    selected: usize,
    /// The first result on the screen.
    top: usize,
    /// How many results fit.
    fits: usize,
    asks: Sender<Ask>,
    news: UnboundedReceiver<News>,
    /// The newest question, and the one `hits` answers.
    asked: u64,
    shown: u64,
    refreshing: bool,
    message: Option<String>,
    targets: Vec<(Rect, Target)>,
}

/// Whether a session can be opened here. `store` is the one windows register in.
pub fn check(session: &Session, store: &Path) -> Result<()> {
    ensure!(valid_id(&session.id), "This session's id has characters booth doesn't accept");
    ensure!(!session.folder.as_os_str().is_empty(), "booth doesn't know which folder this session was in");
    ensure!(
        session.folder.is_absolute() && session.folder.is_dir(),
        "Its folder is gone: {}",
        one_line(&session.folder.to_string_lossy())
    );
    // Without the store booth still runs, it just can't see other windows.
    ensure!(
        !Bus::is_open(store, &session.agent, &session.id).unwrap_or(false),
        "This session is already open in another window"
    );
    Ok(())
}

/// Answer questions, and bring the index up to date, away from the UI thread.
fn serve(store: PathBuf, home: PathBuf, cwd: PathBuf, asks: Receiver<Ask>, news: UnboundedSender<News>) {
    let (refreshed, paths) = (news.clone(), (store.clone(), home.clone()));
    std::thread::spawn(move || {
        let result = History::open(&paths.0, &paths.1).and_then(|mut h| h.refresh());
        _ = refreshed.send(News::Refreshed(result.map_err(|e| e.to_string())));
    });
    std::thread::spawn(move || {
        let project = PathBuf::from(bus::project(&cwd));
        let history = History::open(&store, &home).map_err(|e| e.to_string());
        while let Ok(mut ask) = asks.recv() {
            while let Ok(newer) = asks.try_recv() {
                ask = newer;
            }
            let filter = Filter { agent: ask.agent, folder: ask.here.then(|| project.clone()), since: None };
            let found = history.as_ref().map_err(String::clone).and_then(|h| {
                let found = if ask.words.is_empty() {
                    let plain = |session| Hit { session, snippet: String::new(), matches: Vec::new() };
                    h.sessions(&filter).map(|s| s.into_iter().map(plain).collect())
                } else {
                    h.search(&ask.words, &filter)
                };
                found.map_err(|e| e.to_string())
            });
            if news.send(News::Found(ask.number, found)).is_err() {
                break;
            }
        }
    });
}

impl Picker {
    /// Search the index at `store`, which covers the conversations under `home`.
    pub fn open(store: PathBuf, home: PathBuf, cwd: PathBuf, agent: &str, words: &str) -> Self {
        let (asks, questions) = channel();
        let (answers, news) = unbounded_channel();
        serve(store, home, cwd, questions, answers);
        Self::new(asks, news, agent, words)
    }

    fn new(asks: Sender<Ask>, news: UnboundedReceiver<News>, agent: &str, words: &str) -> Self {
        let mut picker = Self {
            words: Composer::default(),
            agents: vec![agent.to_owned()],
            agent: None,
            here: false,
            hits: Vec::new(),
            selected: 0,
            top: 0,
            fits: 1,
            asks,
            news,
            asked: 0,
            shown: 0,
            refreshing: true,
            message: None,
            targets: Vec::new(),
        };
        picker.words.set(one_line(words));
        picker.ask();
        picker
    }

    /// Show why a session can't be opened, or what is happening.
    pub fn say(&mut self, text: &str) {
        self.message = Some(one_line(text));
    }

    fn ask(&mut self) {
        self.asked += 1;
        self.send();
    }

    fn send(&mut self) {
        let agent = self.agent.and_then(|i| self.agents.get(i)).cloned();
        let words = self.words.text.trim().to_owned();
        if self.asks.send(Ask { number: self.asked, words, agent, here: self.here }).is_err() {
            self.say("Searching stopped working. Close this screen and open it again");
        }
    }

    /// Wait for the search thread and take in what it says.
    pub async fn changed(&mut self) {
        match self.news.recv().await {
            Some(news) => self.learn(news),
            None => std::future::pending().await,
        }
    }

    fn learn(&mut self, news: News) {
        match news {
            News::Refreshed(result) => {
                self.refreshing = false;
                if let Err(e) = result {
                    self.say(&format!("Couldn't read the newest conversations: {e}"));
                }
                // The same question again, so the selection stays where it is.
                self.send();
            }
            News::Found(number, _) if number != self.asked => {}
            News::Found(number, Err(e)) => {
                self.shown = number;
                self.hits.clear();
                self.say(&format!("Couldn't search: {e}"));
            }
            News::Found(number, Ok(hits)) => {
                let key = |h: &Hit| (h.session.agent.clone(), h.session.id.clone());
                let old = self.hits.get(self.selected).filter(|_| number == self.shown).map(key);
                self.shown = number;
                self.hits = hits;
                match old {
                    Some(old) => {
                        self.selected = self.hits.iter().position(|h| key(h) == old).unwrap_or(0);
                        self.reveal();
                    }
                    None => (self.selected, self.top) = (0, 0),
                }
                for hit in &self.hits {
                    if !self.agents.contains(&hit.session.agent) {
                        self.agents.push(hit.session.agent.clone());
                    }
                }
            }
        }
    }

    /// Scroll so the selected result can be seen.
    fn reveal(&mut self) {
        self.top = self.top.min(self.selected).max((self.selected + 1).saturating_sub(self.fits));
    }

    fn step(&mut self, by: isize) {
        self.selected = self.selected.saturating_add_signed(by).min(self.hits.len().saturating_sub(1));
        self.reveal();
    }

    fn scroll(&mut self, by: isize) {
        self.top = self.top.saturating_add_signed(by).min(self.hits.len().saturating_sub(self.fits));
    }

    fn next_agent(&mut self) {
        self.agent = match self.agent {
            None => Some(0),
            Some(i) => Some(i + 1).filter(|i| *i < self.agents.len()),
        };
        self.ask();
    }

    fn switch_folder(&mut self) {
        self.here = !self.here;
        self.ask();
    }

    fn resume(&mut self) -> Outcome {
        // What is listed still answers an older question.
        if self.shown != self.asked {
            self.say("Still searching");
            return Outcome::Open;
        }
        self.hits.get(self.selected).map_or(Outcome::Open, |h| Outcome::Resume(h.session.clone()))
    }

    pub fn input(&mut self, event: Event) -> Outcome {
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => return self.key(k),
            Event::Mouse(m) => return self.mouse(m),
            Event::Paste(text) => {
                self.words.insert(&one_line(&text.replace('\r', "\n")));
                self.ask();
            }
            _ => {}
        }
        Outcome::Open
    }

    fn key(&mut self, k: KeyEvent) -> Outcome {
        self.message = None;
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Char('c') if ctrl => return Outcome::Close,
            KeyCode::Enter => return self.resume(),
            // Would start a new line, and the box has only one.
            KeyCode::Char('j') if ctrl => {}
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageUp => self.step(-(self.fits as isize)),
            KeyCode::PageDown => self.step(self.fits as isize),
            KeyCode::Tab => self.next_agent(),
            KeyCode::BackTab => self.switch_folder(),
            _ => {
                let before = self.words.text.clone();
                self.words.key(k);
                if self.words.text != before {
                    self.ask();
                }
            }
        }
        Outcome::Open
    }

    fn mouse(&mut self, m: MouseEvent) -> Outcome {
        match m.kind {
            MouseEventKind::ScrollUp => self.scroll(-1),
            MouseEventKind::ScrollDown => self.scroll(1),
            MouseEventKind::Down(MouseButton::Left) => {
                self.message = None;
                let at = (m.column, m.row).into();
                match self.targets.iter().find(|(r, _)| r.contains(at)).map(|(_, t)| *t) {
                    Some(Target::Agent) => self.next_agent(),
                    Some(Target::Folder) => self.switch_folder(),
                    // One click selects, so a stray one is less likely to close the current agent.
                    Some(Target::Hit(i)) if i == self.selected => return self.resume(),
                    Some(Target::Hit(i)) => self.selected = i,
                    None => {}
                }
            }
            _ => {}
        }
        Outcome::Open
    }

    /// `waiting` is whether the agent behind this screen needs the user.
    pub fn draw(&mut self, frame: &mut Frame, waiting: bool) {
        self.targets.clear();
        let area = frame.area();
        if area.width < 20 || area.height < 8 {
            return frame.render_widget("Window too small", area);
        }
        let [head, search, list, status] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(3), Constraint::Min(1), Constraint::Length(1)])
                .areas(area);

        let agent = self.agent.and_then(|i| self.agents.get(i)).map_or("all agents", String::as_str);
        let folder = if self.here { "this project" } else { "all folders" };
        let mut x = 1;
        for (label, target) in [(agent, Target::Agent), (folder, Target::Folder)] {
            let label = format!("[ {} ]", one_line(label));
            let at = Rect::new(x, head.y, label.width() as u16, 1).intersection(head);
            frame.buffer_mut().set_stringn(at.x, at.y, &label, at.width.into(), Style::new().fg(Color::Cyan));
            self.targets.push((at, target));
            x += label.width() as u16 + 1;
        }

        draw_search(frame, search, " Find a session ", &self.words);
        self.draw_hits(frame, list.inner(Margin::new(1, 0)));

        let yellow = Style::new().fg(Color::Yellow);
        let (text, style) = match &self.message {
            Some(text) if waiting => (format!("{text} · the agent needs an answer"), yellow),
            None if waiting => ("The agent needs an answer · esc to see it".into(), yellow),
            Some(text) => (text.clone(), yellow),
            None => ("enter open · esc close · tab agent · shift+tab folder".into(), dim()),
        };
        frame.buffer_mut().set_stringn(status.x + 1, status.y, text, usize::from(status.width) - 1, style);
    }

    fn draw_hits(&mut self, frame: &mut Frame, list: Rect) {
        if self.hits.is_empty() {
            let all = self.words.text.trim().is_empty() && self.agent.is_none() && !self.here;
            let text = match self.refreshing || self.shown != self.asked {
                true => "Looking...",
                false if all && self.message.is_none() => "There are no earlier sessions yet",
                false => "No sessions found",
            };
            frame.buffer_mut().set_stringn(list.x, list.y, text, list.width.into(), dim());
            return;
        }
        // Search results have a third row, showing where the words are.
        let height = if self.hits.iter().any(|h| !h.snippet.is_empty()) { 3 } else { 2 };
        let fits = usize::from(list.height / height).max(1);
        if fits != self.fits {
            self.fits = fits;
            self.reveal();
        }
        let home = config::home().ok();
        for (i, hit) in self.hits.iter().enumerate().skip(self.top).take(fits) {
            let at = Rect::new(list.x, list.y + (i - self.top) as u16 * height, list.width, height).intersection(list);
            let on = i == self.selected;
            let style = if on { Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { Style::new() };
            let s = &hit.session;
            let title = if s.title.is_empty() { "Untitled".into() } else { one_line(&s.title) };
            let folder = match home.as_ref().and_then(|h| s.folder.strip_prefix(h).ok()) {
                Some(rest) => Path::new("~").join(rest),
                None => s.folder.clone(),
            };
            let about =
                format!("  {} · {} · {}", one_line(&s.agent), age(s.updated), one_line(&folder.to_string_lossy()));
            let mut found = vec![("  ".to_owned(), Style::new())];
            found.extend(highlight(&hit.snippet, &hit.matches, usize::from(at.width).saturating_sub(2)));
            let mark = if on { "❯ " } else { "  " };
            let rows = [vec![(format!("{mark}{title}"), style)], vec![(about, dim())], found];
            for (row, y) in rows.iter().zip(at.y..at.bottom()) {
                frame.buffer_mut().set_line(at.x, y, &line(row), at.width);
            }
            self.targets.push((at, Target::Hit(i)));
        }
    }
}

/// A box, three rows high, with the words to search for.
pub fn draw_search(frame: &mut Frame, area: Rect, title: &str, words: &Composer) {
    let block = Block::bordered().border_type(BorderType::Rounded).border_style(dim()).title(title);
    frame.render_widget(block, area);
    let field = area.inner(Margin::new(2, 1));
    // The box is one row high, so show the part of a long search the cursor is in.
    let (rows, (column, row)) = words.layout(field.width.into());
    if let Some(row) = rows.get(row) {
        frame.buffer_mut().set_line(field.x, field.y, &line(&row.spans), field.width);
    }
    if words.text.is_empty() {
        frame.buffer_mut().set_stringn(field.x, field.y, "Type to search", field.width.into(), dim());
    }
    frame.set_cursor_position((field.x + column as u16, field.y));
}

pub fn line(spans: &Spans) -> Line<'_> {
    Line::from_iter(spans.iter().map(|(s, style)| Span::styled(s.as_str(), *style)))
}

pub fn age(updated: i64) -> String {
    match (bus::now() - updated).max(0) / 60_000 {
        0 => "just now".into(),
        m @ 1..60 => format!("{m}m ago"),
        m @ 60..1440 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / 1440),
    }
}

/// One row of `text` with the matches marked, starting late enough to show the first.
fn highlight(text: &str, matches: &[Range<usize>], width: usize) -> Spans {
    // The same length in bytes, so the ranges still fit.
    let text = text.replace(['\n', '\t'], " ");
    let mut spans = Spans::new();
    let mut at = 0;
    if let Some(before) = matches.first().and_then(|m| text.get(..m.start))
        && before.width() > width / 2
    {
        let mut room = width / 3;
        at = before.len();
        for (i, g) in before.grapheme_indices(true).rev() {
            if g.width() > room {
                break;
            }
            room -= g.width();
            at = i;
        }
        spans.push(("…".into(), dim()));
    }
    for m in matches {
        // Skip a range that overlaps the last one or cuts a character.
        if let (Some(before), Some(found)) = (text.get(at..m.start), text.get(m.clone())) {
            spans.push((before.to_owned(), dim()));
            spans.push((found.to_owned(), Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)));
            at = m.end;
        }
    }
    spans.push((text[at..].to_owned(), dim()));
    spans
}

#[cfg(test)]
pub mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    /// A picker whose search thread is played by the test.
    pub fn fake(words: &str) -> (Picker, Receiver<Ask>) {
        let (asks, questions) = channel();
        (Picker::new(asks, unbounded_channel().1, "claude", words), questions)
    }

    pub fn hit(agent: &str, id: &str, title: &str, folder: &Path) -> Hit {
        let session = Session {
            agent: agent.into(),
            id: id.into(),
            title: title.into(),
            folder: folder.into(),
            updated: bus::now() - 3 * 3_600_000,
        };
        Hit { session, snippet: String::new(), matches: Vec::new() }
    }

    impl Picker {
        /// Answer the newest question.
        pub fn found(&mut self, hits: Vec<Hit>) {
            self.learn(News::Found(self.asked, Ok(hits)));
        }
        fn press(&mut self, code: KeyCode) -> Outcome {
            self.input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
        }
        fn at(&mut self, kind: MouseEventKind, column: u16, row: u16) -> Outcome {
            self.input(Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }))
        }
    }

    fn screen(p: &mut Picker, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| p.draw(f, false)).unwrap();
        t
    }

    fn rows(p: &mut Picker, width: u16, height: u16) -> Vec<String> {
        let t = screen(p, width, height);
        let b = t.backend().buffer();
        (0..height).map(|y| (0..width).map(|x| b[(x, y)].symbol()).collect()).collect()
    }

    fn resumed(o: Outcome) -> String {
        let Outcome::Resume(s) = o else { panic!("nothing was opened: {o:?}") };
        s.id
    }

    fn many(n: usize) -> Vec<Hit> {
        (0..n).map(|i| hit("claude", &format!("s{i}"), &format!("Session {i}."), Path::new("/p"))).collect()
    }

    #[test]
    fn typing_searches_and_the_filters_narrow_it() {
        let (mut p, asks) = fake("");
        let next = || asks.try_iter().last().expect("no question was asked");
        assert!(next().words.is_empty());
        p.found(vec![hit("claude", "a", "One", Path::new("/p")), hit("gemini", "b", "Two", Path::new("/q"))]);
        let shown = rows(&mut p, 60, 12).join("\n");
        assert!(shown.contains("❯ One") && shown.contains("gemini · 3h ago · /q"), "{shown}");
        p.press(KeyCode::Char('x'));
        assert_eq!(next().words, "x");
        p.press(KeyCode::Tab);
        assert_eq!(next().agent.as_deref(), Some("claude"));
        p.press(KeyCode::Tab);
        assert_eq!(next().agent.as_deref(), Some("gemini"));
        p.press(KeyCode::Tab);
        assert_eq!(next().agent, None);
        p.press(KeyCode::BackTab);
        assert!(next().here);
        let x = rows(&mut p, 60, 12)[0].find("[ this project ]").unwrap() as u16;
        p.at(MouseEventKind::Down(MouseButton::Left), x, 0);
        assert!(!next().here);
        p.at(MouseEventKind::Down(MouseButton::Left), 2, 0);
        assert_eq!(next().agent.as_deref(), Some("claude"));
    }

    #[test]
    fn an_empty_history_says_so_but_a_search_without_results_does_not() {
        let (mut p, _asks) = fake("");
        assert!(rows(&mut p, 60, 12).join("\n").contains("Looking..."));
        p.learn(News::Refreshed(Ok(())));
        p.found(Vec::new());
        assert!(rows(&mut p, 60, 12).join("\n").contains("There are no earlier sessions yet"));
        p.press(KeyCode::Char('x'));
        p.found(Vec::new());
        assert!(rows(&mut p, 60, 12).join("\n").contains("No sessions found"));
    }

    #[test]
    fn enter_never_opens_a_result_of_an_older_search() {
        let (mut p, asks) = fake("");
        p.found(many(2));
        p.press(KeyCode::Char('x'));
        assert!(matches!(p.press(KeyCode::Enter), Outcome::Open));
        let old = asks.try_iter().next().unwrap().number;
        p.learn(News::Found(old, Ok(many(2))));
        assert!(matches!(p.press(KeyCode::Enter), Outcome::Open), "a late answer to the first question");
        p.found(vec![hit("claude", "right", "x", Path::new("/p"))]);
        assert_eq!(resumed(p.press(KeyCode::Enter)), "right");
        p.press(KeyCode::Char('y'));
        p.found(Vec::new());
        assert!(matches!(p.press(KeyCode::Enter), Outcome::Open));
        assert!(matches!(p.press(KeyCode::Esc), Outcome::Close));
    }

    #[test]
    fn a_refreshed_index_keeps_the_selection() {
        let (mut p, _asks) = fake("");
        p.found(many(5));
        p.press(KeyCode::Down);
        p.learn(News::Refreshed(Ok(())));
        let mut hits = many(5);
        hits.insert(0, hit("gemini", "s1", "Another agent's", Path::new("/p")));
        p.found(hits);
        let Outcome::Resume(s) = p.press(KeyCode::Enter) else { panic!("nothing was opened") };
        assert_eq!((s.agent.as_str(), s.id.as_str()), ("claude", "s1"));
    }

    #[test]
    fn arrows_wheel_and_clicks_move_through_a_long_list() {
        let (mut p, _asks) = fake("");
        p.found(many(50));
        rows(&mut p, 40, 15);
        (0..20).for_each(|_| _ = p.press(KeyCode::Down));
        assert!(rows(&mut p, 40, 15).join("\n").contains("❯ Session 20."));
        (0..60).for_each(|_| _ = p.at(MouseEventKind::ScrollDown, 5, 8));
        let shown = rows(&mut p, 40, 15);
        let y = shown.iter().position(|r| r.contains("Session 49.")).expect("the end of the list") as u16;
        assert!(matches!(p.at(MouseEventKind::Down(MouseButton::Left), 5, y), Outcome::Open), "one click selects");
        assert_eq!(resumed(p.at(MouseEventKind::Down(MouseButton::Left), 5, y)), "s49");
        (0..99).for_each(|_| _ = p.press(KeyCode::Up));
        assert!(rows(&mut p, 40, 15).join("\n").contains("❯ Session 0."));
    }

    #[test]
    fn matches_are_highlighted_and_always_in_view() {
        let (mut p, _asks) = fake("needle");
        let mut found = hit("claude", "a", "T", Path::new("/p"));
        found.snippet = format!("{}\nneedle 漢字", "é long way ".repeat(20));
        let at = found.snippet.find("needle").unwrap();
        found.matches.push(at..at + 6);
        p.found(vec![found]);
        let t = screen(&mut p, 40, 12);
        let b = t.backend().buffer();
        let bright: String = (4..11)
            .flat_map(|y| (0..40).map(move |x| (x, y)))
            .filter(|at| b[*at].fg == Color::Yellow)
            .map(|at| b[at].symbol())
            .collect();
        assert_eq!(bright, "needle");
    }

    #[test]
    fn bad_ranges_and_tiny_windows_do_not_crash() {
        let backwards = Range { start: 3, end: 1 };
        let ranges = vec![backwards, 1..2, 0..99, 4..6, 0..3];
        let shown: String = highlight("漢字漢字", &ranges, 80).into_iter().map(|(s, _)| s).collect();
        assert_eq!(shown, "漢字漢字");
        for (w, h) in [(1, 1), (20, 8), (21, 9), (200, 60)] {
            let (mut p, _asks) = fake(&"漢字 long search ".repeat(9));
            let mut found = hit("claude", "a", "漢字\n\u{1b}[2J", Path::new("/p\u{1b}]0;x\u{7}"));
            (found.snippet, found.matches) = ("漢字漢字".into(), ranges.clone());
            p.found(vec![found; 9]);
            let shown = rows(&mut p, w, h).join("");
            assert!(!shown.contains('\u{1b}') && !shown.contains("[2J") && !shown.contains("]0;x"), "{shown}");
        }
    }

    #[test]
    fn sessions_that_cannot_be_opened_are_refused() {
        let room = tempfile::tempdir().unwrap();
        let store = room.path().join("booth.db");
        let refusal = |id: &str, folder: &Path| {
            check(&hit("claude", id, "", folder).session, &store).err().map(|e| e.to_string()).unwrap_or_default()
        };
        for bad in ["", "a b", "../x", "a/b", "a;b", "$(x)", "a\n", "a\u{1b}[2J", "é", "a'"] {
            assert!(refusal(bad, room.path()).contains("characters"), "{bad:?}");
        }
        assert!(refusal("a", &room.path().join("gone")).contains("folder is gone"));
        assert!(refusal("a", Path::new(".")).contains("folder is gone"));
        assert!(refusal("a", Path::new("")).contains("doesn't know which folder"));
        assert!(refusal("-rf", room.path()).contains("characters"));
        let bus = Bus::join(&store, "/p".into(), "claude", None, Some("a")).unwrap();
        assert!(refusal("a", room.path()).contains("already open"));
        assert_eq!(refusal("b-1_2.3:4", room.path()), "");
        bus.leave().unwrap();
        assert_eq!(refusal("a", room.path()), "");
    }

    #[tokio::test]
    async fn conversations_on_disk_are_found_and_can_be_opened() {
        async fn answered(p: &mut Picker) {
            let wait = async {
                while p.refreshing || p.shown != p.asked {
                    p.changed().await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), wait).await.unwrap();
            assert_eq!(p.message, None);
        }
        let room = tempfile::tempdir().unwrap();
        let root = room.path().canonicalize().unwrap();
        let transcripts = root.join(".claude/projects/any");
        std::fs::create_dir_all(&transcripts).unwrap();
        for (id, text) in [("here", "count the walrus herd"), ("elsewhere", "another walrus")] {
            std::fs::create_dir(root.join(id)).unwrap();
            let line = serde_json::json!({"type": "user", "cwd": root.join(id), "message": {"content": text}});
            std::fs::write(transcripts.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
        }
        let mut p = Picker::open(root.join("search.db"), root.clone(), root.join("here"), "claude", "walrus");
        answered(&mut p).await;
        // Those may be from a search made mid-indexing: the finished index re-sends the
        // question under the same number. Ask a new one, which only that index can answer.
        p.ask();
        answered(&mut p).await;
        assert_eq!(p.hits.len(), 2);
        p.press(KeyCode::BackTab);
        answered(&mut p).await;
        assert_eq!(p.hits.len(), 1, "only this project");
        assert!(rows(&mut p, 60, 12).join("\n").contains("count the walrus herd"));
        (0..6).for_each(|_| _ = p.press(KeyCode::Backspace));
        answered(&mut p).await;
        let Outcome::Resume(s) = p.press(KeyCode::Enter) else { panic!("nothing was opened") };
        assert_eq!((s.agent.as_str(), s.id.as_str(), &s.folder), ("claude", "here", &root.join("here")));
        check(&s, &root.join("booth.db")).unwrap();
    }
}
