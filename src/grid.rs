//! A full-window grid of cards, one per agent. It draws them and reads keys and
//! the mouse; what a card stands for, and what happens to it, is the caller's.

use std::time::{Duration, Instant};

use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, BorderType},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::text::{dim, plain};

/// How long after delete enter closes the card.
const CONFIRM: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CardState {
    Working,
    NeedsYou,
    Idle,
    /// Only subagents finish.
    Done,
    Failed,
}

impl CardState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Working => "● working",
            Self::NeedsYou => "⚠ needs you",
            Self::Idle => "○ idle",
            Self::Done => "✓ done",
            Self::Failed => "✗ stopped",
        }
    }
}

/// All text is already cleaned by the caller.
pub struct Card {
    pub id: usize,
    pub title: String,
    pub kind: String,
    pub state: CardState,
    /// What to say in place of the state, for a card that isn't an agent.
    pub about: Option<String>,
    /// The end of the last agent text, or what is being asked when it needs you.
    pub line: String,
    /// How long it has been working.
    pub since: Option<Duration>,
    pub unread: usize,
    pub children: usize,
    pub children_waiting: usize,
    /// The agent you came from.
    pub current: bool,
    /// What closing it would lose.
    pub unfinished: Option<&'static str>,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    None,
    Show(usize),
    Into(usize),
    Back,
    New,
    Close(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Pick {
    Card(usize),
    New,
}

#[derive(Default)]
pub struct Grid {
    /// Whether these are agents, which can be closed, and the last card is "+ new agent".
    new_card: bool,
    selected: Option<Pick>,
    /// Where the selection was, for when its card goes away.
    at: usize,
    /// The first row of cards on screen.
    top: usize,
    /// The selection and the room when it was last scrolled into view.
    revealed: Option<(usize, usize)>,
    /// The card enter closes, and since when.
    armed: Option<(usize, Instant)>,
    targets: Vec<(Rect, Pick)>,
    too_small: bool,
    /// Lowercase words to mark in what the cards say.
    marked: Vec<String>,
}

impl Grid {
    pub fn new(new_card: bool) -> Self {
        Self { new_card, ..Self::default() }
    }

    /// Mark the words of a search in what the cards say.
    pub fn marking(self, words: &str) -> Self {
        Self { marked: words.split_whitespace().map(str::to_ascii_lowercase).collect(), ..self }
    }

    /// Start on a card.
    pub fn on(self, id: usize) -> Self {
        Self { selected: Some(Pick::Card(id)), ..self }
    }

    /// How many cards are side by side, and how high each is. Subagents come a few at a time and get more room.
    fn shape(&self) -> (usize, u16) {
        if self.new_card { (2, 4) } else { (1, 6) }
    }

    fn total(&self, cards: &[Card]) -> usize {
        cards.len() + usize::from(self.new_card)
    }

    fn pick(cards: &[Card], at: usize) -> Pick {
        cards.get(at).map_or(Pick::New, |c| Pick::Card(c.id))
    }

    /// Keep the selection on its card as cards come and go.
    fn sync(&mut self, cards: &[Card]) {
        let total = self.total(cards);
        let found = match self.selected {
            Some(Pick::Card(id)) => cards.iter().position(|c| c.id == id),
            Some(Pick::New) => self.new_card.then_some(cards.len()),
            None => cards.iter().position(|c| c.current),
        };
        // A card that went leaves its neighbour selected, not "+ new agent".
        let last = if cards.is_empty() { total } else { cards.len() };
        self.at = found.unwrap_or_else(|| self.at.min(last.saturating_sub(1)));
        self.selected = (total > 0).then(|| Self::pick(cards, self.at));
        // Delete on one card never counts for another.
        self.armed = self.armed.filter(|(id, _)| self.selected == Some(Pick::Card(*id)));
    }

    fn select(&mut self, cards: &[Card], at: usize) {
        (self.at, self.selected) = (at, Some(Self::pick(cards, at)));
        self.revealed = None;
    }

    pub fn input(&mut self, event: &Event, cards: &[Card]) -> Outcome {
        self.sync(cards);
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(*k, cards),
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => {
                    self.armed = None;
                    self.top = self.top.saturating_sub(1);
                    Outcome::None
                }
                // Drawing stops it at the last row.
                MouseEventKind::ScrollDown => {
                    self.armed = None;
                    self.top += 1;
                    Outcome::None
                }
                MouseEventKind::Down(MouseButton::Left) => self.click(Position::new(m.column, m.row), cards),
                _ => Outcome::None,
            },
            _ => Outcome::None,
        }
    }

