//! Subagents. Each is an `App` of its own that its agent's `App` holds, so it is drawn,
//! scrolled and answered like any other, but only ever stopped or answered, never prompted.

use std::time::Instant;

use agent_client_protocol::{
    schema::MaybeUndefined,
    v1::schema::{ContentBlock, IdleStopReason, SessionUpdate, StateUpdate, SubagentUpdate},
};

use super::{App, CONFIRM, State};
use crate::{
    agent::{FromAgent, ToAgent},
    grid::{CardState, cut},
    panel::SETTLE,
    text::{clean, one_line},
    transcript::{Item, block_text},
};

/// Columns a subagent's name gets, so what stands behind it still shows.
const NAME: usize = 40;
/// How many lines tell of sessions booth doesn't know.
const STRAYS: usize = 3;
const READ_ONLY: &str = "Subagents only take answers from you. ← shows the others";

/// What an `App` that is a subagent knows beside its conversation.
pub(super) struct Child {
    id: String,
    /// The subagent that started it, or `None` for the agent itself.
    parent: Option<usize>,
    /// Its place in the live line of the conversation that started it.
    line: (usize, usize),
    title: String,
    pub role: String,
    /// The name of the agent it belongs to.
    pub of: String,
    pub can_cancel: bool,
    /// How its last work ended.
    pub end: CardState,
    /// Its result where it was started, and whether that is only booth's copy of its last words.
    result: Option<(usize, bool)>,
}

/// A message between sessions, which can arrive in parts.
#[derive(Default)]
pub(super) struct Message {
    sender: Option<String>,
    /// What came before it was clear where it goes.
    held: String,
    /// Where it is in the transcript.
    at: Option<usize>,
}

/// When the user was last warned that stopping also ends subagents.
pub(super) struct StopWarning {
    /// Those it was about.
    about: Vec<usize>,
    since: Instant,
    /// A held key comes again and again, which agrees to nothing.
    pressed: Instant,
}

/// Which `App` a session is.
enum Place {
    Root,
    Child(usize),
    Nowhere,
}

impl App {
    fn place(&self, session: &str) -> Place {
        let root = self.session.as_deref().or(self.resumed.as_deref());
        if root == Some(session) {
            return Place::Root;
        }
        match self.children.iter().position(|c| c.child.as_ref().is_some_and(|c| c.id == session)) {
            Some(at) => Place::Child(at),
            // The agent's own first updates can overtake its session id.
            None if root.is_none() => Place::Root,
            None => Place::Nowhere,
        }
    }

    /// Hand an event to the session it names. Gives it back if that is this agent's own.
    pub(super) fn route(&mut self, session: &str, event: FromAgent) -> Option<FromAgent> {
        match self.place(session) {
            Place::Root => return Some(event),
            Place::Child(at) => self.child_event(at, event),
            Place::Nowhere => {
                self.stray(session);
                match event {
                    FromAgent::Permission(_, reply) => reply(None),
                    FromAgent::Question { reply, .. } => reply(None),
                    _ => {}
                }
            }
        }
        None
    }

    fn stray(&mut self, session: &str) {
        self.strays = self.strays.saturating_add(1);
        if self.strays > STRAYS {
            return;
        }
        let id = cut(&one_line(&session.chars().take(200).collect::<String>()), NAME);
        let last = if self.strays == STRAYS { ". More of these won't be shown" } else { "" };
        self.transcript.push(Item::Error(format!("Ignored something for a session booth doesn't know: {id}{last}")));
    }

    fn child_event(&mut self, at: usize, event: FromAgent) {
        let event = match event {
            FromAgent::Update(update) => match self.shared(Some(at), *update) {
                Some(update) => FromAgent::Update(Box::new(update)),
                None => return,
            },
            event => event,
        };
        let (of, focused, clock) = (self.name().to_owned(), self.focused, self.live_clock());
        let app = &mut self.children[at];
        app.focused = focused;
        if let Some(child) = &mut app.child {
            child.of = of;
        }
        app.clock = clock;
        app.agent_event(event);
        self.notify.append(&mut app.notify);
        self.refresh(at);
    }

