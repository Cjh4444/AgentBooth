//! The agents running in one window. One is shown; the others keep working behind it.

use std::time::Duration;

use ratatui::{
    Frame,
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout},
    style::{Color, Style},
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    task::JoinHandle,
    time::Instant,
};

use crate::{
    agent::FromAgent,
    app::{self, App, CONFIRM, switch::Arrival},
    bus::{self, Bus},
    grid::{self, Card, Grid},
    launch::Launch,
    models::Model,
    panel::SETTLE,
};

/// How long agents get to exit by themselves.
const GRACE: Duration = Duration::from_secs(3);
/// How long an agent gets to be ready to take over a conversation. `agy` once took a minute.
const PATIENCE: Duration = Duration::from_secs(120);

/// An event and the `Running::id` of the agent it came from.
pub type Tagged = (usize, FromAgent);

/// An agent's name and session id.
type Open = (String, String);

pub struct Running {
    /// Never used again in this window, so an event that arrives late can't reach another agent.
    pub id: usize,
    pub app: App,
    pub task: JoinHandle<()>,
}

/// What can cost the user unfinished work.
#[derive(Clone, Copy, PartialEq)]
pub enum Losing {
    Close,
    Quit,
    Reload,
}

/// An agent getting ready to take the place of the one with the id `old`, which goes on until then.
struct Moving {
    old: usize,
    new: Running,
    arrival: Arrival,
    since: Instant,
}

/// The subagents the grid shows instead of the window's agents.
struct Level {
    /// The `Running::id` of their agent.
    agent: usize,
    /// Only those of one live line, as (the subagent that shows it, its entry).
    line: Option<(Option<usize>, usize)>,
}

/// Never empty: a window without agents closes.
pub struct Agents {
    /// In the order they started.
    pub list: Vec<Running>,
    /// Which of the list is on screen. Private, so `show` is the only way to change it.
    shown: usize,
    /// Which of its subagents is on screen instead of it.
    child: Option<usize>,
    /// Open over the agent on screen, which then gets no input.
    pub grid: Option<Grid>,
    level: Option<Level>,
    /// The user closed the last agent from the grid, so the window should close.
    pub ended: bool,
    /// Whether one more is about to be added, once it's checked.
    pub opening: bool,
    moving: Option<Moving>,
    /// When an agent last came on screen, or a key was last ignored because one just had.
    pub switched: Option<Instant>,
    /// When ← was last pressed, if no other key was since.
    pub left: Option<Instant>,
    /// Whether the terminal has told of a key let go.
    releases: bool,
    next_id: usize,
    /// Agents on their way out, and the session each had open.
    closing: Vec<(Option<Open>, JoinHandle<()>)>,
    /// What the user was warned about, for which agents, and when.
    warned: Option<(Losing, Vec<usize>, Instant)>,
    events: UnboundedSender<Tagged>,
}

impl Agents {
    /// Also returns where the events of every agent arrive.
    pub fn new(
        app: App,
        events: UnboundedReceiver<FromAgent>,
        task: JoinHandle<()>,
    ) -> (Self, UnboundedReceiver<Tagged>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut agents = Self {
            list: Vec::new(),
            shown: 0,
            child: None,
            grid: None,
            level: None,
            ended: false,
            opening: false,
            moving: None,
            switched: None,
            left: None,
            releases: false,
            next_id: 0,
            closing: Vec::new(),
            warned: None,
            events: tx,
        };
        agents.add(app, events, task);
        (agents, rx)
    }