    fn click(&mut self, at: Position, cards: &[Card]) -> Outcome {
        self.armed = None;
        let Some(&(_, pick)) = self.targets.iter().find(|(r, _)| r.contains(at)) else { return Outcome::None };
        // It may have gone since it was drawn.
        let index = match pick {
            Pick::Card(id) => cards.iter().position(|c| c.id == id),
            Pick::New => Some(cards.len()),
        };
        let Some(index) = index else { return Outcome::None };
        self.select(cards, index);
        match pick {
            Pick::Card(id) => Outcome::Show(id),
            Pick::New => Outcome::New,
        }
    }

    fn key(&mut self, k: KeyEvent, cards: &[Card]) -> Outcome {
        let armed = self.armed.take().filter(|(_, since)| since.elapsed() < CONFIRM);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('c')) {
            return if armed.is_some() { Outcome::None } else { Outcome::Back };
        }
        // Nothing can be seen, so only leaving works.
        if self.too_small {
            return if k.code == KeyCode::Left { Outcome::Back } else { Outcome::None };
        }
        let (at, total, columns) = (self.at, self.total(cards), self.shape().0);
        let card = cards.get(at);
        let parent = card.filter(|c| c.children > 0).map(|c| c.id);
        let to = match k.code {
            KeyCode::Left if at % columns > 0 => Some(at - 1),
            KeyCode::Left => return Outcome::Back,
            KeyCode::Right => ((at + 1) % columns > 0 && at + 1 < total).then_some(at + 1),
            KeyCode::Tab => return parent.map_or(Outcome::None, Outcome::Into),
            KeyCode::Up => at.checked_sub(columns),
            // Onto a last row that is one card short, too.
            KeyCode::Down => (total > 0 && at / columns < (total - 1) / columns).then(|| (at + columns).min(total - 1)),
            KeyCode::Enter => {
                return match self.selected {
                    Some(Pick::Card(id)) if armed.is_some_and(|(a, _)| a == id) => Outcome::Close(id),
                    Some(Pick::Card(id)) => Outcome::Show(id),
                    Some(Pick::New) => Outcome::New,
                    None => Outcome::None,
                };
            }
            // Another key confirms, so holding this one closes nothing.
            KeyCode::Delete | KeyCode::Backspace if self.new_card => {
                self.armed = card.map(|c| (c.id, Instant::now()));
                self.revealed = None;
                None
            }
            _ => None,
        };
        if let Some(to) = to {
            self.select(cards, to);
        }
        Outcome::None
    }

    /// What else the selected card has.
    pub fn hint(&self, cards: &[Card]) -> Option<&'static str> {
        cards.get(self.at).filter(|c| c.children > 0).map(|_| "tab shows its subagents")
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, cards: &[Card]) {
        self.sync(cards);
        self.targets.clear();
        let (columns, height) = self.shape();
        self.too_small = area.width < 20 || area.height < height;
        if self.too_small {
            return frame.render_widget("Window too small", area);
        }
        let total = self.total(cards);
        let fits = usize::from(area.height / height);
        if total > 0 && self.revealed != Some((self.at, fits)) {
            let row = self.at / columns;
            self.top = self.top.min(row).max((row + 1).saturating_sub(fits));
            self.revealed = Some((self.at, fits));
        }
        self.top = self.top.min(total.div_ceil(columns).saturating_sub(fits));
        let width = area.width / columns as u16;
        for i in (self.top * columns..total).take(fits * columns) {
            let (column, row) = ((i % columns) as u16, (i / columns - self.top) as u16);
            let at = Rect::new(area.x + column * width, area.y + row * height, width - 1, height);
            self.draw_card(frame, at, cards.get(i), i == self.at, cards.len() == 1);
            self.targets.push((at, Self::pick(cards, i)));
        }
    }

    /// `last` is whether booth closes with this card.
    fn draw_card(&self, frame: &mut Frame, at: Rect, card: Option<&Card>, selected: bool, last: bool) {
        let color = match card.map(|c| c.state) {
            Some(CardState::Working) => Color::Green,
            Some(CardState::NeedsYou) => Color::Yellow,
            Some(CardState::Failed) => Color::Red,
            _ => Color::DarkGray,
        };
        let inner = usize::from(at.width.saturating_sub(4));
        // Below the state.
        let below = usize::from(at.height.saturating_sub(3));
        let current = card.is_some_and(|c| c.current);
        let title = match card {
            None => "+ new agent".to_owned(),
            Some(c) => {
                let mark = if current { "◆ " } else { "" };
                let kind = format!(" · {}", c.kind);
                let room = inner.saturating_sub(kind.width()).max(inner / 2);
                cut(&format!("{}{kind}", cut(&format!("{mark}{}", c.title), room)), inner)
            }
        };
        let mut style = Style::new();
        if card.is_some_and(|c| c.about.is_some()) {
            // Not the border's color, which says how an agent is doing.
            style = style.fg(Color::Reset);
        }
        if current {
            style = style.add_modifier(Modifier::BOLD);
        }
        if selected {
            style = style.fg(Color::Cyan).add_modifier(Modifier::BOLD | Modifier::REVERSED);
        }
        let block = Block::bordered()
            .border_type(if selected { BorderType::Thick } else { BorderType::Plain })
            .border_style(Style::new().fg(if selected { Color::Cyan } else { color }))
            .title(ratatui::text::Line::styled(format!(" {title} "), style));
        frame.render_widget(block, at);
        let Some(card) = card else { return };

        let text = Style::new().fg(color);
        let armed = self.armed.is_some_and(|(id, since)| id == card.id && since.elapsed() < CONFIRM);
        let rows = if armed {
            let red = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
            let what = if last { "enter quits booth · esc keeps it" } else { "enter closes it · esc keeps it" };
            vec![(what.to_owned(), red), (card.unfinished.unwrap_or_default().to_owned(), red)]
        } else {
            let mut state = card.about.clone().unwrap_or_else(|| card.state.label().to_owned());
            if let (CardState::Working, Some(since)) = (card.state, card.since) {
                state += &format!(" {}", short(since));
            }
            if card.unread > 0 {
                state += &format!(" · ✉ {}", card.unread);
            }
            if card.children > 0 {
                state += &format!(" · {} sub", card.children);
                if card.children_waiting > 0 {
                    state += &format!(" ({} ⚠)", card.children_waiting);
                }
            }
            if card.state == CardState::NeedsYou {
                let asked = wrapped(&format!("{state}: {}", card.line), inner, below + 1);
                asked.into_iter().map(|row| (row, text)).collect()
            } else {
                let said = ending(&card.line, inner, below).into_iter().map(|row| (row, dim()));
                std::iter::once((state, text)).chain(said).collect()
            }
        };
        let room = at.inner(ratatui::layout::Margin::new(2, 1));
        let found = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD).remove_modifier(Modifier::DIM);
        for (n, ((row, style), y)) in rows.iter().zip(room.y..room.bottom()).enumerate() {
            let row = cut(row, inner);
            frame.buffer_mut().set_stringn(room.x, y, &row, inner, *style);
            // The first row is how it is doing, not what it says.
            let lower = if n > 0 { row.to_ascii_lowercase() } else { String::new() };
            for (at, word) in self.marked.iter().flat_map(|w| lower.match_indices(w.as_str())) {
                let (x, width) = (row[..at].width() as u16, row[at..at + word.len()].width() as u16);
                frame.buffer_mut().set_style(Rect::new(room.x + x, y, width, 1).intersection(room), found);
            }
        }
    }
}

