//! The agents running in one window. One is shown; the others keep working behind it.

use std::time::Duration;

use ratatui::crossterm::event::Event;
use tokio::{
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    task::JoinHandle,
    time::Instant,
};

use crate::{
    agent::FromAgent,
    app::{self, App},
};

/// How long agents get to exit by themselves.
const GRACE: Duration = Duration::from_secs(3);

/// An event and the `Running::id` of the agent it came from.
pub type Tagged = (usize, FromAgent);

pub struct Running {
    /// Never used again in this window, so an event that arrives late can't reach another agent.
    pub id: usize,
    pub app: App,
    pub task: JoinHandle<()>,
}

/// Never empty: a window without agents closes.
pub struct Agents {
    /// In the order they started.
    pub list: Vec<Running>,
    /// Which of the list is on screen.
    pub shown: usize,
    next_id: usize,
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
        let mut agents = Self { list: Vec::new(), shown: 0, next_id: 0, events: tx };
        agents.add(app, events, task);
        (agents, rx)
    }

    /// Add an agent behind the one on screen.
    pub fn add(&mut self, app: App, mut events: UnboundedReceiver<FromAgent>, task: JoinHandle<()>) {
        let (id, all) = (self.next_id, self.events.clone());
        self.next_id += 1;
        // Ends once the app and the agent, which hold the other end, are gone.
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if all.send((id, event)).is_err() {
                    break;
                }
            }
        });
        self.list.push(Running { id, app, task });
    }

    pub fn shown(&mut self) -> &mut App {
        &mut self.list[self.shown].app
    }

    pub fn apps(&mut self) -> impl Iterator<Item = &mut App> {
        self.list.iter_mut().map(|r| &mut r.app)
    }

    /// Returns whether the event was for the agent on screen.
    pub fn event(&mut self, (id, event): Tagged) -> bool {
        // An agent closed since then has no use for it.
        let Some(at) = self.list.iter().position(|r| r.id == id) else { return false };
        self.list[at].app.agent_event(event);
        at == self.shown
    }

    /// Only the agent on screen gets input. Focus is about the window, so all of them hear of it.
    pub fn input(&mut self, event: Event) {
        match event {
            Event::FocusGained | Event::FocusLost => self.apps().for_each(|app| app.input(event.clone())),
            event => self.shown().input(event),
        }
    }

    pub fn tick(&mut self) {
        // The user's status commands run only for the line on screen.
        self.shown().status.poll();
        app::tick(&mut self.apps().collect::<Vec<_>>());
    }

    pub fn window_title(&self) -> String {
        let hidden = self.list.iter().enumerate().filter(|(i, r)| *i != self.shown && r.app.needs_you()).count();
        let title = self.list[self.shown].app.window_title();
        if hidden == 0 { title } else { format!("({hidden}) {title}") }
    }

    /// End every agent. Returns how to pick up the one on screen again.
    pub async fn close(mut self) -> Option<String> {
        let deadline = Instant::now() + GRACE;
        let shown = self.list.remove(self.shown);
        let resume = leave(shown.app);
        // All are told before any is waited for, so they share the time.
        let mut tasks = vec![shown.task];
        for hidden in self.list {
            leave(hidden.app);
            tasks.push(hidden.task);
        }
        for task in tasks {
            end(task, deadline).await;
        }
        resume
    }
}

/// Cancel what the agent still asks, tell the other windows and let the agent
/// exit. Returns how to pick it up again.
fn leave(mut app: App) -> Option<String> {
    app.cancel_panels();
    app.leave();
    let resume = app.resume_command();
    // This closes the command channel, which ends the agent cleanly.
    drop(app);
    resume
}

async fn end(mut task: JoinHandle<()>, deadline: Instant) {
    if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
        // This kills it, so it can't go on working behind the next session.
        task.abort();
        _ = task.await;
    }
}