    /// Take an update that is about more than the session it came for: `from`, or the
    /// agent's own. Gives back any other.
    pub(super) fn shared(&mut self, from: Option<usize>, update: SessionUpdate) -> Option<SessionUpdate> {
        match update {
            SessionUpdate::SubagentUpdate(u) => self.subagent(from, u),
            SessionUpdate::SessionMessage(m) => {
                let sender = m.sender_session_id.value().map(ToString::to_string);
                let text = match &m.content {
                    MaybeUndefined::Undefined => None,
                    MaybeUndefined::Null => Some(String::new()),
                    MaybeUndefined::Value(blocks) => Some(joined(blocks)),
                };
                self.session_message(from, m.message_id.to_string(), sender, text, false);
            }
            SessionUpdate::SessionMessageChunk(c) => {
                self.session_message(from, c.message_id.to_string(), None, Some(block_text(&c.content)), true);
            }
            other => return Some(other),
        }
        None
    }

    /// The agent itself, or one of its subagents.
    fn view(&mut self, at: Option<usize>) -> &mut App {
        match at {
            Some(at) => &mut self.children[at],
            None => self,
        }
    }

    fn subagent(&mut self, from: Option<usize>, u: SubagentUpdate) {
        let id = u.session_id.to_string();
        let known = self.children.iter().position(|c| c.child.as_ref().is_some_and(|c| c.id == id));
        let at = match known {
            // No session speaks for the subagent of another.
            Some(at) if self.children[at].child.as_ref().is_some_and(|c| c.parent == from) => at,
            None if self.session.as_ref().or(self.resumed.as_ref()) != Some(&id) => self.new_child(from, id),
            _ => return self.stray(&id),
        };
        let (own_turn, resting) = (self.own_turn, self.state == State::Idle);
        let app = &mut self.children[at];
        let Some(child) = &mut app.child else { return };
        let patch = |field: &mut String, new: &MaybeUndefined<String>| match new {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => field.clear(),
            MaybeUndefined::Value(new) => *field = cut(&one_line(new), NAME),
        };
        patch(&mut child.title, &u.title);
        patch(&mut child.role, &u.description);
        if !u.capabilities.is_undefined() {
            child.can_cancel = u.capabilities.value().is_some_and(|c| c.cancel.is_some());
        }
        let label = [&child.title, &child.role].into_iter().find(|t| !t.is_empty());
        let label = label.map_or_else(|| "subagent".to_owned(), String::clone);
        if app.agent != label {
            app.agent.clone_from(&label);
            app.title.clone_from(&label);
        }
        if let Some(cwd) = u.cwd.value() {
            app.cwd.clone_from(cwd);
        }
        let worked = app.state == State::Working;
        match u.state.value() {
            Some(StateUpdate::Running(_) | StateUpdate::RequiresAction(_)) if !worked => {
                (app.state, app.since) = (State::Working, Instant::now());
                child.result = None;
            }
            None | Some(StateUpdate::Running(_) | StateUpdate::RequiresAction(_)) => {}
            Some(StateUpdate::Idle(idle)) => {
                app.state = State::Idle;
                child.end = match &idle.stop_reason {
                    None => CardState::Idle,
                    Some(IdleStopReason::EndTurn) => CardState::Done,
                    Some(_) => CardState::Failed,
                };
                let (parent, done, told) = (child.parent, child.end == CardState::Done, child.result.is_some());
                // Whatever it still asked has been withdrawn.
                app.cancel_panels();
                app.park_draft();
                let said = app.transcript.last_message().filter(|_| worked && done && !told);
                let failed = match &idle.stop_reason {
                    Some(IdleStopReason::Error(e)) if worked => {
                        Some(e.error.as_ref().map_or_else(|| "it didn't say why".into(), |e| clean(&e.message)))
                    }
                    _ => None,
                };
                if let Some(why) = failed {
                    app.transcript.push(Item::Error(why.clone()));
                    self.view(parent).transcript.push(Item::Error(format!("{label} failed: {why}")));
                } else if let Some(text) = said {
                    self.result(at, text, true);
                }
                let stopped = matches!(idle.stop_reason, Some(IdleStopReason::Cancelled));
                if worked && resting && own_turn && !stopped && self.running() == 0 {
                    self.alert("finished");
                }
            }
            // The agent can't tell any more, so nothing waits for it.
            Some(_) => (app.state, child.end) = (State::Idle, CardState::Idle),
        }
        self.refresh(at);
    }

