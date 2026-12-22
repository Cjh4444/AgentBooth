//! Application state, input handling and drawing.

use std::{collections::VecDeque, io, path::PathBuf, process::Command, time::Instant};

use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOptions, SessionUpdate,
    StopReason,
};
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear},
};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    agent::{FromAgent, ToAgent},
    composer::Composer,
    panel::{Outcome, Panel},
    text::{Action, Row, clean, dim, one_line, plain},
    transcript::{Item, Point, Transcript},
};

pub type Clipboard = Box<dyn Fn(&str) -> io::Result<()>>;
/// Choices as (label, value).
type Choices = Vec<(String, String)>;
type PanelRows = Vec<(Row, Option<Target>)>;

const WHEEL: usize = 3;
const COMPLETIONS: usize = 8;

#[derive(Clone)]
enum Target {
    Row(Action),
    Option(usize),
    Completion(usize),
    Bottom,
}

struct Selection {
    from: Point,
    to: Point,
    /// What was under the mouse when it was pressed, if this turns out to be a click.
    target: Option<Target>,
    moved: bool,
}

#[derive(PartialEq)]
enum State {
    Starting,
    Idle,
    Working,
    Gone,
}

pub struct App {
    agent: String,
    cwd: PathBuf,
    branch: String,
    wanted_mode: Option<String>,
    commands: UnboundedSender<ToAgent>,
    clipboard: Clipboard,
    transcript: Transcript,
    composer: Composer,
    panels: VecDeque<Box<Panel>>,
    queue: VecDeque<String>,
    options: Vec<SessionConfigOption>,
    slash: Vec<(String, String)>,
    completion: usize,
    state: State,
    since: Instant,
    pub session: Option<String>,
    pub title: String,
    usage: Option<(u64, u64)>,
    toast: Option<(String, Instant)>,
    quit_armed: Option<Instant>,
    pub quit: bool,
    /// First visible row, or `None` to follow the newest output.
    top: Option<usize>,
    selection: Option<Selection>,
    view: Rect,
    rows: usize,
    targets: Vec<(Rect, Target)>,
}

