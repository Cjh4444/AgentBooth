//! Application state, input handling and drawing.

use std::{
    collections::{HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{
    ContentBlock, PermissionOptionKind, RequestPermissionRequest, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigSelectOptions, SessionUpdate, StopReason,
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
use unicode_width::UnicodeWidthStr;

use crate::{
    agent::{FromAgent, Steered, ToAgent},
    attach::{Attach, Found},
    bus::{self, Bus, News},
    cache::Cache,
    composer::Composer,
    config,
    grid::{Card, CardState},
    history::{Session, valid_id},
    launch::{self, Launch},
    mcp,
    models::{self, Model},
    panel::{Outcome, Panel},
    picker::{self, Picker},
    review::{Origin, Review, Verdict},
    rooms::{self, Rooms},
    run,
    status::{Quota, Status, compact, context_level, labelled},
    text::{Action, Row, Spans, clean, dim, lines, one_line, plain},
    thumb::strip,
    transcript::{Clock, Item, Point, Transcript},
};

type CopyText = dyn Fn(&str) -> io::Result<()>;
pub type Clipboard = Box<CopyText>;
/// Choices as (label, value).
type Choices = Vec<(String, String)>;
type PanelRows = Vec<(Row, Option<Target>)>;

mod children;
mod handoff;
mod steer;
pub mod switch;

const WHEEL: usize = 3;
const COMPLETIONS: usize = 8;
/// Columns kept free for "working 100s · esc to stop".
const STATE_ROOM: usize = 26;
/// How long doing it again counts as agreeing to lose what isn't finished.
pub const CONFIRM: Duration = Duration::from_secs(5);

#[derive(Clone)]
enum Target {
    Row(Action),
    Option(usize),
    Completion(usize),
    Review(char),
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
    /// Mode that asks for permission before changes, from config.toml.
    pub ask_mode: Option<String>,
    commands: UnboundedSender<ToAgent>,
    clipboard: Rc<CopyText>,
    /// The date and time messages and actions are stamped with. Tests fix it.
    pub clock: Clock,
    /// Its subagents, in the order they were announced. They go when it does.
    pub children: Vec<App>,
    /// Set if this is a subagent.
    child: Option<children::Child>,
    /// Messages between this session and others, by id.
    messages: HashMap<String, children::Message>,
    /// How much came for sessions nobody announced.
    strays: usize,
    stop_warning: Option<children::StopWarning>,
    /// The entry whose subagents the user asked to see.
    pub open_children: Option<usize>,
    transcript: Transcript,
    composer: Composer,
    panels: VecDeque<Box<Panel>>,
    queue: VecDeque<String>,
    steering: steer::Steering,
    /// `None` when the message store can't be used; chat works without it.
    bus: Option<Bus>,
    news: News,
    /// Whether the user, rather than another agent, started this turn.
    own_turn: bool,
    /// How many prompts and messages the agent got here, from the user or for its mail.
    prompts: usize,
    /// Config's pointer for a new session, sent once with its first prompt.
    pub context: Option<String>,
    handoff: Option<handoff::Handoff>,
    /// The working subagents a handoff would leave out, as the user was last warned, and when.
    handoff_warned: Option<(Vec<usize>, Instant)>,
    /// Whether the user is in this window.
    pub focused: bool,
    /// Where the pointer is, to light up the button under it.
    pointer: Option<ratatui::layout::Position>,
    /// Desktop notifications for the main loop to show.
    pub notify: Vec<String>,
    /// The unsent prompt, set aside while a question uses the editor.
    draft: Option<String>,
    /// The last `:find`, and the draft a search has set aside while it is open.
    find: String,
    searching: Option<String>,
    review: Option<Review>,
    reviewing: bool,
    /// Plan file the agent asked for feedback on during this turn.
    plan_file: Option<PathBuf>,
    /// Text for the main loop to open in an editor.
    pub edit: Option<String>,
    /// Whether that text is the prompt rather than the review.
    edit_prompt: bool,
    pub attach: Attach,
    /// The index of past sessions and the home folder it covers, if they can be searched.
    pub history: Option<(PathBuf, PathBuf)>,
    pub picker: Option<Picker>,
    /// The messages between agents, over everything else while open.
    rooms: Option<Rooms>,
    /// A session for the main loop to open in place of this one.
    pub switch: Option<Session>,
    /// What went on here when the user chose it, as `work` says.
    switch_work: Option<(usize, Vec<String>)>,
    /// The session the user must choose again, and since when.
    switch_armed: Option<(Session, Instant)>,
    /// The agents the user can start, for completions and help.
    pub kinds: Vec<String>,
    /// The models found so far, of every agent the user can start.
    pub models: Vec<Model>,
    /// The agent the main loop should start beside this one.
    pub new: Option<Launch>,
    /// The model the main loop should start another agent for, to go on with this conversation.
    pub move_to: Option<Model>,
    /// Where this conversation came from, until the agent has it.
    moved: Option<switch::Moved>,
    /// Whether the main loop should close this agent.
    pub close: bool,
    /// Whether the main loop should start booth again in this window.
    pub reload: bool,
    /// The session this was started with. `session` is set once the agent has it open.
    pub resumed: Option<String>,
    /// The model this was started with, if not the agent's default.
    pub started_on: Option<String>,
    /// Which agents behind this one need the user.
    pub waiting: Option<String>,
    /// Whether the user asked to see all the window's agents.
    pub open_grid: bool,
    /// Something to say once the agent is ready, below what it replays.
    pub greeting: Option<String>,
    options: Vec<SessionConfigOption>,
    slash: Vec<(String, String)>,
    completion: usize,
    state: State,
    since: Instant,
    pub session: Option<String>,
    pub title: String,
    usage: Option<(u64, u64)>,
    pub status: Status,
    pub quota: Option<Quota>,
    cache: Cache,
    toast: Option<(String, Instant)>,
    quit_armed: Option<Instant>,
    /// Whether the main loop should close the window.
    pub quit: bool,
    /// First visible row, or `None` to follow the newest output.
    top: Option<usize>,
    selection: Option<Selection>,
    view: Rect,
    rows: usize,
    targets: Vec<(Rect, Target)>,
    /// The source line drawn on each row of the review.
    review_lines: Vec<Option<usize>>,
}

pub fn pbcopy(text: &str) -> io::Result<()> {
    let mut pbcopy = Command::new("pbcopy");
    pbcopy.env("LC_CTYPE", "UTF-8");
    // The window waits for this, but never long.
    run::output(pbcopy, text, Duration::from_secs(1)).map(drop)
}

/// Check in with the other windows, once for all the agents in this one. Called about twice a second.
pub fn tick(apps: &mut [&mut App]) {
    let mut agents = Vec::new();
    for app in apps.iter_mut() {
        if let (Some((_, home)), Some(session)) = (&app.history, &app.session) {
            app.cache.poll(home, session);
        }
        let attention = app.attention().or_else(|| app.waiting_children().find_map(|(_, c)| c.attention()));
        let state = match app.state {
            State::Idle if app.running() > 0 => "working",
            State::Starting => "starting",
            State::Idle => "idle",
            State::Working => "working",
            State::Gone => "stopped",
        };
        agents.extend(app.bus.as_mut().map(|bus| (bus, state, attention)));
    }
    // The store may be busy for a moment; the next tick tries again.
    let Ok(news) = bus::poll(&mut agents) else { return };
    for (app, news) in apps.iter_mut().filter(|app| app.bus.is_some()).zip(news) {
        app.learn(news);
    }
}

/// Do something that blocks the window, such as an editor, without its agents looking closed to the others.
pub fn while_away<'a, T>(apps: impl Iterator<Item = &'a mut App>, work: impl FnOnce() -> T) -> T {
    let buses: Vec<&Bus> = apps.filter_map(|app| app.bus.as_ref()).collect();
    let _open = bus::keep_open(&buses);
    work()
}

impl App {
    pub fn new(
        agent: String,
        cwd: PathBuf,
        wanted_mode: Option<String>,
        commands: UnboundedSender<ToAgent>,
        clipboard: Clipboard,
    ) -> Self {
        Self {
            title: agent.clone(),
            agent,
            cwd,
            branch: String::new(),
            wanted_mode,
            ask_mode: None,
            commands,
            clipboard: clipboard.into(),
            clock: crate::status::local_now,
            children: Vec::new(),
            child: None,
            messages: HashMap::new(),
            strays: 0,
            stop_warning: None,
            open_children: None,
            transcript: Transcript::default(),
            composer: Composer::default(),
            panels: VecDeque::new(),
            queue: VecDeque::new(),
            steering: steer::Steering::default(),
            bus: None,
            news: News::default(),
            own_turn: true,
            prompts: 0,
            context: None,
            handoff: None,
            handoff_warned: None,
            focused: true,
            pointer: None,
            notify: Vec::new(),
            draft: None,
            find: String::new(),
            searching: None,
            review: None,
            reviewing: false,
            plan_file: None,
            edit: None,
            edit_prompt: false,
            attach: Attach::default(),
            history: None,
            picker: None,
            rooms: None,
            switch: None,
            switch_work: None,
            switch_armed: None,
            kinds: Vec::new(),
            models: Vec::new(),
            new: None,
            move_to: None,
            moved: None,
            close: false,
            reload: false,
            resumed: None,
            started_on: None,
            waiting: None,
            open_grid: false,
            greeting: None,
            options: Vec::new(),
            slash: Vec::new(),
            completion: 0,
            state: State::Starting,
            since: Instant::now(),
            session: None,
            usage: None,
            status: Status::default(),
            quota: None,
            cache: Cache::default(),
            toast: None,
            quit_armed: None,
            quit: false,
            top: None,
            selection: None,
            view: Rect::default(),
            rows: 0,
            targets: Vec::new(),
            review_lines: Vec::new(),
        }
    }

    pub fn use_bus(&mut self, bus: Result<Bus, String>) {
        match bus {
            Ok(bus) => self.bus = Some(bus),
            Err(e) => self.transcript.push(Item::Notice(format!("Messages between agents are off: {e}."))),
        }
    }

    fn card_state(&self) -> CardState {
        match self.state {
            _ if self.needs_you() || self.waiting_children().next().is_some() => CardState::NeedsYou,
            State::Starting | State::Working => CardState::Working,
            // Its turn can end before its subagents do.
            State::Idle if self.running() > 0 => CardState::Working,
            State::Idle => self.child.as_ref().map_or(CardState::Idle, |c| c.end),
            State::Gone => CardState::Failed,
        }
    }

    /// This agent's card in the grid.
    pub fn card(&self, id: usize, current: bool) -> Card {
        let state = self.card_state();
        let line = if state == CardState::NeedsYou {
            let child = || self.waiting_children().find_map(|(_, c)| c.attention());
            one_line(&self.attention().or_else(child).unwrap_or_default())
        } else {
            // From the end, as this runs for every card on each draw.
            let said = self.transcript.items().rev().find_map(|i| if let Item::Agent(t) = i { Some(t) } else { None });
            let lines = said.iter().flat_map(|t| t.lines().rev());
            let lines = lines.filter(|l| !l.trim().is_empty() && !l.starts_with("```"));
            // More than any card can show.
            let mut end: Vec<_> = lines.take(3).map(|l| one_line(&l.chars().take(900).collect::<String>())).collect();
            end.reverse();
            end.join("\n")
        };
        let title = if self.title == self.agent || self.title == self.name() {
            self.name().to_owned()
        } else {
            format!("{}: {}", self.name(), self.title)
        };
        Card {
            id,
            title: one_line(&title),
            kind: match &self.child {
                Some(c) if c.role.is_empty() || c.role == self.agent => "subagent".into(),
                Some(c) => c.role.clone(),
                None => one_line(&self.agent),
            },
            state,
            about: None,
            line,
            since: (state == CardState::Working && self.state != State::Idle).then(|| self.since.elapsed()),
            unread: self.news.unread,
            children: self.children.len(),
            children_waiting: self.waiting_children().count(),
            current,
            unfinished: self.unfinished(),
        }
    }

    /// Start a command for the user to finish. Never over an unsent prompt.
    pub fn suggest(&mut self, text: &str) {
        // While a question uses the editor, the prompt is set aside.
        let prompt = self.draft.as_mut().unwrap_or(&mut self.composer.text);
        if !prompt.is_empty() {
            return self.say(&format!("Your prompt isn't sent yet, so {text}wasn't typed"));
        }
        match &mut self.draft {
            Some(draft) => draft.push_str(text),
            None => self.composer.set(text.into()),
        }
        self.completion = 0;
    }

    /// What other agents and alerts call this window.
    pub fn name(&self) -> &str {
        self.bus.as_ref().map_or(&self.agent, |b| &b.name)
    }

    pub fn window_title(&self) -> String {
        let mark = if self.needs_you() { "● " } else { "" };
        if self.title == self.name() {
            format!("{mark}{}", self.title)
        } else {
            format!("{mark}{}: {}", self.name(), self.title)
        }
    }

    /// What this agent needs from the user, for other windows to show.
    fn attention(&self) -> Option<String> {
        if !self.needs_you() {
            return None;
        }
        let what = self.panels.front().map_or("Review the plan", |p| p.title.as_str());
        Some(what.chars().take(80).collect())
    }

    /// Act on what the message store says, about twice a second.
    fn learn(&mut self, news: News) {
        let done = self.news.others.iter().find(|old| {
            old.working
                && news
                    .others
                    .iter()
                    .any(|n| n.name == old.name && n.folder == old.folder && !n.working && n.attention.is_none())
        });
        let done = done.map(|o| format!("{} ({}) finished", o.name, o.folder));
        self.news = news;
        if let Some(done) = done {
            self.say(&done);
        }
        self.ring();
        self.handoff_step();
    }

    /// Tell an idle agent it has mail. Only names go in the prompt; it reads the
    /// messages with a tool, so they never look like the user's own words.
    fn ring(&mut self) {
        let free = self.state == State::Idle && self.panels.is_empty() && self.queue.is_empty() && !self.needs_you();
        if !free || self.steering.sent.is_some() || self.news.ring.is_empty() {
            return;
        }
        let Some(bus) = &self.bus else { return };
        if bus.rung().is_err() {
            return;
        }
        let from = std::mem::take(&mut self.news.ring).join(", ");
        self.transcript.push(Item::Notice(format!("✉ message from {from}")));
        // Agents take this as the user's words, so told only to read, some ask before they answer.
        let wake = format!(
            "New booth message from {from}. You are {} in booth. Read it with the booth read_messages tool, and answer \
             with send_message if it needs an answer. You don't need to ask the user before replying.",
            bus.name
        );
        self.send(ToAgent::Prompt(vec![wake.into()]));
        self.state = State::Working;
        self.own_turn = false;
        self.since = Instant::now();
    }

    /// Tell the user something happened, if they're looking elsewhere.
    fn alert(&mut self, what: &str) {
        if !self.focused {
            self.notify.push(format!("{} {what}", self.who()));
        }
    }

    /// Stop taking part in the message store. The caller says when the session has closed.
    pub fn take_bus(&mut self) -> Option<Bus> {
        self.bus.take()
    }

    /// Go by the name of the agent this one takes the place of, if it would have had that name.
    pub fn replaces(&mut self, old: &Self) {
        if let (Some(bus), Some(old)) = (&mut self.bus, &old.bus) {
            // Otherwise it keeps the name it has.
            _ = bus.replace(old);
        }
    }

    /// Keep an unsent prompt out of the answer to a question, and bring it back after.
    fn park_draft(&mut self) {
        // Enter must never answer what has just been asked with the `:find` text.
        if !self.panels.is_empty() || self.needs_you() {
            self.end_find();
        }
        let asking = self.panels.front().is_some_and(|p| p.takes_text());
        if asking && self.draft.is_none() {
            self.draft = Some(self.composer.text.clone());
            self.composer.set(String::new());
        } else if !asking && let Some(draft) = self.draft.take() {
            self.composer.set(draft);
        }
    }

    /// Look up the branch without waiting for it. Needs `attach.events`.
    pub fn read_branch(&self) {
        let mut git = Command::new("git");
        // A repository's own settings may name a program for git to run here.
        git.args(["-c", "core.fsmonitor=false", "branch", "--show-current"]).current_dir(&self.cwd);
        self.attach.work(move || {
            Found::Branch(run::output(git, "", run::GIT).map_or_else(|_| String::new(), |b| one_line(&b)))
        });
    }

    /// Whether the screen changes with time alone.
    pub fn animated(&self) -> bool {
        self.state == State::Working
            || self.state == State::Starting
            || self.toast.is_some()
            || self.review.as_ref().is_some_and(Review::armed)
    }

    pub fn needs_you(&self) -> bool {
        self.panels.front().is_some_and(|p| !p.is_setting())
            || (self.reviewing && self.review.as_ref().is_some_and(|r| r.origin == Origin::File))
    }

    // ---- From the agent ----

    pub fn agent_event(&mut self, event: FromAgent) {
        let event = match event {
            FromAgent::In(session, event) => match self.route(&session, *event) {
                Some(event) => event,
                None => return,
            },
            event => event,
        };
        let needed = self.needs_you();
        self.handle(event);
        self.park_draft();
        self.steer();
        if self.needs_you() && !needed {
            self.alert("needs you");
        }
    }

    fn handle(&mut self, event: FromAgent) {
        self.moved_on(&event);
        match event {
            FromAgent::Ready { session, options } => {
                if let Some(e) = self.bus.as_ref().and_then(|b| b.ready(&session).err()) {
                    self.transcript.push(Item::Notice(format!("Messages between agents are off: {e}.")));
                    self.bus = None;
                }
                self.session = Some(session);
                self.cache.due = true;
                if let Some(quota) = &mut self.quota {
                    quota.due = true;
                }
                if let Some(text) = self.greeting.take() {
                    self.transcript.push(Item::Notice(text));
                }
                self.options = options;
                self.sync_quota_model();
                if let Some(text) = self.no_models() {
                    self.transcript.push(Item::Notice(text));
                }
                self.state = State::Idle;
                self.use_wanted_mode();
                self.send_context();
                self.send_next();
            }
            FromAgent::Images(ok) => self.attach.images_ok = Some(ok),
            FromAgent::Steers(ok) => self.steering.ok = ok,
            FromAgent::Steered(answer) => self.steered(answer),
            FromAgent::Found(found) => self.found(found),
            // `agent_event` has opened it, and nothing is for two sessions.
            FromAgent::In(..) => {}
            FromAgent::Update(update) => self.update(*update),
            FromAgent::Permission(mut request, reply) => {
                if let Some(once) = self.own_tool(&request) {
                    return reply(Some(once));
                }
                if self.child.is_some() {
                    // Comments on a plan go back as a prompt, which a subagent never gets.
                    request.tool_call.fields.kind = None;
                }
                // Each session has its own, so an id another one uses too finds nothing here.
                let known = self.transcript.tool_call(&request.tool_call.tool_call_id.to_string());
                let mut panel = Panel::permission(*request, known, reply);
                if self.child.is_some() {
                    panel.asked_by(&self.who());
                }
                self.panels.push_back(Box::new(panel));
                if self.panels.len() == 1 {
                    self.review_plan();
                }
            }
            FromAgent::Question { mut message, schema, reply } => {
                if self.child.is_some() {
                    message = format!("{} asks: {message}", self.who());
                }
                self.panels.extend(Panel::question(message, &schema, reply).map(Box::new));
            }
            // The end of the agent ended the turn too, and nothing more can go to it.
            FromAgent::Turn(result) if self.state == State::Gone => {
                result.err().into_iter().for_each(|e| self.transcript.push(Item::Error(e)));
            }
            FromAgent::Turn(result) => {
                self.state = State::Idle;
                self.steering.closed = false;
                self.cache.due = true;
                if let Some(quota) = &mut self.quota {
                    quota.due = true;
                }
                self.read_branch();
                // With subagents still at work, the last of them says so.
                if self.own_turn && !matches!(result, Ok(StopReason::Cancelled)) && self.running() == 0 {
                    self.alert("finished");
                }
                self.handoff_turn(&result);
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
                self.review_plan_file();
                self.send_next();
            }
            FromAgent::Reported(response) => self.status.reported.take_response(&response),
            FromAgent::Options(options) => {
                // The next reply says which model it is now.
                self.status.reported.model = None;
                self.options = options;
                self.sync_quota_model();
            }
            FromAgent::Failed(message) => self.transcript.push(Item::Error(message)),
            FromAgent::Exited(reason) => {
                self.cancel_panels();
                self.children_gone();
                self.state = State::Gone;
                self.steered(Steered::Unsure("it stopped".into()));
                self.handoff_gone();
                let reason = reason.map(|r| format!(" {r}")).unwrap_or_default();
                let resume = self.resume_command().map(|c| format!("\nTo pick up again: {c}")).unwrap_or_default();
                self.transcript.push(Item::Error(format!("{} stopped.{reason}{resume}", self.agent)));
            }
        }
    }

    fn update(&mut self, update: SessionUpdate) {
        let Some(update) = self.shared(None, update) else { return };
        if self.state == State::Working {
            let raw = match &update {
                SessionUpdate::ToolCall(c) => c.raw_input.as_ref(),
                SessionUpdate::ToolCallUpdate(u) => u.fields.raw_input.as_ref(),
                _ => None,
            };
            // How agy marks a plan it wants reviewed.
            if let Some(raw) = raw.filter(|r| r["ArtifactMetadata"]["RequestFeedback"] == true) {
                self.plan_file =
                    raw["Path"].as_str().or(raw["TargetFile"].as_str()).map(PathBuf::from).or(self.plan_file.take());
            }
        }
        match update {
            SessionUpdate::AvailableCommandsUpdate(u) => {
                self.slash = u
                    .available_commands
                    .iter()
                    .map(|c| (format!("/{}", one_line(&c.name)), one_line(&c.description)))
                    .collect();
            }
            SessionUpdate::ConfigOptionUpdate(u) => {
                self.options = u.config_options;
                self.sync_quota_model();
            }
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
            SessionUpdate::UsageUpdate(u) => {
                self.usage = Some((u.used, u.size));
                self.cache.due |= self.state != State::Working;
                self.status.reported.take_update(&u);
            }
            other => {
                let call = match &other {
                    SessionUpdate::ToolCall(c) => Some(c.tool_call_id.to_string()),
                    SessionUpdate::ToolCallUpdate(u) => Some(u.tool_call_id.to_string()),
                    _ => None,
                };
                self.transcript.apply(other, self.state == State::Starting, self.live_clock());
                if let Some(id) = call
                    && let Some(known) = self.transcript.tool_call(&id)
                {
                    self.panels.iter_mut().for_each(|p| p.learn(&id, known));
                }
            }
        }
    }

    /// How to allow a request once, if it's for booth's own messaging tools. The
    /// user already chose to let messages flow; the thread limit is the brake.
    fn own_tool(&self, r: &RequestPermissionRequest) -> Option<String> {
        self.bus.as_ref()?;
        let call = &r.tool_call.fields;
        let name = call.name.as_deref().or_else(|| self.transcript.tool_name(&r.tool_call.tool_call_id.to_string()));
        let own = mcp::is_own_tool(name, call.title.as_deref().unwrap_or(""), call.raw_input.as_ref());
        let once = r.options.iter().find(|o| own && o.kind == PermissionOptionKind::AllowOnce)?;
        Some(once.option_id.to_string())
    }

    /// Open the plan the front panel asks about, keeping any comments already made on it.
    fn review_plan(&mut self) {
        if let Some(plan) = self.panels.front().and_then(|p| p.plan.clone()) {
            self.open_review(Origin::Approval, "your plan".into(), plan);
        }
    }

    fn review_plan_file(&mut self) {
        let (Some(path), Some(session)) = (self.plan_file.take(), &self.session) else { return };
        let text =
            config::home().and_then(|h| read_inside(&h.join(".gemini/antigravity-cli/brain").join(session), &path));
        match text {
            Ok(text) => self.open_review(Origin::File, "your plan".into(), text),
            Err(e) => self.transcript.push(Item::Notice(format!("Couldn't open the plan for review: {e}"))),
        }
    }

    fn open_review(&mut self, origin: Origin, name: String, source: String) {
        if !self.review.as_ref().is_some_and(|r| r.origin == origin && r.is_about(&source)) {
            self.review = Some(Review::new(origin, name, source));
        }
        // One opened before is only now seen again.
        self.review.iter_mut().for_each(Review::unsettle);
        self.reviewing = true;
        self.selection = None;
        self.composer.let_go();
    }

    /// `:review`, for a file, unfinished comments or the newest message.
    fn review_command(&mut self, path: &str) {
        if !path.is_empty() {
            let path = match (path.strip_prefix("~/"), config::home()) {
                (Some(rest), Ok(home)) => home.join(rest),
                _ => self.cwd.join(path),
            };
            match read_text(&path) {
                Ok(text) => self.open_review(Origin::Other, path.display().to_string(), text),
                Err(e) => self.say(&format!("Couldn't open that file: {e}")),
            }
        } else if self.review.as_ref().is_some_and(Review::unsent) {
            self.reviewing = true;
        } else if let Some(text) = self.transcript.last_message() {
            self.open_review(Origin::Other, "your last message".into(), text);
        } else {
            self.say("Nothing to review yet");
        }
    }

    fn verdict(&mut self, verdict: Verdict) {
        let approval = self.review.as_ref().is_some_and(|r| r.origin == Origin::Approval);
        let waiting = self.panels.front().is_some_and(|p| p.plan.is_some());
        match verdict {
            Verdict::Open => {}
            Verdict::Close => self.reviewing = false,
            Verdict::Say(text) => self.say(&text),
            Verdict::Edit(text) => (self.edit, self.edit_prompt) = (Some(text), false),
            Verdict::Send(_) | Verdict::Approve if self.state == State::Gone => self.say("The agent has stopped"),
            Verdict::Send(text) => {
                if approval
                    && waiting
                    && let Some(panel) = self.panels.pop_front()
                {
                    panel.refuse();
                    self.close_steering();
                }
                self.answer_review(text);
            }
            // How to approve (which mode comes next) is the panel's question.
            Verdict::Approve if approval => {
                self.reviewing = false;
                if !waiting {
                    self.say("The agent is no longer waiting on this plan");
                }
            }
            Verdict::Approve => self.answer_review("I approve the plan. Go ahead.".into()),
        }
    }

    fn answer_review(&mut self, text: String) {
        self.close_review();
        if self.state == State::Idle && self.steering.sent.is_none() {
            self.prompt(text);
        } else {
            // The turn that runs, or was refused, ends first; then this goes ahead of other queued prompts.
            self.queue.push_front(text);
        }
    }

    fn close_review(&mut self) {
        self.review = None;
        self.reviewing = false;
    }

    pub fn edited(&mut self, result: Result<String, String>) {
        // The editor hid it.
        if let Some(panel) = self.panels.front_mut() {
            panel.unsettle();
        }
        self.review.iter_mut().for_each(Review::unsettle);
        let prompt = std::mem::take(&mut self.edit_prompt);
        match (result, &mut self.review) {
            (Ok(text), _) if prompt => {
                let text = clean_paste(&text).trim_end().to_owned();
                // A question may have come up while the key was being handled.
                match &mut self.draft {
                    Some(draft) => *draft = text,
                    None => self.composer.set(text),
                }
            }
            (Ok(text), Some(review)) => review.edited(&text),
            (Err(e), _) => self.say(&format!("Couldn't edit: {e}")),
            _ => {}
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

    fn send(&mut self, command: ToAgent) {
        // The channel is the agent's, so anything else would reach that instead of the subagent.
        if self.child.is_some() && !matches!(command, ToAgent::CancelChild(_)) {
            return;
        }
        self.prompts += usize::from(matches!(command, ToAgent::Prompt(_) | ToAgent::Steer(_)));
        // A closed channel means the agent is gone, which Exited reports.
        _ = self.commands.send(command);
    }

    fn send_next(&mut self) {
        if self.steering.sent.is_none()
            && let Some(text) = self.queue.pop_front()
        {
            self.prompt(text);
        }
    }

    fn prompt(&mut self, text: String) {
        let blocks = self.attach.blocks(&self.cwd, &text);
        self.start_turn(text, blocks);
    }

    fn start_turn(&mut self, text: String, blocks: Vec<ContentBlock>) {
        if let Some(bus) = &self.bus {
            _ = bus.user_spoke();
        }
        self.own_turn = true;
        self.send(ToAgent::Prompt(blocks));
        self.show_prompt(text);
        self.state = State::Working;
        self.since = Instant::now();
    }

    /// The clock, which tells nothing while an old session loads: that isn't when it was said.
    fn live_clock(&self) -> Clock {
        if self.state == State::Starting { || None } else { self.clock }
    }

    fn show_prompt(&mut self, text: String) {
        let previews = self.attach.previews(&text);
        self.transcript.push(Item::User(text));
        if !previews.is_empty() {
            self.transcript.push(Item::Images(previews));
        }
        if let Some(now) = (self.clock)() {
            self.transcript.push_time(now);
        }
        self.top = None;
    }

    /// `:resume` and `:search`.
    fn find_session(&mut self, words: &str) {
        match &self.history {
            Some((store, home)) => {
                self.picker = Some(Picker::open(store.clone(), home.clone(), self.cwd.clone(), &self.agent, words));
            }
            None => self.say("Past sessions can't be searched here"),
        }
    }

    fn picked(&mut self, outcome: picker::Outcome) {
        match outcome {
            picker::Outcome::Open => {}
            picker::Outcome::Close => self.picker = None,
            picker::Outcome::Resume(s) if s.agent == self.agent && self.session.as_ref() == Some(&s.id) => {
                if let Some(picker) = &mut self.picker {
                    picker.say("You're in this session now");
                }
            }
            picker::Outcome::Resume(s) => {
                let armed = self.switch_armed.take().filter(|(_, since)| since.elapsed() < CONFIRM);
                let agreed = armed.is_some_and(|(a, _)| (a.agent, &a.id) == (s.agent.clone(), &s.id));
                match self.unfinished().filter(|_| !agreed) {
                    Some(what) => {
                        if let Some(picker) = &mut self.picker {
                            picker.say(&format!("{what}. Press enter again within 5 seconds to drop it"));
                        }
                        self.switch_armed = Some((s, Instant::now()));
                    }
                    None => (self.switch, self.switch_work) = (Some(s), Some(self.work())),
                }
            }
        }
    }

    /// How many prompts the agent got, and everything the user wrote that it didn't get.
    fn work(&self) -> (usize, Vec<String>) {
        let drafts = self.draft.iter().chain(&self.searching).chain([&self.composer.text]);
        let unsent = self.queue.iter().chain(drafts).filter(|t| !t.trim().is_empty()).cloned();
        (self.prompts, unsent.chain(self.review.iter().flat_map(Review::written)).collect())
    }

    /// Whether anything came up here since the user chose a session to take its place.
    pub fn has_new_work(&self) -> bool {
        let Some((prompts, unsent)) = &self.switch_work else { return false };
        let now = self.work();
        now.0 != *prompts || now.1.iter().any(|text| !unsent.contains(text))
    }

    /// Whether the user is writing something here, or reading it full screen.
    pub fn typing(&self) -> bool {
        self.covered() || self.searching.is_some() || !self.composer.text.is_empty()
    }

    /// What would be lost by closing this session now.
    pub fn unfinished(&self) -> Option<&'static str> {
        let mut drafts = self.draft.iter().chain(&self.searching).chain([&self.composer.text]);
        let draft = || drafts.any(|d| !d.trim().is_empty()).then_some("Your prompt isn't sent yet");
        self.busy().or_else(draft)
    }

    /// The same, but for the prompt being written.
    fn busy(&self) -> Option<&'static str> {
        if self.state == State::Working || self.handoff.is_some() {
            Some("The agent is still working")
        } else if self.running() > 0 {
            Some("Its subagents are still working")
        } else if !self.queue.is_empty() {
            Some("A queued prompt isn't sent yet")
        } else if self.steering.sent.is_some() || self.steering.unsure {
            Some("The agent may not have got your last message")
        } else if self.review.as_ref().is_some_and(Review::unsent) {
            Some("Your review isn't sent yet")
        } else {
            None
        }
    }

    fn reload_command(&mut self) {
        if self.state == State::Starting {
            self.say("The agent is still starting");
        } else {
            self.reload = true;
        }
    }

    /// Say why an agent couldn't be started or resumed, where the user asked for it.
    pub fn refused(&mut self, why: &str) {
        match &mut self.picker {
            Some(picker) => picker.say(why),
            None => self.transcript.push(Item::Error(clean(why))),
        }
    }

    /// Leave a line in the conversation.
    pub fn note(&mut self, text: &str) {
        self.transcript.push(Item::Notice(clean(text)));
    }

    /// This agent comes on screen. What the user pressed for the one before must not answer it.
    pub fn unsettle(&mut self) {
        self.panels.iter_mut().for_each(|p| p.unsettle());
        if let Some(review) = &mut self.review {
            review.unsettle();
        }
        // Where things were when this was last on screen.
        self.targets.clear();
        // The button release that follows a click on a card must not copy an old selection.
        (self.selection, self.pointer) = (None, None);
        self.composer.let_go();
    }

    /// Where this agent runs.
    pub fn folder(&self) -> &Path {
        &self.cwd
    }

    /// The agent and session this has open, or is opening.
    pub fn open_session(&self) -> Option<(&str, &str)> {
        Some((&self.agent, self.session.as_deref().or(self.resumed.as_deref())?))
    }

    pub fn reload_refused(&mut self, why: &str) {
        self.reload = false;
        self.transcript.push(Item::Error(format!("Couldn't reload, so nothing was closed. {}", clean(why))));
    }

    /// What starts this agent again where it is now. It has nothing to resume before
    /// the first prompt, so then only the name and a model asked for are kept.
    pub fn launch(&self) -> Launch {
        // Mail may have been all it got.
        let id = self.session.as_ref().filter(|_| self.prompts > 0).or(self.resumed.as_ref());
        let own = (self.agent.as_str(), id.map(String::as_str));
        let (agent, id) = self.before_move().map_or(own, |(agent, id)| (agent, Some(id)));
        let id = id.filter(|id| valid_id(id));
        // It may have changed since, or been refused.
        let now = || self.current_model().map(|(id, _)| id);
        let model = self.started_on.as_ref().filter(|_| id.is_none()).map(|asked| now().unwrap_or(asked.clone()));
        let model = model.filter(|id| models::valid_id(id));
        Launch {
            agent: agent.into(),
            resume: id.map(Into::into),
            name: self.bus.as_ref().filter(|_| id.is_none()).map(|b| b.name.clone()),
            model,
            folder: self.cwd.clone(),
        }
    }

    /// Wait for search results or messages, forever if neither is on screen.
    pub async fn search_results(&mut self) {
        match (&mut self.rooms, &mut self.picker) {
            (Some(rooms), _) => rooms.changed().await,
            (None, Some(picker)) => picker.changed().await,
            (None, None) => std::future::pending().await,
        }
    }

    /// Cancel everything asked here, also by subagents.
    pub fn cancel_panels(&mut self) {
        self.cancel_own_panels();
        self.children.iter_mut().for_each(Self::cancel_own_panels);
    }

    fn cancel_own_panels(&mut self) {
        for p in self.panels.drain(..) {
            p.cancel();
        }
    }

    pub fn resume_command(&self) -> Option<String> {
        let (agent, id) = self.before_move().or_else(|| self.open_session())?;
        launch::resume_command(agent, id, &self.cwd)
    }

    // ---- From the user ----

    /// Whether the picker, the messages or a review hides the panels.
    fn covered(&self) -> bool {
        self.over_review() || (self.reviewing && self.review.is_some())
    }

    /// Whether something hides even a review.
    fn over_review(&self) -> bool {
        self.picker.is_some() || self.rooms.is_some()
    }

    pub fn input(&mut self, event: Event) {
        let (covered, waiting, searching) = (self.covered(), self.panels.len(), self.over_review());
        match event {
            Event::FocusGained => self.focused = true,
            Event::FocusLost => (self.focused, self.pointer) = (false, None),
            Event::Mouse(m) if m.kind == MouseEventKind::Moved => self.pointer = Some((m.column, m.row).into()),
            event => self.user_event(event),
        }
        // A panel that was behind something shows only now, however long ago it came.
        if !self.covered()
            && (covered || self.panels.len() < waiting)
            && let Some(panel) = self.panels.front_mut()
        {
            panel.unsettle();
        }
        // So does a plan that opened behind the list of sessions or the messages.
        if searching && !self.over_review() {
            self.review.iter_mut().for_each(Review::unsettle);
        }
        self.park_draft();
        self.steer();
        self.attach.picker(self.composer.mention().is_some(), &self.cwd);
    }

    fn user_event(&mut self, event: Event) {
        if let Some(rooms) = &mut self.rooms {
            match rooms.input(event) {
                rooms::Outcome::Open => {}
                rooms::Outcome::Close => self.rooms = None,
                rooms::Outcome::Copy(text) => self.copy(&text),
            }
            return;
        }
        if let Some(picker) = &mut self.picker {
            let outcome = picker.input(event);
            return self.picked(outcome);
        }
        if self.reviewing
            && let Some(review) = &mut self.review
        {
            let verdict = match event {
                Event::Key(k) if k.kind == KeyEventKind::Release => Verdict::Open,
                Event::Key(k) if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') => {
                    Verdict::Close
                }
                Event::Key(k) => review.key(k),
                Event::Paste(t) => {
                    review.paste(&clean_paste(&t));
                    Verdict::Open
                }
                Event::Mouse(m) => return self.review_mouse(m),
                _ => Verdict::Open,
            };
            return self.verdict(verdict);
        }
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
            Event::Mouse(m) => self.mouse(m),
            Event::Paste(_) if self.read_only() => self.say_read_only(),
            // Some terminals paste an image as nothing at all.
            Event::Paste(t) if t.is_empty() && self.panels.is_empty() => self.paste_image(),
            Event::Paste(t) if self.takes_image() && self.attach.paste_file(&t) => self.say("Reading the image..."),
            Event::Paste(t) if self.panels.front().is_none_or(|p| p.takes_text()) => {
                self.composer.insert(&clean_paste(&t));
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
            KeyCode::Char('o') if ctrl => return self.transcript.toggle_all(),
            // The grid, whatever the prompt holds.
            KeyCode::Char('t') if ctrl => {
                self.open_grid = true;
                return;
            }
            KeyCode::Char('y') if ctrl => {
                return match self.transcript.last_copy() {
                    Some(text) => self.copy(&text),
                    None => self.say("Nothing to copy yet"),
                };
            }
            _ => {}
        }
        if k.code == KeyCode::Left && k.modifiers.is_empty() && self.composer.at_start() {
            self.open_grid = true;
            return;
        }
        if !self.panels.is_empty() && self.panel_key(k) {
            return;
        }
        if self.read_only() {
            match k.code {
                // Opens a search below.
                KeyCode::Char('f') if ctrl => {}
                KeyCode::Char('d') if ctrl => return self.quit = true,
                KeyCode::Esc if self.state == State::Working => return self.stop_child(),
                KeyCode::Esc => return self.selection = None,
                KeyCode::Char(_) | KeyCode::Enter | KeyCode::BackTab => return self.say_read_only(),
                _ => return,
            }
        }
        let completions = self.completions();
        match k.code {
            KeyCode::Up if !shift && !completions.is_empty() => self.completion = self.completion.saturating_sub(1),
            KeyCode::Down if !shift && !completions.is_empty() => {
                self.completion = (self.completion + 1).min(completions.len() - 1);
            }
            KeyCode::Up if k.kind != KeyEventKind::Repeat && self.can_take_back() => self.take_back(),
            KeyCode::Tab | KeyCode::Enter
                if !shift && !alt && !completions.is_empty() && self.composer.mention().is_some() =>
            {
                self.complete(&completions[self.completion.min(completions.len() - 1)].0);
            }
            KeyCode::Char('v') if ctrl => self.paste_image(),
            KeyCode::Char('g') if ctrl && self.draft.is_none() && self.searching.is_none() => {
                (self.edit, self.edit_prompt) = (Some(self.composer.text.clone()), true);
            }
            KeyCode::Tab if !completions.is_empty() => {
                self.composer.set(format!("{} ", completions[self.completion.min(completions.len() - 1)].0));
            }
            KeyCode::BackTab => self.next_mode(),
            KeyCode::Enter if !shift && !alt => {
                if let Some((name, _)) = completions.get(self.completion) {
                    self.composer.set(name.clone());
                }
                self.submit();
            }
            KeyCode::Char('f') if ctrl && self.panels.is_empty() && self.searching.is_none() => {
                self.searching = Some(std::mem::take(&mut self.composer.text));
                self.composer.set(":find ".into());
            }
            KeyCode::Esc if self.end_find() => {}
            KeyCode::Esc if self.state == State::Working => self.stop(),
            KeyCode::Esc if self.state == State::Idle && self.composer.selection().is_some() => self.composer.let_go(),
            // Its turn can end before its subagents do.
            KeyCode::Esc if self.state == State::Idle && self.selection.is_none() && self.running() > 0 => {
                self.stop_children();
            }
            KeyCode::Esc => self.selection = None,
            KeyCode::Char('d') if ctrl && self.composer.text.is_empty() => self.quit = true,
            _ => {
                if self.composer.key(k) {
                    self.completion = 0;
                }
            }
        }
    }

    /// Returns false if the key belongs to the prompt instead.
    fn panel_key(&mut self, k: KeyEvent) -> bool {
        let typing = !self.composer.text.is_empty();
        let Some(panel) = self.panels.front_mut() else { return false };
        if panel.plan.is_some() && k.code == KeyCode::Char('r') {
            self.review_plan();
            return true;
        }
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
                        let plan = panel.plan.is_some();
                        panel.refuse();
                        self.outcome(if plan { Outcome::PlanRefused } else { Outcome::Closed });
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
            Outcome::Closed => self.review_plan(),
            Outcome::PlanRefused => {
                self.close_steering();
                self.review_plan();
            }
            Outcome::Set { id, value } => self.send(ToAgent::Set { id, value }),
            Outcome::Model(value) => self.choose_model(&value),
        }
    }

    fn interrupt(&mut self) {
        if self.end_find() {
            return;
        }
        if self.state == State::Working && self.child.is_none() {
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
        if !self.may_stop() {
            return;
        }
        self.send(ToAgent::Cancel);
        self.stop_steering();
        self.handoff_stop();
        // A subagent that goes on still waits for its answer.
        self.cancel_own_panels();
        self.park_draft();
        // Give queued prompts back rather than sending them after a stop.
        if !self.queue.is_empty() {
            let mut text: Vec<String> = self.queue.drain(..).collect();
            text.extend((!self.composer.text.is_empty()).then(|| self.composer.text.clone()));
            self.composer.set(text.join("\n"));
        }
        self.say("Stopping...");
    }

    /// Whether what is typed now goes into a prompt.
    fn takes_image(&self) -> bool {
        self.panels.is_empty() && self.draft.is_none() && self.searching.is_none()
    }

    fn paste_image(&mut self) {
        if self.draft.is_some() {
            self.say("An answer can't hold an image");
        } else if self.searching.is_some() {
            self.say("A search can't hold an image");
        } else if let Err(e) = self.attach.paste() {
            self.say(e);
        }
    }

    fn found(&mut self, found: Found) {
        let image = match found {
            Found::Files(files) => return self.attach.listed(files),
            Found::Branch(name) => return self.branch = name,
            Found::Image(image) => image,
            Found::ImageFile(_, Ok(image)) => Ok(image),
            // Leave the path as it was pasted. The agent may still be able to use it.
            Found::ImageFile(pasted, Err(e)) => {
                self.attach.failed();
                self.say(&e);
                let text = clean_paste(&pasted);
                return match self.draft.as_mut().or(self.searching.as_mut()) {
                    Some(draft) => draft.push_str(&text),
                    None => self.composer.insert(&text),
                };
            }
        };
        // On lines of their own, so a quoted line can't hide the start of the next prompt.
        let unsent = self
            .queue
            .iter()
            .chain(self.steering.text())
            .chain(&self.draft)
            .chain(&self.searching)
            .chain([&self.composer.text]);
        let unsent = unsent.map(String::as_str).collect::<Vec<_>>().join("\n");
        match (self.attach.pasted(image, &unsent), self.draft.as_mut().or(self.searching.as_mut())) {
            (Ok(marker), Some(draft)) => draft.push_str(&marker),
            (Ok(marker), None) => self.composer.insert(&marker),
            (Err(e), _) => self.say(&e),
        }
    }

    /// Use a suggestion: a file for the `@` at the cursor, or a whole command.
    fn complete(&mut self, name: &str) {
        if self.composer.mention().is_some() {
            self.composer.complete(&format!("{name} "));
        } else {
            self.composer.set(format!("{name} "));
        }
    }

    fn submit(&mut self) {
        self.send_composer();
        self.end_find();
    }

    /// Close a search, putting back the draft it set aside. False if none was open.
    fn end_find(&mut self) -> bool {
        let Some(draft) = self.searching.take() else { return false };
        self.composer.set(draft);
        true
    }

    fn find_command(&mut self, value: &str) {
        if !value.is_empty() {
            self.find = value.to_owned();
        }
        if self.find.is_empty() {
            return self.say("Type :find and what to look for");
        }
        let width = usize::from(self.view.width);
        if width == 0 {
            return;
        }
        // Text streamed since the last draw has no rows yet.
        self.lay_out(width);
        let above = if value.is_empty() { self.selection.as_ref().filter(|s| s.moved).map(|s| s.from.0) } else { None };
        let hit = self
            .transcript
            .find(&self.find, above.unwrap_or(self.rows))
            .or_else(|| above.and_then(|_| self.transcript.find(&self.find, self.rows)));
        let Some((first, last)) = hit else { return self.say(&format!("No match for {}", self.find)) };
        // It may have opened a call.
        self.rows = self.transcript.layout(width);
        self.selection = Some(Selection { from: (first, 0), to: (last, width), target: None, moved: true });
        self.top = Some(first.saturating_sub(2));
        self.scroll(0);
    }

    fn send_composer(&mut self) {
        if self.composer.text.trim().is_empty() {
            return;
        }
        // The search box is the only one it has, but any text can be typed there.
        if self.child.is_some() && !self.composer.text.starts_with(":find ") {
            return self.say_read_only();
        }
        if self.composer.text.starts_with(':') {
            let text = self.composer.take();
            return self.command(text.trim_start_matches(':').trim());
        }
        if let Err(e) = self.attach.check(&self.composer.text) {
            return self.say(&e);
        }
        match self.state {
            State::Gone => self.say("The agent has stopped"),
            State::Idle if self.steering.sent.is_none() => {
                let text = self.composer.take();
                self.steering.unsure = false;
                self.prompt(text);
            }
            // `steer` sends it on if the agent takes it now.
            _ => {
                let text = self.composer.take();
                self.steering.unsure = false;
                self.queue.push_back(text);
            }
        }
    }

    fn command(&mut self, line: &str) {
        let (name, value) = line.split_once(' ').map_or((line, ""), |(n, v)| (n, v.trim()));
        match name {
            "quit" | "q" => return self.quit = true,
            "reload" => return self.reload_command(),
            "new" => return self.new_command(value),
            "close" => return self.close = true,
            "review" => return self.review_command(value),
            "find" => return self.find_command(value),
            "handoff" => return self.handoff_command(value),
            "resume" | "search" => return self.find_session(value),
            "name" | "continue" | "messages" => return self.bus_command(name, value),
            "help" => return self.help(),
            "model" if self.model_command(value) => return,
            _ => {}
        }
        let found = self.options.iter().find(|o| setting_name(o) == name || o.id.to_string() == name);
        let Some((option, (id, choices, current))) = found.and_then(|o| Some((o, choices(o)?))) else {
            match self.no_models().filter(|_| name == "model") {
                Some(text) => self.transcript.push(Item::Notice(text)),
                None => self.say(&format!("There's no :{name} command")),
            }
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

    /// `:new`, then an agent or a model to look up, then what to call it. The window starts it.
    fn new_command(&mut self, value: &str) {
        let words: Vec<&str> = value.split_whitespace().collect();
        let known = words.first().is_none_or(|w| self.kinds.iter().any(|k| k == w));
        // An agent wins, unless what follows can only be the rest of a model's name.
        let model = if known && words.len() < 3 { Ok(None) } else { models::leading(&self.models, &words) };
        let (agent, model, rest) = match model {
            Ok(Some((m, rest))) => (m.agent.clone(), Some(m.id.clone()), rest),
            Ok(None) => {
                (words.first().unwrap_or(&self.agent.as_str()).to_string(), None, words.get(1..).unwrap_or(&[]))
            }
            Err(e) => return self.refused(&e.to_string()),
        };
        if rest.len() > 1 {
            return self.say("Use :new, an agent or a model, and at most one name");
        }
        let name = rest.first().copied();
        if let Some(Err(e)) = name.map(bus::valid_name) {
            return self.say(&format!("Couldn't do that: {e}"));
        }
        self.new = Some(Launch { agent, resume: None, name: name.map(str::to_owned), model, folder: self.cwd.clone() });
    }

    fn help(&mut self) {
        let new: Vec<String> = self.kinds.iter().map(|k| format!(":new {k}")).collect();
        self.note(&format!("{HELP}\nagents you can start: {}", new.join(" · ")));
    }

    fn bus_command(&mut self, name: &str, value: &str) {
        let Some(bus) = &mut self.bus else { return self.say("Messages between agents are off") };
        let result = match name {
            "name" if value.is_empty() => Ok(format!("This is {}. Use :name and a new name", bus.name)),
            "name" => bus.rename(value).map(|()| format!("Now called {value}")),
            "continue" => bus.release().map(|n| match n {
                0 => "Nothing is paused".to_owned(),
                _ => "Going on".into(),
            }),
            _ => match bus.path() {
                Some(path) => return self.rooms = Some(Rooms::open(path, value)),
                None => Ok("Messages can't be shown here".into()),
            },
        };
        self.say(&result.unwrap_or_else(|e| format!("Couldn't do that: {e}")));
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
        if self.panels.iter().any(|p| p.takes_text()) {
            return Vec::new();
        }
        if let Some(typed) = self.composer.mention() {
            return self.attach.find(typed);
        }
        if text.contains(char::is_whitespace) && !text.starts_with(":new ") {
            return Vec::new();
        }
        let own = || {
            let mut list: Vec<(String, String)> = self
                .options
                .iter()
                .filter(|o| choices(o).is_some())
                .map(|o| (format!(":{}", setting_name(o)), one_line(&o.name)))
                .collect();
            if self.other_models().next().is_some() && !list.iter().any(|(name, _)| name == ":model") {
                list.push((":model".into(), "Model".into()));
            }
            list.push((":find".into(), "Search this conversation".into()));
            list.push((":review".into(), "Comment on the last message, or a file".into()));
            list.push((":resume".into(), "Open an earlier session in this window".into()));
            list.push((":search".into(), "Find an earlier session, or :search and words to find".into()));
            if self.bus.is_some() {
                list.push((
                    ":messages".into(),
                    "What agents said to each other in every project, or :messages and words to find".into(),
                ));
                list.push((":handoff".into(), "Send a summary to another agent".into()));
                list.push((":name".into(), "Rename this agent".into()));
                list.push((":continue".into(), "Let paused agent messages go on".into()));
            }
            list.push((":new".into(), "Start another agent like this one, in this window".into()));
            // This kind first, as it's also what `:new` alone starts.
            let (same, others): (Vec<_>, Vec<_>) = self.kinds.iter().partition(|k| **k == self.agent);
            for kind in same.into_iter().chain(others) {
                list.push((format!(":new {}", one_line(kind)), "Start this agent too, in this window".into()));
            }
            // Too many to list among all the commands.
            if text.starts_with(":new ") {
                let models = models::typed(&self.models, &self.kinds).into_iter();
                list.extend(models.map(|(model, about)| (format!(":new {model}"), about)));
            }
            list.push((":close".into(), "Stop this agent and show the next".into()));
            list.push((":reload".into(), "Start booth and its agents again, in these sessions".into()));
            list.push((":help".into(), "Keys and commands".into()));
            list.push((":quit".into(), "Close booth".into()));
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
        // Enter takes the first, which must not be a longer name than the one typed in full.
        first.sort_by_key(|(n, _)| n.to_lowercase() != typed);
        first.extend(rest.into_iter().filter(|(n, _)| n.to_lowercase().contains(&typed[1..])));
        first
    }

    /// Whether the prompt takes what the user types, and so also the mouse.
    fn typable(&self) -> bool {
        self.panels.front().is_none_or(|p| p.takes_text()) && !self.read_only()
    }

    fn mouse(&mut self, m: MouseEvent) {
        let at = (m.column, m.row).into();
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = m.kind == MouseEventKind::ScrollDown;
                if self.typable() && self.composer.wheel(at, if down { WHEEL as isize } else { -(WHEEL as isize) }) {
                    return;
                }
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
                self.composer.let_go();
                if self.typable() && self.composer.press(at) {
                    return;
                }
                if self.view.contains(at) && !matches!(target, Some(Target::Bottom)) {
                    let p = self.point(m.column, m.row);
                    self.selection = Some(Selection { from: p, to: p, target, moved: false });
                } else if let Some(t) = target {
                    self.click(t);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.typable() && self.composer.drag(at) => {}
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
                if let Some(text) = self.composer.release() {
                    return self.copy(&text);
                }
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

    fn review_mouse(&mut self, m: MouseEvent) {
        let at = (m.column, m.row).into();
        let target = self.targets.iter().find(|(r, _)| r.contains(at)).map(|(_, t)| t.clone());
        let Some(review) = &mut self.review else { return };
        let line = self.review_lines.get(usize::from(m.row.saturating_sub(self.view.y))).copied().flatten();
        match m.kind {
            MouseEventKind::ScrollUp => review.scroll = review.scroll.saturating_sub(WHEEL),
            MouseEventKind::ScrollDown => review.scroll += WHEEL,
            MouseEventKind::Down(MouseButton::Left) if target.is_some() => {
                target.into_iter().for_each(|t| self.click(t));
            }
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left)
                if self.view.contains(at) =>
            {
                if let Some(line) = line {
                    review.point(line, m.kind == MouseEventKind::Drag(MouseButton::Left));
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
            Target::Row(Action::Group(i)) => {
                self.top = Some(self.first_row());
                self.transcript.toggle_group(i);
            }
            Target::Row(Action::Subagents(i)) => self.open_children = Some(i),
            Target::Option(i) => {
                // As with keys, a click just after it shows was meant for something else.
                if self.panels.front_mut().is_some_and(|p| p.settled())
                    && let Some(p) = self.panels.pop_front()
                {
                    let outcome = p.choose(i);
                    self.outcome(outcome);
                }
            }
            Target::Completion(i) => {
                if let Some((name, _)) = self.completions().get(i) {
                    self.complete(name);
                }
            }
            Target::Bottom => self.top = None,
            Target::Review(key) => {
                if let Some(review) = &mut self.review
                    && review.settled()
                {
                    let verdict = review.act(key);
                    self.verdict(verdict);
                }
            }
        }
    }

    fn copy(&mut self, text: &str) {
        match (self.clipboard)(text) {
            Ok(()) => self.say("Copied"),
            Err(e) => self.say(&format!("Couldn't copy: {e}")),
        }
    }

    pub fn say(&mut self, text: &str) {
        self.toast = Some((one_line(text), Instant::now()));
    }

    /// What was last said, while it's new.
    pub fn toast(&self) -> Option<&str> {
        self.toast.as_ref().filter(|(_, t)| t.elapsed().as_secs() < 2).map(|(text, _)| text.as_str())
    }

    /// Whether the user asked the window for something it hasn't done yet.
    pub fn asked(&self) -> bool {
        let waits = self.new.is_some() || self.move_to.is_some() || self.switch.is_some() || self.edit.is_some();
        waits || self.close || self.quit || self.reload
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
        if self.toast().is_none() {
            self.toast = None;
        }
        let waiting = self.needs_you();
        if let Some(rooms) = &mut self.rooms {
            let toast = self.toast.as_ref().map(|(text, _)| text.as_str());
            return rooms.draw(frame, waiting, toast);
        }
        if let Some(picker) = &mut self.picker {
            return picker.draw(frame, waiting);
        }
        if self.reviewing && self.review.is_some() {
            return self.draw_review(frame, area);
        }
        let inner = usize::from(area.width) - 4;
        let (input, cursor) = self.composer.layout(inner);
        let input_height = input.len().min(usize::from(area.height) / 3).max(1);
        let previews = match self.attach.previews(&self.composer.text) {
            images if area.height >= 20 => strip(&images, inner, usize::from(area.height) / 5),
            _ => Vec::new(),
        };
        let (status_rows, state) = self.status_rows(area.width.into());
        let status_height = status_rows.len().min(usize::from(area.height) / 4);
        let panel = self.panel_rows(inner, usize::from(area.height) * 2 / 3 - input_height.min(4));
        let popup_height = panel.as_ref().map_or(0, |(rows, _)| rows.len() + 2);
        let alerts = self.alerts();
        let [view, popup, composer, alert, status] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(popup_height as u16),
            Constraint::Length((previews.len() + input_height) as u16 + 2),
            Constraint::Length(alerts.len() as u16),
            Constraint::Length(status_height as u16),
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

        let mut block = Block::bordered().border_type(BorderType::Rounded).border_style(dim());
        if let Some(hint) = self.send_hint() {
            block = block.title_bottom(Line::styled(hint, dim()));
        }
        frame.render_widget(block, composer);
        for (i, row) in previews.iter().enumerate() {
            self.draw_row(frame, row, Rect::new(composer.x + 2, composer.y + 1 + i as u16, inner as u16, 1), None);
        }
        let text_y = composer.y + 1 + previews.len() as u16;
        let text_area = Rect::new(composer.x + 2, text_y, inner as u16, input_height as u16);
        let skip = self.composer.show(text_area, input.len(), cursor.1);
        for (i, row) in input.iter().skip(skip).take(input_height).enumerate() {
            let at = Rect::new(composer.x + 2, text_y + i as u16, inner as u16, 1);
            self.draw_row(frame, row, at, None);
        }
        if self.composer.text.is_empty() {
            let hint = match self.queue.len() {
                _ if let Some(child) = &self.child => {
                    format!("Subagent of {} · read-only · ← shows the others", child.of)
                }
                0 => format!("Message {}   / agent commands   : booth commands", self.agent),
                n if !self.can_take_back() => format!("{n} queued: {}", one_line(&self.queue[n - 1])),
                n if inner < 24 => format!("{n} queued · ↑"),
                n => format!("{n} queued · ↑ to edit: {}", one_line(&self.queue[n - 1])),
            };
            frame.buffer_mut().set_stringn(composer.x + 2, text_y, hint, inner, dim());
        }
        // The wheel may have moved the cursor out of view.
        if self.typable() && (skip..skip + input_height).contains(&cursor.1) {
            frame.set_cursor_position((composer.x + 2 + cursor.0 as u16, text_y + (cursor.1 - skip) as u16));
        }
        for (i, text) in alerts.iter().enumerate() {
            let y = alert.y + i as u16;
            if y < alert.bottom() {
                let style = Style::new().fg(Color::Yellow);
                frame.buffer_mut().set_stringn(alert.x + 1, y, text, usize::from(alert.width) - 1, style);
            }
        }
        for (i, row) in status_rows.iter().take(status_height).enumerate() {
            let taken = if i == 0 { state.width() as u16 + 1 } else { 0 };
            let width = (status.width - 1).saturating_sub(taken);
            self.draw_row(frame, row, Rect::new(status.x + 1, status.y + i as u16, width, 1), None);
        }
        // Only where the text is, as a line colors all the room it gets.
        let width = (state.width() as u16).min(status.width);
        frame.render_widget(state, Rect::new(status.right() - width, status.y, width, 1));
    }

    fn draw_review(&mut self, frame: &mut Frame, area: Rect) {
        let Some(mut review) = self.review.take() else { return };
        // Buttons wrap onto more rows in a narrow window, so none goes missing.
        let mut buttons = Vec::new();
        let (mut x, mut y) = (1, 0);
        for (key, label) in review.actions() {
            let width = label.len() as u16 + 2;
            if x > 1 && x + width > area.width {
                (x, y) = (1, y + 1);
            }
            buttons.push((x, y, width, key, label));
            x += width + 3;
        }
        let [head, view, actions, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(y + 1),
            Constraint::Length(1),
        ])
        .areas(area);
        let title = format!(" Review {}", review.name);
        frame.buffer_mut().set_stringn(
            head.x,
            head.y,
            title,
            head.width.into(),
            Style::new().add_modifier(Modifier::BOLD),
        );
        self.view = view;
        let (rows, caret) = review.layout(view.width.into(), view.height.into());
        self.review_lines.clear();
        for (i, (row, line)) in rows.iter().skip(review.scroll).take(view.height.into()).enumerate() {
            self.review_lines.push(*line);
            self.draw_row(frame, row, Rect::new(view.x, view.y + i as u16, view.width, 1), None);
        }
        if let Some((x, y)) = caret {
            frame.set_cursor_position((view.x + x as u16, view.y + y as u16));
        }
        for (x, y, width, key, label) in buttons {
            let row = Row::new(vec![
                (key.to_string(), Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                (format!(" {label}"), Style::new()),
            ]);
            let at = Rect::new(actions.x + x, actions.y + y, width, 1).intersection(area);
            self.draw_row(frame, &row, at, Some(Target::Review(key)));
        }
        let hidden = self.panels.front().is_some_and(|p| p.plan.is_none() && !p.is_setting());
        let (text, style) = match &self.toast {
            _ if hidden => ("The agent needs an answer · esc to see it".into(), Style::new().fg(Color::Yellow)),
            Some((text, _)) => (text.clone(), Style::new().fg(Color::Yellow)),
            None if review.armed() => (review.status(), Style::new().fg(Color::Yellow)),
            None => (review.status(), dim()),
        };
        frame.buffer_mut().set_stringn(status.x + 1, status.y, text, usize::from(status.width) - 1, style);
        self.review = Some(review);
    }

    fn draw_row(&mut self, frame: &mut Frame, row: &Row, at: Rect, target: Option<Target>) {
        let line = Line::from_iter(row.spans.iter().map(|(s, style)| Span::styled(s.as_str(), *style)));
        frame.buffer_mut().set_line(at.x, at.y, &line, at.width);
        let pointer = self.pointer;
        let mut light_up = |r: Rect| {
            if pointer.is_some_and(|p| r.contains(p)) {
                frame.buffer_mut().set_style(r, Style::new().add_modifier(Modifier::REVERSED));
            }
        };
        if matches!(target, Some(Target::Review(_))) {
            light_up(at);
        }
        if let Some(t) = target {
            self.targets.push((at, t));
        }
        for (cols, action) in &row.hits {
            if cols.start < usize::from(at.width) {
                let width = cols.len().min(usize::from(at.width) - cols.start);
                let r = Rect::new(at.x + cols.start as u16, at.y, width as u16, 1);
                light_up(r);
                self.targets.push((r, Target::Row(action.clone())));
            }
        }
    }

    /// Lay out the conversation, keeping what the user is looking at and has selected in place.
    fn lay_out(&mut self, width: usize) {
        let top = self.top.map(|row| self.transcript.hold(row));
        let ends = self.selection.as_ref().map(|s| [s.from.0, s.to.0].map(|row| self.transcript.hold(row)));
        self.rows = self.transcript.layout(width);
        if let Some(top) = top {
            self.top = Some(self.transcript.view_of(&top));
            self.scroll(0);
        }
        if let (Some(ends), Some(s)) = (ends, &mut self.selection) {
            match ends.map(|end| self.transcript.row_of(&end)) {
                [Some(from), Some(to)] => (s.from.0, s.to.0) = (from, to),
                _ => self.selection = None,
            }
        }
    }

    fn draw_transcript(&mut self, frame: &mut Frame, view: Rect) {
        if self.view.width != view.width {
            self.selection = None;
        }
        self.view = view;
        self.lay_out(view.width.into());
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
            let note = format!("↕ scroll here for the rest ({} below)", lines(below));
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

    /// Lines about other agents that need the user, and paused messages.
    fn alerts(&self) -> Vec<String> {
        let needy = self.news.others.iter().filter_map(|o| Some((o, o.attention.as_ref()?)));
        let mut lines: Vec<String> =
            needy.map(|(o, what)| format!("● {} ({}) needs you: {}", o.name, o.folder, one_line(what))).collect();
        if lines.len() > 3 {
            let more = lines.len() - 2;
            lines.truncate(2);
            lines.push(format!("● and {more} more agents need you"));
        }
        if self.news.held > 0 {
            lines.push("✉ Agents reached the message limit · :continue lets them go on".into());
        }
        lines
    }

    /// Poll user status commands and (when enabled) Gemini quota limits.
    pub fn poll_status(&mut self) {
        self.status.poll();
        if self.child.is_none() && self.state != State::Gone && self.status.shows_usage() && self.quota.is_some() {
            let model = self.current_model();
            let model = model.as_ref().map(|(id, label)| (id.as_str(), label.as_str()));
            if let Some(quota) = &mut self.quota {
                quota.poll(&mut self.status.reported, model);
            }
        }
    }

    fn current_model(&self) -> Option<(String, String)> {
        let option = self.options.iter().find(|o| o.category == Some(SessionConfigOptionCategory::Model))?;
        let (_, choices, current) = choices(option)?;
        let label = choices.into_iter().find(|(_, v)| *v == current).map_or_else(|| current.clone(), |(l, _)| l);
        let label = label.split(" - ").next().unwrap_or_default().to_owned();
        Some((current, label))
    }

    /// What to say when the agent sent its settings but no model. `agy` does
    /// that when Google can't be reached as it starts, and then fails every prompt.
    fn no_models(&self) -> Option<String> {
        let has = |c| self.options.iter().any(|o| o.category.as_ref() == Some(&c));
        (has(SessionConfigOptionCategory::Mode) && !has(SessionConfigOptionCategory::Model)).then(|| {
            format!(
                "{} sent no list of models, so :model is off and prompts may fail. Its service may have been down when it started. To try again, start another with :new.",
                self.agent
            )
        })
    }

    fn sync_quota_model(&mut self) {
        if let Some(quota) = &self.quota {
            let model = self.current_model();
            let model = model.as_ref().map(|(id, label)| (id.as_str(), label.as_str()));
            quota.apply(&mut self.status.reported, model);
        }
    }

    /// One named part of the status line, if there's something to show.
    fn segment(&self, name: &str) -> Option<Spans> {
        let setting = |category| {
            let option = self.options.iter().find(|o| o.category.as_ref() == Some(&category));
            let (_, choices, current) = option.and_then(choices)?;
            let label = choices.into_iter().find(|(_, v)| *v == current).map_or(current, |(l, _)| l);
            Some(label.split(" - ").next().unwrap_or_default().to_owned())
        };
        let color = |c| Style::new().fg(c);
        match name {
            "agent" => Some(vec![(self.name().to_owned(), color(Color::Green).add_modifier(Modifier::BOLD))]),
            "unread" => (self.news.unread > 0).then(|| vec![(format!("✉ {}", self.news.unread), color(Color::Yellow))]),
            "model" => {
                let chosen = setting(SessionConfigOptionCategory::Model)?;
                // "Default" doesn't say which model that is, but the replies do.
                let name = match &self.status.reported.model {
                    Some(model) if chosen.starts_with("Default") => model.clone(),
                    None if chosen.starts_with("Default") => "default model".into(),
                    _ => chosen,
                };
                Some(vec![(name, color(Color::Magenta))])
            }
            "mode" => {
                let mode = setting(SessionConfigOptionCategory::Mode)?;
                let style = match mode.to_lowercase() {
                    m if m.contains("auto") => color(Color::Yellow),
                    m if m.contains("plan") => color(Color::Cyan),
                    _ => color(Color::Magenta),
                };
                Some(vec![(format!("▸▸ {mode}"), style), (" (shift+tab to cycle)".into(), color(Color::Gray))])
            }
            // While the agent works, each request renews it.
            "cache" => self.cache.text().filter(|_| self.state != State::Working),
            "context" => {
                let (used, size) = self.usage.filter(|(_, size)| *size > 0)?;
                let percent = used.saturating_mul(100).div_ceil(size);
                let mut part = labelled("ctx", compact(used), context_level(used, percent));
                part.push((format!("/{}", compact(size)), dim()));
                Some(part)
            }
            "folder" => {
                let folder = self.cwd.file_name().map(|n| one_line(&n.to_string_lossy())).unwrap_or_default();
                let mut part = vec![(folder, color(Color::Cyan))];
                if !self.branch.is_empty() {
                    part.push((format!(" ({})", self.branch), color(Color::LightBlue)));
                }
                Some(part)
            }
            _ => None,
        }
    }

    /// The status line's rows, and the state that goes at the right of the first.
    fn status_rows(&self, width: usize) -> (Vec<Row>, Line<'static>) {
        let (state, color) = match (&self.toast, &self.state) {
            (Some((text, _)), _) => (text.clone(), Color::Green),
            _ if self.needs_you() => ("needs you".into(), Color::Yellow),
            (_, State::Starting) => (format!("starting {}s", self.since.elapsed().as_secs()), Color::Yellow),
            (_, State::Working) => {
                let stop = if self.child.as_ref().is_none_or(|c| c.can_cancel) { " · esc to stop" } else { "" };
                (format!("working {}s{stop}", self.since.elapsed().as_secs()), Color::Cyan)
            }
            (_, State::Idle) if self.child.is_some() => (self.card_state().label().into(), Color::Green),
            (_, State::Idle) if self.running() > 0 => {
                let n = self.running();
                let stop = if self.children.iter().any(Self::can_be_stopped) { " · esc to stop" } else { "" };
                (format!("{n} subagent{} working{stop}", if n == 1 { "" } else { "s" }), Color::Cyan)
            }
            (_, State::Idle) => ("ready".into(), Color::Green),
            (_, State::Gone) => ("stopped".into(), Color::Red),
        };
        let (state, color) = match &self.waiting {
            Some(others) if self.toast.is_none() => {
                let own = match self.state {
                    State::Idle if !self.needs_you() && self.running() == 0 => String::new(),
                    _ => format!(" · {}", state.split(" · ").next().unwrap_or_default()),
                };
                // In a narrow window, who waits matters more.
                let own = if (others.width() + own.width()) < width { own } else { String::new() };
                (format!("{others}{own}"), Color::Yellow)
            }
            _ => (state, color),
        };
        let right = Line::styled(format!("{state} "), Style::new().fg(color)).right_aligned();
        // Always the same room for the state, so the prompt box doesn't move when it changes.
        let first = width.saturating_sub(STATE_ROOM + 2);
        (self.status.rows(|name| self.segment(name), first, width - 2), right)
    }
}

const HELP: &str = "enter send · shift+enter or ctrl+j new line · esc stop · ctrl+c twice to quit
ctrl+t, or ← at the start of the prompt, shows all agents here · there: enter shows, delete then enter closes, esc goes back
tab on an agent with subagents shows those, as a click on their line does
a subagent takes answers and esc, never a prompt
↑ on an empty prompt takes back the newest queued message, or an earlier prompt if none is queued
@ adds a file · ctrl+v adds an image from the clipboard · ctrl+g opens the prompt in your editor
shift+tab next mode · ctrl+y copy the newest box · page up/down or wheel to scroll
plans open for comments by themselves · :review comments on the last message, :review <file> on a file
:messages what agents said to each other · :name renames this agent · :continue lets paused messages go on
ctrl+f or :find <words> searches this conversation, :find again goes older
:handoff <name> sends a summary of this work to another agent
:new <agent or model> [name] starts another agent here, and the others go on · :close stops the one you see
:model switches this conversation to another model, also one of another agent
:reload starts booth and its agents again in these sessions, with new versions and settings
:resume opens an earlier session in this window · :search <words> finds one by what was said
click a tool call to open or fold it · ctrl+o opens or folds them all, and new ones follow
drag to select and copy, also in the prompt · click [ Copy ] on a box to copy all of it
/ lists the agent's commands · : lists booth's own";

/// Terminals may send pasted line ends as carriage returns.
fn clean_paste(text: &str) -> String {
    clean(&text.replace("\r\n", "\n").replace('\r', "\n"))
}

const REVIEW_LIMIT: u64 = 1 << 20;

fn read_text(path: &Path) -> anyhow::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let about = file.metadata()?;
    anyhow::ensure!(about.is_file() && about.len() <= REVIEW_LIMIT, "it isn't a text file under 1 MB");
    let mut text = String::new();
    file.take(REVIEW_LIMIT).read_to_string(&mut text)?;
    Ok(clean(&text))
}

/// Read a path the agent named, only if it really is inside `folder`.
fn read_inside(folder: &Path, path: &Path) -> anyhow::Result<String> {
    let path = path.canonicalize()?;
    anyhow::ensure!(path.starts_with(folder.canonicalize()?), "it's outside the agent's plan folder");
    read_text(&path)
}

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
pub fn choices(o: &SessionConfigOption) -> Option<(String, Choices, String)> {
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
