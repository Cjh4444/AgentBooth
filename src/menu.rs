//! The menu that chooses which agent or model a window starts with.

use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use crate::{
    models::Model,
    text::{dim, one_line},
};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Open,
    Close,
    /// An agent, and the id of its model if the user chose one.
    Start(String, Option<String>),
}

pub struct Menu {
    /// Every configured agent, and why it can't be started, if it can't.
    agents: Vec<(String, Option<String>)>,
    /// Listed below them, in the order they were found, so that nothing moves under the pointer.
    models: Vec<Model>,
    selected: usize,
    /// Whether the user tried to start one that can't be.
    refused: bool,
    /// Where the list is on the screen, and the first row in it.
    list: Rect,
    top: usize,
}

impl Menu {
    /// `used` are agents used before, the last one first. It only ever selects one of `agents`.
    pub fn new(agents: Vec<(String, Option<String>)>, used: &[String]) -> Self {
        let find = |name: &str| agents.iter().position(|(a, _)| a == name);
        let selected = used.iter().find_map(|u| find(u)).or_else(|| find("claude")).unwrap_or(0);
        Self { agents, models: Vec::new(), selected, refused: false, list: Rect::ZERO, top: 0 }
    }

    /// Add the models that aren't listed yet.
    pub fn found(&mut self, models: &[Model]) {
        let new: Vec<Model> = models.iter().filter(|m| !self.models.contains(m)).cloned().collect();
        self.models.extend(new);
    }

    fn len(&self) -> usize {
        self.agents.len() + self.models.len()
    }

    fn step(&mut self, by: isize) {
        self.selected = self.selected.saturating_add_signed(by).min(self.len().saturating_sub(1));
    }

    fn start(&mut self) -> Outcome {
        if let Some(model) = self.selected.checked_sub(self.agents.len()).and_then(|i| self.models.get(i)) {
            return Outcome::Start(model.agent.clone(), Some(model.id.clone()));
        }
        match self.agents.get(self.selected) {
            Some((name, None)) => Outcome::Start(name.clone(), None),
            _ => {
                self.refused = true;
                Outcome::Open
            }
        }
    }