pub fn pbcopy(text: &str) -> io::Result<()> {
    use std::io::Write;
    let mut child = Command::new("pbcopy").env("LC_CTYPE", "UTF-8").stdin(std::process::Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    if child.wait()?.success() { Ok(()) } else { Err(io::Error::other("pbcopy failed")) }
}

impl App {
    pub fn new(
        agent: String,
        cwd: PathBuf,
        wanted_mode: Option<String>,
        commands: UnboundedSender<ToAgent>,
        clipboard: Clipboard,
    ) -> Self {
        let mut app = Self {
            title: agent.clone(),
            agent,
            cwd,
            branch: String::new(),
            wanted_mode,
            commands,
            clipboard,
            transcript: Transcript::default(),
            composer: Composer::default(),
            panels: VecDeque::new(),
            queue: VecDeque::new(),
            options: Vec::new(),
            slash: Vec::new(),
            completion: 0,
            state: State::Starting,
            since: Instant::now(),
            session: None,
            usage: None,
            toast: None,
            quit_armed: None,
            quit: false,
            top: None,
            selection: None,
            view: Rect::default(),
            rows: 0,
            targets: Vec::new(),
        };
        app.read_branch();
        app
    }

    fn read_branch(&mut self) {
        let out = Command::new("git").args(["branch", "--show-current"]).current_dir(&self.cwd).output();
        self.branch = out
            .ok()
            .filter(|o| o.status.success())
            .map(|o| one_line(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default();
    }

    /// Whether the screen changes with time alone.
    pub fn animated(&self) -> bool {
        self.state == State::Working || self.state == State::Starting || self.toast.is_some()
    }

    pub fn needs_you(&self) -> bool {
        self.panels.front().is_some_and(|p| !p.is_setting())
    }

    // ---- From the agent ----

    pub fn agent_event(&mut self, event: FromAgent) {
        match event {
            FromAgent::Ready { session, options } => {
                self.session = Some(session);
                self.options = options;
                self.state = State::Idle;
                self.use_wanted_mode();
                self.send_next();
            }
            FromAgent::Update(update) => self.update(*update),
            FromAgent::Permission(request, reply) => {
                self.panels.push_back(Box::new(Panel::permission(*request, reply)));
            }
            FromAgent::Question { message, schema, reply } => {
                self.panels.extend(Panel::question(message, &schema, reply).map(Box::new));
            }
            FromAgent::Turn(result) => {
                self.state = State::Idle;
                self.read_branch();
                match result {
                    Ok(StopReason::Cancelled) => self.transcript.push(Item::Notice("Stopped.".into())),
                    Ok(StopReason::MaxTokens) => {
                        self.transcript.push(Item::Notice("Stopped: the reply hit the length limit.".into()))
                    }
                    Ok(StopReason::Refusal) => {
                        self.transcript.push(Item::Notice("The agent declined to continue.".into()))
                    }
                    Ok(_) => {}
                    Err(e) => self.transcript.push(Item::Error(e)),
                }
                self.send_next();
            }
            FromAgent::Options(options) => self.options = options,
            FromAgent::Failed(message) => self.transcript.push(Item::Error(message)),
            FromAgent::Exited(reason) => {
                self.cancel_panels();
                self.state = State::Gone;
                let reason = reason.map(|r| format!(" {r}")).unwrap_or_default();
                let resume = self.resume_command().map(|c| format!("\nTo pick up again: {c}")).unwrap_or_default();
                self.transcript.push(Item::Error(format!("{} stopped.{reason}{resume}", self.agent)));
            }
        }
    }

    fn update(&mut self, update: SessionUpdate) {
        match update {
            SessionUpdate::AvailableCommandsUpdate(u) => {
                self.slash = u
                    .available_commands
                    .iter()
                    .map(|c| (format!("/{}", one_line(&c.name)), one_line(&c.description)))
                    .collect();
            }
            SessionUpdate::ConfigOptionUpdate(u) => self.options = u.config_options,
            SessionUpdate::CurrentModeUpdate(u) => {
                let mode = self.options.iter_mut().find(|o| o.category == Some(SessionConfigOptionCategory::Mode));
                if let Some(SessionConfigKind::Select(s)) = mode.map(|o| &mut o.kind) {
                    s.current_value = u.current_mode_id.to_string().into();
                }
            }
            SessionUpdate::SessionInfoUpdate(u) => {
                if let Some(title) = u.title.value() {
                    self.title = one_line(title);
                }
            }
            SessionUpdate::UsageUpdate(u) => self.usage = Some((u.used, u.size)),
            other => self.transcript.apply(other, self.state == State::Starting),
        }
    }

    fn use_wanted_mode(&mut self) {
        let Some(wanted) = self.wanted_mode.take() else { return };
        let mode = self.options.iter().find(|o| o.category == Some(SessionConfigOptionCategory::Mode));
        let Some((id, choices, current)) = mode.and_then(choices) else { return };
        if choices.iter().any(|(_, v)| *v == wanted) {
            if current != wanted {
                self.send(ToAgent::Set { id, value: wanted });
            }
        } else {
            let note = format!("{} doesn't offer {wanted} mode here, so it stays in {current} mode.", self.agent);
            self.transcript.push(Item::Notice(note));
        }
    }

    fn send(&self, command: ToAgent) {
        // A closed channel means the agent is gone, which Exited reports.
        _ = self.commands.send(command);
    }

    fn send_next(&mut self) {
        if let Some(text) = self.queue.pop_front() {
            self.prompt(text);
        }
    }

    fn prompt(&mut self, text: String) {
        self.transcript.push(Item::User(text.clone()));
        self.send(ToAgent::Prompt(text));
        self.state = State::Working;
        self.since = Instant::now();
        self.top = None;
    }

    pub fn cancel_panels(&mut self) {
        for p in self.panels.drain(..) {
            p.cancel();
        }
    }

    pub fn resume_command(&self) -> Option<String> {
        let id = self.session.as_deref()?;
        let safe = id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c));
        safe.then(|| format!("acpx {} --resume {id}", self.agent))
    }

    // ---- From the user ----

    pub fn input(&mut self, event: Event) {
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
            Event::Mouse(m) => self.mouse(m),
            Event::Paste(t) if self.panels.front().is_none_or(|p| p.takes_text()) => {
                // Terminals may send pasted line ends as carriage returns.
                self.composer.insert(&clean(&t.replace("\r\n", "\n").replace('\r', "\n")));
            }
            _ => {}
        }
    }

    fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && k.code == KeyCode::Char('c') {
            return self.interrupt();
        }
        self.quit_armed = None;
        match k.code {
            KeyCode::PageUp => return self.scroll(-(self.view.height as isize - 2)),
            KeyCode::PageDown => return self.scroll(self.view.height as isize - 2),
            KeyCode::Char('y') if ctrl => {
                return match self.transcript.last_copy() {
                    Some(text) => self.copy(&text),
                    None => self.say("Nothing to copy yet"),
                };
            }
            _ => {}
        }
        if !self.panels.is_empty() && self.panel_key(k) {
            return;
        }
        let completions = self.completions();
        match k.code {
            KeyCode::Up if !completions.is_empty() => self.completion = self.completion.saturating_sub(1),
            KeyCode::Down if !completions.is_empty() => {
                self.completion = (self.completion + 1).min(completions.len() - 1);
            }
            KeyCode::Tab if !completions.is_empty() => {
                self.composer.set(format!("{} ", completions[self.completion.min(completions.len() - 1)].0));
            }
            KeyCode::BackTab => self.next_mode(),
            KeyCode::Enter if shift || alt => self.composer.insert("\n"),
            KeyCode::Char('j') if ctrl => self.composer.insert("\n"),
            KeyCode::Enter => {
                if let Some((name, _)) = completions.get(self.completion) {
                    self.composer.set(name.clone());
                }
                self.submit();
            }
            KeyCode::Esc if self.state == State::Working => self.stop(),
            KeyCode::Esc => self.selection = None,
            KeyCode::Backspace if alt || ctrl => self.composer.delete(Composer::word_left),
            KeyCode::Backspace => self.composer.delete(Composer::left),
            KeyCode::Delete => self.composer.delete(Composer::right),
            KeyCode::Char('w') if ctrl => self.composer.delete(Composer::word_left),
            KeyCode::Char('u') if ctrl => self.composer.delete(Composer::home),
            KeyCode::Char('k') if ctrl => self.composer.delete(Composer::end),
            KeyCode::Char('d') if ctrl && self.composer.text.is_empty() => self.quit = true,
            KeyCode::Char('d') if ctrl => self.composer.delete(Composer::right),
            KeyCode::Char('a') if ctrl => self.composer.home(),
            KeyCode::Char('e') if ctrl => self.composer.end(),
            KeyCode::Left if alt || ctrl => self.composer.word_left(),
            KeyCode::Right if alt || ctrl => self.composer.word_right(),
            KeyCode::Char('b') if alt => self.composer.word_left(),
            KeyCode::Char('f') if alt => self.composer.word_right(),
            KeyCode::Left => self.composer.left(),
            KeyCode::Right => self.composer.right(),
            KeyCode::Home => self.composer.home(),
            KeyCode::End => self.composer.end(),
            KeyCode::Up => self.composer.up(),
            KeyCode::Down => self.composer.down(),
            KeyCode::Char(c) if !ctrl && !alt => {
                self.composer.insert(c.encode_utf8(&mut [0; 4]));
                self.completion = 0;
            }
            _ => {}
        }
    }

    /// Returns false if the key belongs to the prompt instead.
    fn panel_key(&mut self, k: KeyEvent) -> bool {
        let typing = !self.composer.text.is_empty();
        let Some(panel) = self.panels.front_mut() else { return false };
        let text_ok = panel.takes_text();
        let index = match k.code {
            KeyCode::Char(c @ '1'..='9') if !(text_ok && typing) => Some(c as usize - '1' as usize),
            _ => None,
        };
        match k.code {
            KeyCode::Up | KeyCode::Down if !(text_ok && typing) => panel.step(k.code == KeyCode::Down),
            KeyCode::Esc | KeyCode::Enter => {
                if panel.settled() {
                    let Some(panel) = self.panels.pop_front() else { return true };
                    if k.code == KeyCode::Esc {
                        panel.refuse();
                    } else {
                        let text = if text_ok { self.composer.take() } else { String::new() };
                        let outcome = panel.confirm(&text);
                        self.outcome(outcome);
                    }
                }
            }
            _ if index.is_some() => {
                if panel.settled()
                    && let (Some(panel), Some(i)) = (self.panels.pop_front(), index)
                {
                    let outcome = panel.choose(i);
                    self.outcome(outcome);
                }
            }
            _ => {
                if text_ok {
                    return false;
                }
                panel.settled();
            }
        }
        true
    }

    fn outcome(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Open(panel) => self.panels.push_front(panel),
            Outcome::Closed => {}
            Outcome::Set { id, value } => self.send(ToAgent::Set { id, value }),
        }
    }

    fn interrupt(&mut self) {
        if self.state == State::Working {
            self.stop();
        } else if !self.composer.text.is_empty() {
            self.composer.take();
        } else if self.quit_armed.is_some_and(|t| t.elapsed().as_secs() < 2) {
            self.quit = true;
        } else {
            self.quit_armed = Some(Instant::now());
            self.say("Press ctrl+c again to quit");
        }
    }

    fn stop(&mut self) {
        self.send(ToAgent::Cancel);
        self.cancel_panels();
        // Give queued prompts back rather than sending them after a stop.
        if !self.queue.is_empty() {
            let mut text: Vec<String> = self.queue.drain(..).collect();
            text.extend((!self.composer.text.is_empty()).then(|| self.composer.text.clone()));
            self.composer.set(text.join("\n"));
        }
        self.say("Stopping...");
    }

    fn submit(&mut self) {
        if self.composer.text.trim().is_empty() {
            return;
        }
        if self.composer.text.starts_with(':') {
            let text = self.composer.take();
            return self.command(text.trim_start_matches(':').trim());
        }
        match self.state {
            State::Gone => self.say("The agent has stopped"),
            State::Idle => {
                let text = self.composer.take();
                self.prompt(text);
            }
            State::Starting | State::Working => {
                let text = self.composer.take();
                self.queue.push_back(text);
            }
        }
    }

    fn command(&mut self, line: &str) {
        let (name, value) = line.split_once(' ').map_or((line, ""), |(n, v)| (n, v.trim()));
        match name {
            "quit" | "q" => return self.quit = true,
            "help" => return self.transcript.push(Item::Notice(HELP.into())),
            _ => {}
        }
        let found = self.options.iter().find(|o| setting_name(o) == name || o.id.to_string() == name);
        let Some((option, (id, choices, current))) = found.and_then(|o| Some((o, choices(o)?))) else {
            self.say(&format!("There's no :{name} command"));
            return;
        };
        if value.is_empty() {
            let panel = Panel::setting(one_line(&option.name), id, choices, &current);
            // Behind an approval, a picker would steal its keys.
            if self.panels.is_empty() {
                self.panels.push_back(Box::new(panel));
            }
        } else if choices.iter().any(|(_, v)| v == value) {
            self.send(ToAgent::Set { id, value: value.to_owned() });
        } else {
            self.say(&format!("\"{value}\" isn't a choice for :{name}"));
        }
    }

    /// Shift+tab: the next mode, skipping any that turns permission checks off.
    fn next_mode(&mut self) {
        let mode = self.options.iter().find(|o| o.category == Some(SessionConfigOptionCategory::Mode));
        let Some((id, choices, current)) = mode.and_then(choices) else { return };
        let modes: Vec<&String> =
            choices.iter().map(|(_, v)| v).filter(|v| !v.to_lowercase().contains("bypass")).collect();
        if modes.is_empty() {
            return;
        }
        let at = modes.iter().position(|v| **v == current).map_or(0, |i| (i + 1) % modes.len());
        self.send(ToAgent::Set { id, value: modes[at].clone() });
    }

    fn completions(&self) -> Vec<(String, String)> {
        let text = &self.composer.text;
        if text.contains(char::is_whitespace) || self.panels.iter().any(|p| p.takes_text()) {
            return Vec::new();
        }
        let own = || {
            let mut list: Vec<(String, String)> = self
                .options
                .iter()
                .filter(|o| choices(o).is_some())
                .map(|o| (format!(":{}", setting_name(o)), one_line(&o.name)))
                .collect();
            list.push((":help".into(), "Keys and commands".into()));
            list.push((":quit".into(), "Close acpx".into()));
            list
        };
        let all = match text.chars().next() {
            Some('/') => self.slash.clone(),
            Some(':') => own(),
            _ => return Vec::new(),
        };
        let typed = text.to_lowercase();
        let (mut first, rest): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|(n, _)| n.to_lowercase().starts_with(&typed));
        first.extend(rest.into_iter().filter(|(n, _)| n.to_lowercase().contains(&typed[1..])));
        first
    }

    fn mouse(&mut self, m: MouseEvent) {
        let at = (m.column, m.row).into();
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = m.kind == MouseEventKind::ScrollDown;
                if !self.view.contains(at)
                    && let Some(p) = self.panels.front_mut()
                {
                    p.scroll = if down { p.scroll + WHEEL } else { p.scroll.saturating_sub(WHEEL) };
                    return;
                }
                self.scroll(if down { WHEEL as isize } else { -(WHEEL as isize) });
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let target = self.targets.iter().rev().find(|(r, _)| r.contains(at)).map(|(_, t)| t.clone());
                self.selection = None;
                if self.view.contains(at) && !matches!(target, Some(Target::Bottom)) {
                    let p = self.point(m.column, m.row);
                    self.selection = Some(Selection { from: p, to: p, target, moved: false });
                } else if let Some(t) = target {
                    self.click(t);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selection.is_some() => {
                if m.row <= self.view.y {
                    self.scroll(-1);
                } else if m.row + 1 >= self.view.bottom() {
                    self.scroll(1);
                }
                let p = self.point(m.column, m.row);
                if let Some(s) = &mut self.selection {
                    s.moved |= p != s.from;
                    s.to = p;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some(s) = &self.selection else { return };
                if s.moved {
                    let text = self.transcript.selected(s.from.min(s.to), s.from.max(s.to));
                    if !text.trim().is_empty() {
                        self.copy(&text);
                    }
                } else if let Some(t) = self.selection.take().and_then(|s| s.target) {
                    self.click(t);
                }
            }
            _ => {}
        }
    }

    fn click(&mut self, target: Target) {
        match target {
            Target::Row(Action::Copy(text)) => self.copy(&text),
            Target::Row(Action::Toggle(i)) => {
                self.top = Some(self.first_row());
                self.transcript.toggle(i);
            }
            Target::Option(i) => {
                if let Some(p) = self.panels.pop_front() {
                    let outcome = p.choose(i);
                    self.outcome(outcome);
                }
            }
            Target::Completion(i) => {
                if let Some((name, _)) = self.completions().get(i) {
                    self.composer.set(format!("{name} "));
                }
            }
            Target::Bottom => self.top = None,
        }
    }

    fn copy(&mut self, text: &str) {
        match (self.clipboard)(text) {
            Ok(()) => self.say("Copied"),
            Err(e) => self.say(&format!("Couldn't copy: {e}")),
        }
    }

    fn say(&mut self, text: &str) {
        self.toast = Some((one_line(text), Instant::now()));
    }

    fn first_row(&self) -> usize {
        let last = self.rows.saturating_sub(self.view.height.into());
        self.top.unwrap_or(last).min(last)
    }

    fn scroll(&mut self, by: isize) {
        let top = self.first_row().saturating_add_signed(by);
        self.top = (top + usize::from(self.view.height) < self.rows).then_some(top);
    }

    fn point(&self, column: u16, row: u16) -> Point {
        let row = row.clamp(self.view.y, self.view.bottom().saturating_sub(1)) - self.view.y;
        (self.first_row() + usize::from(row), column.saturating_sub(self.view.x).into())
    }

    // ---- Drawing ----

    pub fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < 20 || area.height < 8 {
            frame.render_widget("Window too small", area);
            return;
        }
        self.targets.clear();
        if self.toast.as_ref().is_some_and(|(_, t)| t.elapsed().as_secs() >= 2) {
            self.toast = None;
        }
        let inner = usize::from(area.width) - 4;
        let (input, cursor) = self.composer.layout(inner);
        let input_height = input.len().min(usize::from(area.height) / 3).max(1);
        let panel = self.panel_rows(inner, usize::from(area.height) * 2 / 3 - input_height.min(4));
        let popup_height = panel.as_ref().map_or(0, |(rows, _)| rows.len() + 2);
        let [view, popup, composer, status] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(popup_height as u16),
            Constraint::Length(input_height as u16 + 2),
            Constraint::Length(1),
        ])
        .areas(area);

        self.draw_transcript(frame, view.inner(ratatui::layout::Margin::new(1, 0)));
        if let Some((rows, title)) = panel {
            let color = if self.needs_you() { Color::Yellow } else { Color::Cyan };
            let block =
                Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(color)).title(title);
            let at = popup.inner(ratatui::layout::Margin::new(2, 1));
            frame.render_widget(block, popup);
            for (i, (row, target)) in rows.into_iter().enumerate() {
                let y = at.y + i as u16;
                if y < at.bottom() {
                    self.draw_row(frame, &row, Rect::new(at.x, y, at.width, 1), target);
                }
            }
        } else if self.panels.is_empty() {
            self.draw_completions(frame, composer);
        }

        let block = Block::bordered().border_type(BorderType::Rounded).border_style(dim());
        frame.render_widget(block, composer);
        let skip = (cursor.1 + 1).saturating_sub(input_height);
        for (i, row) in input.iter().skip(skip).take(input_height).enumerate() {
            let at = Rect::new(composer.x + 2, composer.y + 1 + i as u16, inner as u16, 1);
            self.draw_row(frame, row, at, None);
        }
        if self.composer.text.is_empty() {
            let hint = match self.queue.len() {
                0 => format!("Message {}   / agent commands   : acpx commands", self.agent),
                n => format!("{n} queued: {}", one_line(&self.queue[n - 1])),
            };
            let hint: String = hint.chars().take(inner).collect();
            frame.buffer_mut().set_string(composer.x + 2, composer.y + 1, hint, dim());
        }
        if self.panels.front().is_none_or(|p| p.takes_text()) {
            frame.set_cursor_position((composer.x + 2 + cursor.0 as u16, composer.y + 1 + (cursor.1 - skip) as u16));
        }
        self.draw_status(frame, status);
    }

    fn draw_row(&mut self, frame: &mut Frame, row: &Row, at: Rect, target: Option<Target>) {
        let line = Line::from_iter(row.spans.iter().map(|(s, style)| Span::styled(s.as_str(), *style)));
        frame.buffer_mut().set_line(at.x, at.y, &line, at.width);
        if let Some(t) = target {
            self.targets.push((at, t));
        }
        for (cols, action) in &row.hits {
            if cols.start < usize::from(at.width) {
                let width = cols.len().min(usize::from(at.width) - cols.start);
                let r = Rect::new(at.x + cols.start as u16, at.y, width as u16, 1);
                self.targets.push((r, Target::Row(action.clone())));
            }
        }
    }

    fn draw_transcript(&mut self, frame: &mut Frame, view: Rect) {
        if self.view.width != view.width {
            self.selection = None;
        }
        self.view = view;
        self.rows = self.transcript.layout(view.width.into());
        let first = self.first_row();
        let visible: Vec<(usize, Row)> =
            self.transcript.rows(first..first + usize::from(view.height)).map(|(n, r)| (n, r.clone())).collect();
        for (n, row) in &visible {
            let at = Rect::new(view.x, view.y + (n - first) as u16, view.width, 1);
            self.draw_row(frame, row, at, None);
            if let Some(s) = self.selection.as_ref().filter(|s| s.moved) {
                let (from, to) = (s.from.min(s.to), s.from.max(s.to));
                if (from.0..=to.0).contains(n) {
                    let start = if *n == from.0 { from.1 } else { 0 }.max(row.content.start);
                    let end =
                        if *n == to.0 { to.1 + 1 } else { usize::MAX }.min(row.content.end).min(view.width.into());
                    if start < end {
                        let r = Rect::new(view.x + start as u16, at.y, (end - start) as u16, 1);
                        frame.buffer_mut().set_style(r, Style::new().add_modifier(Modifier::REVERSED));
                    }
                }
            }
        }
        if self.top.is_some() {
            let label = " ↓ newest ";
            let width = label.chars().count() as u16;
            let at = Rect::new(view.right().saturating_sub(width), view.bottom() - 1, width, 1);
            frame.buffer_mut().set_string(at.x, at.y, label, Style::new().fg(Color::Black).bg(Color::Cyan));
            self.targets.push((at, Target::Bottom));
        }
    }

    /// The front panel's rows, with the options always in view.
    fn panel_rows(&mut self, width: usize, height: usize) -> Option<(PanelRows, String)> {
        let more = self.panels.len();
        let p = self.panels.front_mut()?;
        let mut options = Vec::new();
        let mut selected_at = 0;
        for (i, (label, _)) in p.options.iter().enumerate() {
            let on = p.selected == Some(i);
            let style = if on { Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { Style::new() };
            let check = match (p.multi, p.checked[i]) {
                (true, true) => "☑ ",
                (true, false) => "☐ ",
                _ => "",
            };
            if on {
                selected_at = options.len();
            }
            let text = format!("{} {}. {check}{label}", if on { "❯" } else { " " }, i + 1);
            options.extend(plain(&text, style, width).into_iter().map(|r| (r, Some(Target::Option(i)))));
        }
        let room = height.saturating_sub(4).max(3);
        if options.len() > room {
            let skip = (selected_at + 1).saturating_sub(room);
            options = options.into_iter().skip(skip).take(room).collect();
        }
        let body = p.body(width);
        let space = height.saturating_sub(options.len() + 4).max(1);
        p.scroll = p.scroll.min(body.len().saturating_sub(space));
        let below = body.len().saturating_sub(p.scroll + space);
        let mut rows: Vec<(Row, Option<Target>)> =
            body.into_iter().skip(p.scroll).take(space).map(|r| (r, None)).collect();
        if below > 0 || p.scroll > 0 {
            let note = format!("↕ scroll here for the rest ({below} lines below)");
            rows.push((Row::new(vec![(note, Style::new().fg(Color::Yellow))]), None));
        } else if !rows.is_empty() && !options.is_empty() {
            rows.push((Row::default(), None));
        }
        rows.extend(options);
        rows.push((Row::new(vec![(p.hint.clone(), dim())]), None));
        let prefix = if p.is_permission() { "Allow? " } else { "" };
        let waiting = if more > 1 { format!(" (+{} waiting)", more - 1) } else { String::new() };
        Some((rows, format!(" {prefix}{}{waiting} ", p.title)))
    }

    fn draw_completions(&mut self, frame: &mut Frame, composer: Rect) {
        let list = self.completions();
        if list.is_empty() {
            return;
        }
        self.completion = self.completion.min(list.len() - 1);
        let skip = (self.completion + 1).saturating_sub(COMPLETIONS);
        let height = list.len().min(COMPLETIONS).min(composer.y.into()) as u16;
        let area = Rect::new(composer.x + 1, composer.y - height, composer.width - 2, height);
        frame.render_widget(Clear, area);
        for (i, (name, about)) in list.iter().enumerate().skip(skip).take(height.into()) {
            let at = Rect::new(area.x, area.y + (i - skip) as u16, area.width, 1);
            let style = if i == self.completion {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            let row = Row::new(vec![(format!(" {name}  "), style), (about.clone(), dim())]);
            self.draw_row(frame, &row, at, Some(Target::Completion(i)));
        }
    }

    fn draw_status(&mut self, frame: &mut Frame, at: Rect) {
        let mut parts = vec![self.agent.clone()];
        for category in [SessionConfigOptionCategory::Model, SessionConfigOptionCategory::Mode] {
            let option = self.options.iter().find(|o| o.category.as_ref() == Some(&category));
            if let Some((_, choices, current)) = option.and_then(choices) {
                let label = choices.into_iter().find(|(_, v)| *v == current).map_or(current, |(l, _)| l);
                parts.push(label.split(" - ").next().unwrap_or_default().to_owned());
            }
        }
        if let Some((used, size)) = self.usage.filter(|(_, size)| *size > 0) {
            parts.push(format!("{}% context", (used * 100).div_ceil(size)));
        }
        let folder = self.cwd.file_name().map(|n| one_line(&n.to_string_lossy())).unwrap_or_default();
        parts.push(if self.branch.is_empty() { folder } else { format!("{folder} ({})", self.branch) });
        let (state, color) = match (&self.toast, &self.state) {
            (Some((text, _)), _) => (text.clone(), Color::Green),
            _ if self.needs_you() => ("needs you".into(), Color::Yellow),
            (_, State::Starting) => (format!("starting {}s", self.since.elapsed().as_secs()), Color::Yellow),
            (_, State::Working) => (format!("working {}s · esc to stop", self.since.elapsed().as_secs()), Color::Cyan),
            (_, State::Idle) => ("ready".into(), Color::Green),
            (_, State::Gone) => ("stopped".into(), Color::Red),
        };
        let right = Line::styled(format!("{state} "), Style::new().fg(color)).right_aligned();
        let room = usize::from(at.width).saturating_sub(right.width() + 2) as u16;
        frame.buffer_mut().set_line(at.x + 1, at.y, &Line::styled(parts.join(" · "), dim()), room);
        frame.render_widget(right, at);
    }
}

const HELP: &str = "enter send · shift+enter or ctrl+j new line · esc stop · ctrl+c twice to quit
shift+tab next mode · ctrl+y copy the newest box · page up/down or wheel to scroll
drag to select and copy · click [ Copy ] on a box to copy all of it
/ lists the agent's commands · : lists acpx's own";

/// What a setting is called after the colon.
fn setting_name(o: &SessionConfigOption) -> String {
    match o.category {
        Some(SessionConfigOptionCategory::Mode) => "mode".into(),
        Some(SessionConfigOptionCategory::Model) => "model".into(),
        Some(SessionConfigOptionCategory::ThoughtLevel) => "effort".into(),
        _ => one_line(&o.id.to_string()),
    }
}

/// A setting's id, its choices as (label, value), and the current value.
fn choices(o: &SessionConfigOption) -> Option<(String, Choices, String)> {
    let SessionConfigKind::Select(s) = &o.kind else { return None };
    let options: Vec<_> = match &s.options {
        SessionConfigSelectOptions::Ungrouped(o) => o.iter().collect(),
        SessionConfigSelectOptions::Grouped(g) => g.iter().flat_map(|g| &g.options).collect(),
        _ => return None,
    };
    let label = |name: &str, about: Option<&String>| {
        one_line(&about.map_or_else(|| name.to_owned(), |d| format!("{name} - {d}")))
    };
    let list = options.iter().map(|c| (label(&c.name, c.description.as_ref()), c.value.to_string())).collect();
    Some((o.id.to_string(), list, s.current_value.to_string()))
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