    /// Kept until the agent closes, so a place in the list always means the same subagent.
    fn new_child(&mut self, parent: Option<usize>, id: String) -> usize {
        let clock = self.live_clock();
        let line = self.view(parent).transcript.add_subagent(String::new(), CardState::Idle, clock);
        let clipboard = self.clipboard.clone();
        let copy = Box::new(move |text: &str| clipboard(text));
        let mut app = App::new(String::new(), self.cwd.clone(), None, self.commands.clone(), copy);
        app.state = State::Idle;
        app.child = Some(Child {
            id,
            parent,
            line,
            title: String::new(),
            role: String::new(),
            of: self.name().to_owned(),
            can_cancel: false,
            end: CardState::Idle,
            result: None,
        });
        self.children.push(app);
        self.children.len() - 1
    }

    /// Show what a subagent came back with where it was started.
    fn result(&mut self, at: usize, text: String, copied: bool) -> Option<usize> {
        let label = self.children[at].agent.clone();
        let child = self.children[at].child.as_ref()?;
        let (parent, before) = (child.parent, child.result);
        let item = Item::Message { head: format!("Result from {label}"), text };
        let transcript = &mut self.view(parent).transcript;
        let entry = match before {
            Some((entry, true)) => {
                transcript.replace(entry, item);
                entry
            }
            _ => {
                transcript.push(item);
                transcript.len() - 1
            }
        };
        self.children[at].child.as_mut()?.result = Some((entry, copied));
        Some(entry)
    }

    /// A message that `from`, or the agent itself, sent or got. Never the user's words.
    fn session_message(
        &mut self,
        from: Option<usize>,
        id: String,
        sender: Option<String>,
        text: Option<String>,
        more: bool,
    ) {
        let app = self.view(from);
        let message = app.messages.entry(id.clone()).or_default();
        if sender.is_some() {
            message.sender = sender;
        }
        if let Some(text) = text {
            if let Some(at) = message.at {
                return app.transcript.set_message(at, &text, more);
            }
            if !more {
                message.held.clear();
            }
            message.held.push_str(&text);
        }
        if message.held.trim().is_empty() {
            return;
        }
        let sender = message.sender.clone();
        let place = sender.as_deref().map(|s| self.place(s));
        let head = match (place, from) {
            (Some(Place::Child(at)), _) if self.children[at].child.as_ref().is_some_and(|c| c.parent == from) => {
                let text = std::mem::take(&mut self.held(from, &id).held);
                let entry = self.result(at, text, false);
                self.held(from, &id).at = entry;
                return;
            }
            (Some(Place::Child(at)), Some(from)) if at == from => "Reported back",
            (_, Some(_)) => "Told to do",
            // What it told a subagent is in that one's conversation.
            (Some(Place::Root), None) => return self.held(from, &id).held.clear(),
            (Some(_), None) => {
                self.held(from, &id).held.clear();
                return self.stray(&sender.unwrap_or_default());
            }
            (None, None) => return,
        };
        let text = std::mem::take(&mut self.held(from, &id).held);
        let transcript = &mut self.view(from).transcript;
        transcript.push(Item::Message { head: head.into(), text });
        let at = transcript.len() - 1;
        self.held(from, &id).at = Some(at);
    }

    fn held(&mut self, from: Option<usize>, id: &str) -> &mut Message {
        self.view(from).messages.entry(id.to_owned()).or_default()
    }

    /// Bring a subagent's place in its live line up to date.
    pub fn refresh(&mut self, at: usize) {
        let Some(app) = self.children.get(at) else { return };
        let Some(child) = &app.child else { return };
        let (parent, line, name, state) = (child.parent, child.line, app.agent.clone(), app.card_state());
        self.view(parent).transcript.set_subagent(line, &name, state);
    }

    /// The agent has stopped, and its subagents with it.
    pub(super) fn children_gone(&mut self) {
        for at in 0..self.children.len() {
            let app = &mut self.children[at];
            if app.state == State::Working {
                app.state = State::Idle;
                app.child.iter_mut().for_each(|c| c.end = CardState::Failed);
            }
            app.child.iter_mut().for_each(|c| c.can_cancel = false);
            self.refresh(at);
        }
    }

    /// How many subagents work now.
    pub(super) fn running(&self) -> usize {
        self.children.iter().filter(|c| c.state == State::Working).count()
    }