    pub fn input(&mut self, event: Event) -> Outcome {
        match event {
            Event::Key(KeyEvent { code, modifiers, kind, .. }) if kind != KeyEventKind::Release => {
                self.refused = false;
                match code {
                    KeyCode::Esc => return Outcome::Close,
                    KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => return Outcome::Close,
                    KeyCode::Enter => return self.start(),
                    KeyCode::Up => self.step(-1),
                    KeyCode::Down => self.step(1),
                    _ => {}
                }
            }
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => self.step(-1),
                MouseEventKind::ScrollDown => self.step(1),
                MouseEventKind::Down(MouseButton::Left) if self.list.contains((m.column, m.row).into()) => {
                    self.refused = false;
                    let clicked = self.top + usize::from(m.row - self.list.y);
                    // One click selects and the next starts, as in the list of sessions.
                    if clicked == self.selected {
                        return self.start();
                    }
                    if clicked < self.len() {
                        self.selected = clicked;
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Outcome::Open
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let [head, _, list, status] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(1), Constraint::Length(1)])
                .areas(frame.area().inner(Margin::new(1, 0)));
        self.list = list;
        self.top = (self.selected + 1).saturating_sub(list.height.into());
        frame.render_widget(Line::styled("Start a new session with", Style::new().add_modifier(Modifier::BOLD)), head);
        let agents = self.agents.iter().map(|(name, problem)| (name, problem.as_ref()));
        let rows = agents.chain(self.models.iter().map(|m| (&m.name, Some(&m.agent))));
        for ((i, (name, about)), y) in rows.enumerate().skip(self.top).zip(list.y..list.bottom()) {
            let on = i == self.selected;
            let style = match about {
                Some(_) if i < self.agents.len() => dim(),
                _ if on => Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                _ => Style::new(),
            };
            let mut row = vec![Span::styled(format!("{} {}", if on { "❯" } else { " " }, one_line(name)), style)];
            row.extend(about.map(|p| Span::styled(format!(" · {}", one_line(p)), dim())));
            frame.render_widget(Line::from(row), Rect { y, height: 1, ..list });
        }
        let (text, style) = if self.refused {
            ("This one can't be started. Choose another", Style::new().fg(Color::Yellow))
        } else {
            ("enter start · ↑↓ move · esc quit", dim())
        };
        frame.render_widget(Line::styled(text, style), status);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, crossterm::event::MouseEvent};

    use super::*;

    fn menu(used: &[&str]) -> Menu {
        let missing = Some("Can't find agy".to_owned());
        let agents = [("claude", None), ("gemini", missing), ("x\u{1b}[2J", None)];
        Menu::new(
            agents.map(|(a, p)| (a.to_owned(), p)).to_vec(),
            &used.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
        )
    }

    fn press(m: &mut Menu, code: KeyCode) -> Outcome {
        m.input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn rows(m: &mut Menu, width: u16, height: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| m.draw(f)).unwrap();
        let b = t.backend().buffer();
        (0..height).map(|y| (0..width).map(|x| b[(x, y)].symbol()).collect()).collect()
    }

    #[test]
    fn the_last_agent_used_is_selected_if_it_is_still_configured() {
        let started = |used: &[&str]| press(&mut menu(used), KeyCode::Enter);
        assert_eq!(started(&[]), Outcome::Start("claude".into(), None));
        assert_eq!(started(&["x\u{1b}[2J", "claude"]), Outcome::Start("x\u{1b}[2J".into(), None));
        assert_eq!(
            started(&["rm -rf /", "../claude"]),
            Outcome::Start("claude".into(), None),
            "stored text is never run"
        );
        assert_eq!(press(&mut Menu::new(Vec::new(), &[]), KeyCode::Enter), Outcome::Open);
        let ctrl_c = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(menu(&[]).input(ctrl_c), Outcome::Close);
    }

    #[test]
    fn an_agent_that_is_not_installed_says_so_and_does_not_start() {
        let mut m = menu(&["gemini"]);
        let shown = rows(&mut m, 60, 8).join("\n");
        assert!(shown.contains("❯ gemini · Can't find agy") && !shown.contains("[2J"), "{shown}");
        assert_eq!(press(&mut m, KeyCode::Enter), Outcome::Open);
        assert!(rows(&mut m, 60, 8)[7].contains("can't be started"));
        let click = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(m.input(Event::Mouse(click(3))), Outcome::Open, "a click on it");
        assert_eq!(m.input(Event::Mouse(click(6))), Outcome::Open, "a click below the list");
        assert_eq!(m.input(Event::Mouse(click(2))), Outcome::Open, "one click selects");
        assert_eq!(m.input(Event::Mouse(click(2))), Outcome::Start("claude".into(), None));
    }

    #[test]
    fn models_are_added_below_the_agents_and_start_with_their_own() {
        let model = |agent: &str, id: &str, name: &str| Model { agent: agent.into(), id: id.into(), name: name.into() };
        let mut m = menu(&["x\u{1b}[2J"]);
        let mut found = vec![model("claude", "opus", "Opus")];
        m.found(&found);
        found.push(model("x\u{1b}[2J", "$(rm)", "Odd"));
        m.found(&found);
        let shown = rows(&mut m, 60, 9).join("\n");
        assert!(shown.contains("❯ x ") && shown.contains("  Opus · claude") && !shown.contains("[2J"), "{shown}");
        assert_eq!(shown.matches("Opus").count(), 1);
        press(&mut m, KeyCode::Down);
        assert_eq!(press(&mut m, KeyCode::Enter), Outcome::Start("claude".into(), Some("opus".into())));
        (0..5).for_each(|_| _ = press(&mut m, KeyCode::Down));
        assert_eq!(press(&mut m, KeyCode::Enter), Outcome::Start("x\u{1b}[2J".into(), Some("$(rm)".into())));
    }

    #[test]
    fn a_long_list_scrolls_and_tiny_windows_do_not_crash() {
        let agents = (0..30).map(|i| (format!("agent-{i}."), None)).collect();
        let mut m = Menu::new(agents, &[]);
        (0..40).for_each(|_| _ = press(&mut m, KeyCode::Down));
        assert!(rows(&mut m, 40, 10).join("\n").contains("❯ agent-29."));
        for (w, h) in [(1, 1), (3, 2), (200, 60)] {
            rows(&mut m, w, h);
        }
    }
}