/// `text` in at most `rows` rows, ending in … if there is more.
fn wrapped(text: &str, width: usize, rows: usize) -> Vec<String> {
    let all = plain(text, Style::new(), width.max(1));
    let more = all.len() > rows;
    let mut out: Vec<String> = all.iter().take(rows).map(|r| r.slice(0..width)).collect();
    if let Some(last) = out.last_mut().filter(|_| more) {
        *last = cut(&format!("{last} …"), width);
    }
    out
}

/// The last line of `text` in at most `rows` rows, and the lines before it that fit above in full.
fn ending(text: &str, width: usize, rows: usize) -> Vec<String> {
    let mut lines = text.lines().rev();
    let mut out = wrapped(lines.next().unwrap_or_default(), width, rows);
    for line in lines {
        let above = wrapped(line, width, usize::MAX);
        if above.len() + out.len() > rows {
            break;
        }
        out.splice(0..0, above);
    }
    out
}

/// `text` in at most `width` columns, ending in … if it was cut.
pub fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut used = 0;
    let mut out: String = text
        .graphemes(true)
        .take_while(|g| {
            used += g.width();
            used < width
        })
        .collect();
    if width > 0 {
        out.push('…');
    }
    out
}

fn short(time: Duration) -> String {
    match time.as_secs() {
        s @ ..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, crossterm::event::MouseEvent};

    use super::*;

    fn card(id: usize) -> Card {
        Card {
            id,
            title: format!("agent-{id}."),
            kind: "claude".into(),
            state: CardState::Idle,
            about: None,
            line: String::new(),
            since: None,
            unread: 0,
            children: 0,
            children_waiting: 0,
            current: false,
            unfinished: None,
        }
    }

    fn many(n: usize) -> Vec<Card> {
        (0..n).map(card).collect()
    }

    fn screen(g: &mut Grid, cards: &[Card], width: u16, height: u16) -> Terminal<TestBackend> {
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| g.draw(f, f.area(), cards)).unwrap();
        t
    }

    fn shown(g: &mut Grid, cards: &[Card], width: u16, height: u16) -> String {
        let t = screen(g, cards, width, height);
        let b = t.backend().buffer();
        (0..height).map(|y| (0..width).map(|x| b[(x, y)].symbol()).collect::<String>() + "\n").collect()
    }

    fn press(g: &mut Grid, cards: &[Card], code: KeyCode) -> Outcome {
        g.input(&Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), cards)
    }

    fn mouse(g: &mut Grid, cards: &[Card], kind: MouseEventKind, column: u16, row: u16) -> Outcome {
        g.input(&Event::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }), cards)
    }

    #[test]
    fn arrows_move_tab_goes_into_and_left_goes_back() {
        let mut cards = many(3);
        (cards[0].children, cards[1].children) = (1, 2);
        let mut g = Grid::new(true);
        assert_eq!(press(&mut g, &cards, KeyCode::Tab), Outcome::Into(0));
        for _ in 0..2 {
            assert_eq!(press(&mut g, &cards, KeyCode::Right), Outcome::None, "right only moves, even past subagents");
        }
        assert_eq!(press(&mut g, &cards, KeyCode::Tab), Outcome::Into(1));
        assert_eq!(press(&mut g, &cards, KeyCode::Left), Outcome::None);
        assert_eq!(press(&mut g, &cards, KeyCode::Left), Outcome::Back);
        assert_eq!(press(&mut g, &cards, KeyCode::Esc), Outcome::Back);
        press(&mut g, &cards, KeyCode::Down);
        assert_eq!(press(&mut g, &cards, KeyCode::Tab), Outcome::None, "no subagents");
        press(&mut g, &cards, KeyCode::Right);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::New);
        press(&mut g, &cards, KeyCode::Up);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(1));

        // Subagents are in one column.
        let mut g = Grid::new(false);
        press(&mut g, &cards, KeyCode::Down);
        press(&mut g, &cards, KeyCode::Right);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(1));
        assert_eq!(press(&mut g, &cards, KeyCode::Left), Outcome::Back);
    }

    #[test]
    fn a_card_shows_the_end_of_the_last_reply() {
        let mut cards = many(1);
        cards[0].line = "too far up\nsecond\nthird\nlast".into();
        let mut g = Grid::new(false);
        let text = shown(&mut g, &cards, 40, 6);
        assert!(["second", "third", "last"].iter().all(|l| text.contains(l)) && !text.contains("too far"), "{text}");
        cards[0].line = format!("above\n{}END", "word ".repeat(40));
        let text = shown(&mut g, &cards, 40, 6);
        assert!(text.contains('…') && !text.contains("above") && !text.contains("END"), "{text}");
    }

    #[test]
    fn closing_takes_delete_and_then_enter_on_the_same_card() {
        let mut cards = many(3);
        cards[0].unfinished = Some("The agent is still working");
        let mut g = Grid::new(true);
        // Most terminals send a held key as many presses, however slowly.
        for _ in 0..20 {
            assert_eq!(press(&mut g, &cards, KeyCode::Delete), Outcome::None);
        }
        let held = KeyEvent::new_with_kind(KeyCode::Delete, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(g.input(&Event::Key(held), &cards), Outcome::None);
        let text = shown(&mut g, &cards, 72, 12);
        assert!(
            text.contains("enter closes it · esc keeps it") && text.contains("The agent is still working"),
            "{text}"
        );
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Close(0));
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(0), "an answer counts once");

        press(&mut g, &cards, KeyCode::Delete);
        assert_eq!(press(&mut g, &cards, KeyCode::Esc), Outcome::None);
        assert!(!shown(&mut g, &cards, 72, 12).contains("still working"), "esc disarms");
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(0));
        assert_eq!(press(&mut g, &cards, KeyCode::Esc), Outcome::Back);

        press(&mut g, &cards, KeyCode::Delete);
        press(&mut g, &cards, KeyCode::Right);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(1), "moving disarms");
        press(&mut g, &cards, KeyCode::Delete);
        // The armed card goes away and another takes its place.
        cards.remove(1);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(2), "never another card");

        press(&mut g, &cards, KeyCode::Delete);
        g.armed = g.armed.map(|(id, since)| (id, since - CONFIRM));
        assert!(!shown(&mut g, &cards, 72, 12).contains("closes it"));
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(2), "too late");

        cards.truncate(1);
        press(&mut g, &cards, KeyCode::Delete);
        let text = shown(&mut g, &cards, 72, 12);
        assert!(text.contains("enter quits booth") && text.contains("The agent is still working"), "{text}");
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Close(0));
    }

    #[test]
    fn selection_stays_in_view_and_follows_its_card() {
        let mut cards = many(30);
        cards[20].current = true;
        let mut g = Grid::new(true);
        assert!(shown(&mut g, &cards, 60, 12).contains("◆ agent-20."), "starts on the current agent");
        cards.drain(0..5);
        assert!(shown(&mut g, &cards, 60, 12).contains("agent-20."));
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(20));
        (0..40).for_each(|_| _ = press(&mut g, &cards, KeyCode::Down));
        assert!(shown(&mut g, &cards, 60, 12).contains("+ new agent"));
        (0..40).for_each(|_| _ = press(&mut g, &cards, KeyCode::Up));
        assert!(
            shown(&mut g, &cards, 60, 12).contains("agent-5.") || shown(&mut g, &cards, 60, 12).contains("agent-6.")
        );
        cards.truncate(1);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::Show(5), "the neighbour of a gone card");
    }

    #[test]
    fn the_wheel_scrolls_and_a_click_shows() {
        let cards = many(30);
        let mut g = Grid::new(true);
        shown(&mut g, &cards, 60, 12);
        (0..99).for_each(|_| _ = mouse(&mut g, &cards, MouseEventKind::ScrollDown, 1, 1));
        let text = shown(&mut g, &cards, 60, 12);
        assert!(text.contains("+ new agent") && !text.contains("agent-0."), "{text}");
        let down = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(mouse(&mut g, &cards, down, 31, 1), Outcome::Show(27));
        assert_eq!(mouse(&mut g, &cards, down, 1, 9), Outcome::New);
        assert_eq!(mouse(&mut g, &cards, down, 59, 1), Outcome::None, "between and beside cards");
        // Gone since it was drawn.
        assert_eq!(mouse(&mut g, &cards[..3], down, 1, 1), Outcome::None);
    }

    #[test]
    fn colours_and_marks_tell_cards_apart() {
        let mut cards = many(4);
        cards[0].current = true;
        cards[1].state = CardState::NeedsYou;
        cards[1].line = "Run the whole test suite now".into();
        cards[2].state = CardState::Working;
        cards[2].since = Some(Duration::from_secs(200));
        cards[3].unread = 2;
        let mut g = Grid::new(false);
        let text = shown(&mut g, &cards, 28, 24);
        for part in ["⚠ needs you: Run the", "whole test suite now", "● working 3m", "○ idle · ✉ 2", "┏ ◆ agent-0."]
        {
            assert!(text.contains(part), "{part} is missing:\n{text}");
        }
        let t = screen(&mut g, &cards, 28, 24);
        let b = t.backend().buffer();
        assert_eq!((b[(0, 6)].fg, b[(0, 12)].fg, b[(0, 18)].fg), (Color::Yellow, Color::Green, Color::DarkGray));
    }

    #[test]
    fn searched_words_are_marked_only_in_what_a_card_says() {
        let mut cards = many(2);
        for c in &mut cards {
            (c.about, c.line) = (Some("1 message".into()), "漢 a Message, messages".into());
        }
        let marked = |g: &mut Grid| -> String {
            let t = screen(g, &cards, 40, 12);
            let cells = t.backend().buffer().content().iter();
            cells.filter(|c| c.fg == Color::Yellow && !c.modifier.contains(Modifier::DIM)).map(|c| c.symbol()).collect()
        };
        assert_eq!(marked(&mut Grid::new(false).marking(" MESSAGE  zebra ")), "Messagemessage".repeat(2));
        assert_eq!(marked(&mut Grid::new(false).marking("  ")), "");
        assert_eq!(marked(&mut Grid::new(false)), "");
        let t = screen(&mut Grid::new(false), &cards, 40, 12);
        let b = t.backend().buffer();
        assert_eq!((b[(0, 6)].fg, b[(2, 6)].symbol(), b[(2, 6)].fg), (Color::DarkGray, "a", Color::Reset));
        // An agent's name keeps the color of its state.
        let t = screen(&mut Grid::new(false), &many(2), 40, 12);
        assert_eq!(t.backend().buffer()[(2, 6)].fg, Color::DarkGray);
    }

    #[test]
    fn odd_sizes_and_texts_do_not_crash() {
        let mut cards = many(30);
        for c in &mut cards {
            c.title = "漢字".repeat(40);
            c.kind = "gemini".repeat(20);
            c.line = "漢".repeat(500);
            c.state = CardState::NeedsYou;
            (c.unread, c.children, c.children_waiting) = (usize::MAX, usize::MAX, 1);
        }
        cards[1].title.clear();
        cards[1].kind.clear();
        cards[1].line.clear();
        for (w, h) in [(0, 0), (1, 1), (19, 30), (20, 5), (20, 6), (21, 7), (200, 60)] {
            for list in [&cards[..], &[]] {
                for new_card in [false, true] {
                    let mut g = Grid::new(new_card).marking("漢 漢漢");
                    shown(&mut g, list, w, h);
                    for code in [KeyCode::Down, KeyCode::Right, KeyCode::Delete, KeyCode::Enter, KeyCode::Up] {
                        press(&mut g, list, code);
                    }
                    shown(&mut g, list, w, h);
                }
            }
        }
        let mut g = Grid::new(false);
        assert_eq!(press(&mut g, &[], KeyCode::Enter), Outcome::None);
        shown(&mut g, &cards, 20, 3);
        press(&mut g, &cards, KeyCode::Delete);
        assert_eq!(press(&mut g, &cards, KeyCode::Enter), Outcome::None, "nothing unseen is closed");
    }
}