    /// The subagents that need the user, and where they are in the list.
    pub fn waiting_children(&self) -> impl Iterator<Item = (usize, &App)> {
        self.children.iter().enumerate().filter(|(_, c)| c.needs_you())
    }

    /// Whether a live line, as (who shows it, its entry), stands for this subagent.
    pub fn started_in(&self, (by, entry): (Option<usize>, usize)) -> bool {
        self.child.as_ref().is_some_and(|c| c.parent == by && c.line.0 == entry)
    }

    /// What to call this one where others are named too.
    pub fn who(&self) -> String {
        match &self.child {
            Some(child) => format!("{} (subagent of {})", self.agent, child.of),
            None => self.name().to_owned(),
        }
    }

    /// Whether to stop now. If that can end the work of subagents, the user is told first
    /// and must ask again.
    ///
    /// Stopping `claude-agent-acp` ends those the turn waits for and spares those in the
    /// background. It doesn't say which are which, and other agents may stop them all.
    pub(super) fn may_stop(&mut self) -> bool {
        let about: Vec<usize> = match &self.child {
            Some(_) => Vec::new(),
            None if self.state == State::Idle => {
                (0..self.children.len()).filter(|i| self.children[*i].can_be_stopped()).collect()
            }
            None => (0..self.children.len()).filter(|i| self.children[*i].state == State::Working).collect(),
        };
        let warning = match (&self.child, about.len()) {
            (Some(_), _) => "This drops the subagent's work. Again within 5 seconds to stop it".to_owned(),
            (None, 0) => return true,
            (None, 1) if self.state == State::Idle => {
                "This drops the subagent's work. Again within 5 seconds to stop it".into()
            }
            (None, n) if self.state == State::Idle => {
                format!("This drops the work of {n} subagents. Again within 5 seconds to stop them")
            }
            (None, 1) => "Stopping can end its subagent too. Again within 5 seconds to stop".into(),
            (None, n) => format!("Stopping can end its {n} subagents too. Again within 5 seconds to stop"),
        };
        let now = Instant::now();
        let before = self.stop_warning.take().filter(|w| w.since.elapsed() < CONFIRM);
        let before = before.filter(|w| about.iter().all(|a| w.about.contains(a)));
        if before.as_ref().is_some_and(|w| w.pressed.elapsed() >= SETTLE) {
            return true;
        }
        let since = before.map_or(now, |w| w.since);
        self.stop_warning = Some(StopWarning { about, since, pressed: now });
        self.say(&warning);
        false
    }

    /// Stop only this subagent.
    pub(super) fn stop_child(&mut self) {
        let Some(child) = &self.child else { return };
        if !child.can_cancel {
            return self.say("This subagent can't be stopped by itself");
        }
        let id = child.id.clone();
        if self.may_stop() {
            self.send(ToAgent::CancelChild(id));
            self.cancel_panels();
            self.park_draft();
            self.say("Stopping...");
        }
    }

    /// Whether this is a subagent at work that can be stopped by itself.
    pub(super) fn can_be_stopped(&self) -> bool {
        self.state == State::Working && self.child.as_ref().is_some_and(|c| c.can_cancel)
    }

    /// Stop the subagents that go on after their agent's turn.
    pub(super) fn stop_children(&mut self) {
        if !self.children.iter().any(App::can_be_stopped) {
            return self.say("The subagents still working can't be stopped from here");
        }
        if !self.may_stop() {
            return;
        }
        let mut ids = Vec::new();
        for app in self.children.iter_mut().filter(|app| app.can_be_stopped()) {
            app.cancel_panels();
            app.park_draft();
            ids.extend(app.child.as_ref().map(|c| c.id.clone()));
        }
        ids.into_iter().for_each(|id| self.send(ToAgent::CancelChild(id)));
        self.say("Stopping...");
    }

    /// Whether what is typed goes nowhere, as nobody prompts a subagent.
    pub(super) fn read_only(&self) -> bool {
        let typing = self.searching.is_some() || self.panels.front().is_some_and(|p| p.takes_text());
        self.child.is_some() && !typing
    }

    pub(super) fn say_read_only(&mut self) {
        self.say(READ_ONLY);
    }
}

fn joined(blocks: &[ContentBlock]) -> String {
    blocks.iter().map(block_text).collect::<Vec<_>>().join("\n")
}