    /// Add an agent behind the one on screen. Returns its id.
    pub fn add(&mut self, mut app: App, mut events: UnboundedReceiver<FromAgent>, task: JoinHandle<()>) -> usize {
        let (id, all) = (self.next_id, self.events.clone());
        self.next_id += 1;
        // The terminal only says when it changes.
        if let Some(other) = self.list.first() {
            app.focused = other.app.focused;
        }
        // Ends once the app and the agent, which hold the other end, are gone.
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if all.send((id, event)).is_err() {
                    break;
                }
            }
        });
        self.list.push(Running { id, app, task });
        id
    }

    fn at(&self, id: usize) -> Option<usize> {
        self.list.iter().position(|r| r.id == id)
    }

    /// Put an agent on screen. What it asks counts as new, so keys and clicks meant for
    /// what was there before can't answer it.
    pub fn show(&mut self, id: usize) {
        self.show_at(id, None);
    }

    /// The same for one of its subagents.
    fn show_at(&mut self, id: usize, child: Option<usize>) {
        if let Some(at) = self.at(id) {
            (self.shown, self.child) = (at, child);
            self.shown().unsettle();
            self.switched = Some(Instant::now());
        }
    }

    pub fn shown_id(&self) -> usize {
        self.list[self.shown].id
    }

    /// The agent with this id, or the one on screen if it has closed.
    pub fn get(&mut self, id: usize) -> &mut App {
        let at = self.at(id).unwrap_or(self.shown);
        &mut self.list[at].app
    }

    /// Say why an agent couldn't be opened, where the user asked for it and where they look now.
    pub fn refused(&mut self, by: usize, why: &str) {
        self.get(by).refused(why);
        if self.grid.is_some() || self.child.is_some() || self.shown_id() != by {
            self.shown().say(why);
        }
    }

    /// Show an agent that has just started, unless the user is writing to the one on screen
    /// or looking at the grid, where its card is.
    pub fn show_new(&mut self, id: usize) {
        if self.grid.is_some() {
            return;
        }
        if self.shown().typing() {
            let name = self.get(id).name().to_owned();
            return self.shown().say(&format!("{name} has started · ctrl+t shows it"));
        }
        self.show(id);
    }

    /// Put a newly added agent in the place of another, which ends. The rest go on.
    /// If the other has got new work since the user chose to replace it, both stay.
    pub fn replace(&mut self, old: usize, new: usize) {
        // It may have closed since.
        let (Some(from), Some(to)) = (self.at(new), self.at(old)) else { return self.show_new(new) };
        let seen = self.shown_id();
        let app = &mut self.list[to].app;
        if app.has_new_work() {
            // The list of sessions the choice was made in.
            app.picker = None;
            let name = app.name().to_owned();
            if seen == old {
                self.show_new(new);
            }
            return self.shown().say(&format!("{name} has new work, so both stay open · ctrl+t shows all"));
        }
        self.list.swap(from, to);
        let gone = self.list.remove(from);
        self.list[to].app.replaces(&gone.app);
        self.end_one(gone);
        if seen == old {
            self.show(new);
        } else {
            // The same one stays on screen, wherever it is now.
            self.shown = self.at(seen).unwrap_or(0);
        }
    }

    /// Whether an agent is on its way that isn't in the list yet.
    pub fn is_opening(&self) -> bool {
        self.opening || self.moving.is_some()
    }

    /// Get a newly started agent ready to go on with the conversation of another, on the model `to`.
    pub fn start_move(
        &mut self,
        old: usize,
        app: App,
        events: UnboundedReceiver<FromAgent>,
        task: JoinHandle<()>,
        to: Model,
    ) {
        self.add(app, events, task);
        let Some(mut new) = self.list.pop() else { return };
        self.get(old).say(&format!("Switching to {}. This agent goes on until that is ready", to.name));
        let arrival = Arrival::new(&mut new.app, to);
        self.moving = Some(Moving { old, new, arrival, since: Instant::now() });
    }

    /// An event for the agent that isn't in the list yet. Returns whether the screen changed.
    fn arriving(&mut self, mut moving: Moving, event: FromAgent) -> bool {
        let Some(at) = self.at(moving.old) else {
            // Its conversation was closed.
            self.end_one(moving.new);
            return false;
        };
        let old = &mut self.list[at].app;
        let ready = match moving.arrival.event(&mut moving.new.app, old, event) {
            None => {
                self.moving = Some(moving);
                return false;
            }
            Some(ready) => ready,
        };
        let Moving { old: old_id, mut new, arrival, .. } = moving;
        let name = arrival.to.name.clone();
        if let Err(why) = ready.and_then(|()| new.app.take_place(old, arrival)) {
            self.give_up(old_id, new, &name, &why);
            return true;
        }
        let (seen, child, id) = (self.shown_id(), self.child, new.id);
        new.app.focused = self.list[at].app.focused;
        let gone = std::mem::replace(&mut self.list[at], new);
        self.end_one(gone);
        if seen == old_id {
            self.show_at(id, child);
        }
        true
    }

    /// The conversation stays with the agent it has.
    fn give_up(&mut self, old: usize, new: Running, name: &str, why: &str) {
        self.end_one(new);
        if self.at(old).is_some() {
            self.refused(old, &format!("Couldn't switch to {name}, so nothing changed: {}", why.trim_end_matches('.')));
        }
    }

    /// Close the agent on screen and show the next. False if it's the only one, which closes with the window.
    pub fn close_shown(&mut self) -> bool {
        self.close_id(self.shown_id())
    }

    fn close_id(&mut self, id: usize) -> bool {
        let Some(at) = self.at(id) else { return true };
        if self.list.len() < 2 {
            return false;
        }
        let seen = self.shown_id();
        let gone = self.list.remove(at);
        let (next, child) =
            if seen == id { (self.list[at.min(self.list.len() - 1)].id, None) } else { (seen, self.child) };
        let name = gone.app.name().to_owned();
        let resume = self.end_one(gone).map(|c| format!(" To pick up again: {c}")).unwrap_or_default();
        self.show_at(next, child);
        self.get(next).note(&format!("Closed {name}.{resume}"));
        if self.grid.is_some() {
            // The command is too long for one row, which couldn't be copied from either.
            let left = if resume.is_empty() { "" } else { " How to pick it up again is in the conversation" };
            self.shown().say(&format!("Closed {name}.{left}"));
        }
        true
    }

    /// Let one agent exit without the window waiting for it. Returns how to pick it up again.
    fn end_one(&mut self, gone: Running) -> Option<String> {
        if self.level.take_if(|level| level.agent == gone.id).is_some() {
            self.grid = Some(Grid::new(true));
        }
        let session = gone.app.open_session().map(|(agent, id)| (agent.to_owned(), id.to_owned()));
        let (resume, bus) = leave(gone.app);
        self.closing.retain(|(_, task)| !task.is_finished());
        self.closing.push((session, tokio::spawn(end(bus.into_iter().collect(), vec![gone.task]))));
        resume
    }

    /// Why a session can't be opened again now, if this window has it. Works without the message store.
    pub fn refusal(&self, agent: &str, id: &str) -> Option<String> {
        if let Some(r) = self.list.iter().find(|r| r.app.open_session() == Some((agent, id))) {
            return Some(format!("This session is already open in this window, as {}", r.app.name()));
        }
        let closing = self.closing.iter().any(|(session, task)| {
            !task.is_finished() && session.as_ref().is_some_and(|(a, i)| (a.as_str(), i.as_str()) == (agent, id))
        });
        closing.then(|| "This session is still closing. Try again in a moment".into())
    }

    /// Whether the user accepts what would be lost. If not yet, asks once, naming the
    /// agents. The answer covers only those.
    pub fn agreed(&mut self, what: Losing) -> bool {
        if what == Losing::Reload && self.is_opening() {
            // It isn't in the list yet, so it wouldn't come back.
            self.shown().say("An agent is still opening. Try :reload again in a moment");
            return false;
        }
        let asked = self.list.iter().filter(|r| what != Losing::Close || r.id == self.shown_id());
        let busy: Vec<(&Running, &str)> = asked.filter_map(|r| Some((r, r.app.unfinished()?))).collect();
        let ids: Vec<usize> = busy.iter().map(|(r, _)| r.id).collect();
        let problem = match busy[..] {
            [] => return true,
            [(r, why)] if r.id == self.shown_id() => why.to_owned(),
            [(r, why)] => format!("{}: {why}", r.app.name()),
            _ => {
                let names: Vec<&str> = busy.iter().take(3).map(|(r, _)| r.app.name()).collect();
                let more = busy.len() - names.len();
                let more = if more > 0 { format!(" and {more} more") } else { String::new() };
                format!("Unfinished work in {}{more}", names.join(", "))
            }
        };
        let warned = self.warned.take().filter(|(w, _, since)| *w == what && since.elapsed() < CONFIRM);
        if warned.is_some_and(|(_, about, _)| ids.iter().all(|id| about.contains(id))) {
            return true;
        }
        self.warned = Some((what, ids, Instant::now()));
        let again = match what {
            Losing::Close => ":close",
            Losing::Quit => "Quit",
            Losing::Reload => ":reload",
        };
        self.shown().say(&format!("{problem}. {again} again to drop it"));
        false
    }

    /// What starts all of these again, and which of them is on screen.
    pub fn launches(&self) -> (Vec<Launch>, usize) {
        (self.list.iter().map(|r| r.app.launch()).collect(), self.shown)
    }

    /// The agents and subagents that need the user. With `all`, also the one on screen.
    fn waiting(&self, all: bool) -> impl Iterator<Item = &App> {
        let seen = (self.shown, self.child);
        self.list.iter().enumerate().flat_map(move |(i, r)| {
            let own = r.app.needs_you().then_some((None, &r.app));
            let children = r.app.waiting_children().map(|(at, app)| (Some(at), app));
            own.into_iter().chain(children).filter(move |(at, _)| all || (i, *at) != seen).map(|(_, app)| app)
        })
    }

    /// Draw the agent on screen, which also says who waits behind it, or the grid.
    pub fn draw(&mut self, frame: &mut Frame) {
        // The grid hides every agent.
        let mut hidden = self.waiting(self.grid.is_some());
        let first = hidden.next().map(App::who);
        let more = hidden.count();
        let waiting = first.map(|first| match more {
            0 => format!("{first} needs you"),
            _ => format!("{first} and {more} more need you"),
        });
        let cards = self.cards();
        let Some(grid) = &mut self.grid else {
            self.shown().waiting = waiting.map(|w| format!("{w} · ←"));
            return self.shown().draw(frame);
        };
        // The card of an agent that waits may be scrolled out of view, so the last row names it.
        let [room, status] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(frame.area());
        grid.draw(frame, room, &cards);
        let hint = grid.hint(&cards).map(str::to_owned);
        let toast = self.shown().toast().map(str::to_owned);
        let level = self.level.as_ref().and_then(|level| self.at(level.agent));
        let whose = level.map(|at| format!("Subagents of {} · ← goes back", self.list[at].app.name()));
        let line = toast.or(waiting).or(whose).or(hint).unwrap_or_default();
        let width = usize::from(status.width.saturating_sub(1));
        frame.buffer_mut().set_stringn(status.x + 1, status.y, line, width, Style::new().fg(Color::Yellow));
    }

    fn cards(&self) -> Vec<Card> {
        if self.grid.is_none() {
            return Vec::new();
        }
        if let Some(level) = &self.level {
            let Some(at) = self.at(level.agent) else { return Vec::new() };
            let children = self.list[at].app.children.iter().enumerate();
            let children = children.filter(|(_, app)| level.line.is_none_or(|line| app.started_in(line)));
            let current = |i| (at, Some(i)) == (self.shown, self.child);
            return children.map(|(i, app)| app.card(i, current(i))).collect();
        }
        self.list.iter().enumerate().map(|(i, r)| r.app.card(r.id, i == self.shown)).collect()
    }

    fn grid_input(&mut self, event: &Event, held: bool) {
        let cards = self.cards();
        let Some(grid) = &mut self.grid else { return };
        let outcome = grid.input(event, &cards);
        if held && outcome == grid::Outcome::Back {
            return;
        }
        // In a level, a card's id is the subagent's place in its agent's list.
        match (outcome, self.level.as_ref().map(|level| level.agent)) {
            (grid::Outcome::None, _) => {}
            (grid::Outcome::Show(at), Some(agent)) => {
                (self.grid, self.level) = (None, None);
                self.show_at(agent, Some(at));
            }
            (grid::Outcome::Back, Some(agent)) => {
                self.level = None;
                self.grid = Some(Grid::new(true).on(agent));
            }
            // Subagents aren't closed or started here, and are listed without levels of their own.
            (_, Some(_)) => {}
            (grid::Outcome::Into(id), None) => self.go_into(Level { agent: id, line: None }),
            (grid::Outcome::Close(id), None) => self.ended = !self.close_id(id),
            (grid::Outcome::Show(id), None) => {
                self.grid = None;
                self.show(id);
            }
            (grid::Outcome::Back, None) => {
                self.grid = None;
                self.show_at(self.shown_id(), self.child);
            }
            (grid::Outcome::New, None) => {
                self.grid = None;
                // A subagent has no prompt to write it in.
                self.show(self.shown_id());
                self.shown().suggest(":new ");
            }
        }
    }

    fn go_into(&mut self, level: Level) {
        (self.grid, self.level) = (Some(Grid::new(false)), Some(level));
    }

    /// The agent or subagent on screen.
    pub fn shown(&mut self) -> &mut App {
        let app = &mut self.list[self.shown].app;
        match self.child {
            // Subagents are never removed from their agent.
            Some(at) => &mut app.children[at],
            None => app,
        }
    }

    pub fn apps(&mut self) -> impl Iterator<Item = &mut App> {
        self.list.iter_mut().map(|r| &mut r.app)
    }

    /// Returns whether the event may have changed the screen.
    pub fn event(&mut self, (id, event): Tagged) -> bool {
        if let Some(moving) = self.moving.take_if(|m| m.new.id == id) {
            return self.arriving(moving, event);
        }
        // An agent closed since then has no use for it.
        let Some(at) = self.at(id) else { return false };
        let app = &mut self.list[at].app;
        let needs = |app: &App| (app.needs_you(), app.waiting_children().count());
        let needed = needs(app);
        app.agent_event(event);
        needs(app) != needed || at == self.shown || self.grid.is_some()
    }

    /// Whether ← is held down. It then moves the cursor or the selection, but opening or leaving
    /// the grid takes a new press. Some terminals tell neither repeats nor releases, and there
    /// presses close together count as one held down.
    fn left_held(&mut self, k: &KeyEvent) -> bool {
        let left = k.code == KeyCode::Left;
        let before = std::mem::replace(&mut self.left, left.then(Instant::now));
        let again = !self.releases && before.is_some_and(|t| t.elapsed() < SETTLE);
        left && (k.kind == KeyEventKind::Repeat || again)
    }

    /// Only the grid, if open, or else the agent on screen gets input. Focus is about the window, so all of them hear of it.
    pub fn input(&mut self, event: Event) {
        let held = match &event {
            // Nothing else is done on a release.
            Event::Key(k) if k.kind == KeyEventKind::Release => return self.releases = true,
            Event::Key(k) => self.left_held(k),
            _ => false,
        };
        match event {
            Event::FocusGained | Event::FocusLost => self.apps().for_each(|app| app.input(event.clone())),
            event if self.grid.is_some() => self.grid_input(&event, held),
            // Pressed for what was on screen before. A key held down goes on being ignored.
            // Those that leave the grid would stop the agent behind it.
            Event::Key(k)
                if (matches!(k.code, KeyCode::Enter | KeyCode::Esc)
                    || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)))
                    && self.switched.is_some_and(|t| t.elapsed() < SETTLE) =>
            {
                self.switched = Some(Instant::now());
            }
            event => {
                let app = self.shown();
                app.input(event);
                let (grid, entry) = (std::mem::take(&mut app.open_grid) && !held, app.open_children.take());
                let (agent, by) = (self.shown_id(), self.child);
                if let Some(at) = by {
                    // An answer changes its live line.
                    self.get(agent).refresh(at);
                }
                if let Some(entry) = entry {
                    self.go_into(Level { agent, line: Some((by, entry)) });
                } else if grid && by.is_some() {
                    self.go_into(Level { agent, line: None });
                } else if grid {
                    self.grid = Some(Grid::new(true));
                }
            }
        }
    }

    pub fn tick(&mut self) {
        if let Some(Moving { old, new, arrival, .. }) = self.moving.take_if(|m| m.since.elapsed() >= PATIENCE) {
            self.give_up(old, new, &arrival.to.name, "its agent took too long to start");
        }
        // The user's status commands and quota queries run only for the line on screen.
        self.shown().poll_status();
        app::tick(&mut self.apps().collect::<Vec<_>>());
    }

    pub fn window_title(&self) -> String {
        let hidden = self.waiting(false).count();
        let app = &self.list[self.shown].app;
        let title = self.child.map_or(app, |at| &app.children[at]).window_title();
        if hidden == 0 { title } else { format!("({hidden}) {title}") }
    }

    /// End every agent. Returns how to pick up each of them again.
    pub async fn close(mut self) -> Vec<String> {
        if let Some(moving) = self.moving.take() {
            // Nothing was said to it yet.
            self.end_one(moving.new);
        }
        // All are told before any is waited for, so they share the time.
        let (apps, tasks): (Vec<_>, Vec<_>) = self.list.into_iter().map(|r| (r.app, r.task)).unzip();
        let (resume, buses): (Vec<_>, Vec<_>) = apps.into_iter().map(leave).unzip();
        end(buses.into_iter().flatten().collect(), tasks).await;
        for (_, task) in self.closing {
            _ = task.await;
        }
        resume.into_iter().flatten().collect()
    }
}

/// Cancel what the agent still asks and let it exit. Returns how to pick it up again, and
/// its place in the message store, which it keeps until it has.
fn leave(mut app: App) -> (Option<String>, Option<Bus>) {
    app.cancel_panels();
    // Dropping the app closes the command channel, which ends the agent cleanly.
    (app.resume_command(), app.take_bus())
}

/// Wait for agents that were told to exit, and then tell the other windows, once for all of them.
async fn end(buses: Vec<Bus>, tasks: Vec<JoinHandle<()>>) {
    let deadline = Instant::now() + GRACE;
    let buses = tokio::task::spawn_blocking(move || {
        // If the store is busy, the last check-in still covers most of the wait.
        _ = bus::closing(&buses);
        buses
    });
    for mut task in tasks {
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            // This kills it, so it can't go on working behind the next session.
            task.abort();
            _ = task.await;
        }
    }
    if let Ok(buses) = buses.await {
        // If this fails, the sessions count as closed a few seconds later.
        _ = tokio::task::spawn_blocking(move || bus::leave(&buses)).await;
    }
}
