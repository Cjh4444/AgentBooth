mod agent;
mod agents;
mod agy;
mod app;
mod attach;
mod bus;
mod cache;
mod composer;
mod config;
mod grid;
mod guide;
mod history;
mod launch;
mod mcp;
mod menu;
mod models;
mod panel;
mod picker;
mod review;
mod rooms;
mod run;
mod status;
mod text;
mod thumb;
mod tour;
mod transcript;

use std::{
    io::{IsTerminal, Write, stdout},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agent::FromAgent;
use agent_client_protocol::v1::schema::{McpServer, McpServerStdio};
use agents::{Agents, Losing};
use anyhow::{Context, Result};
use clap::Parser;
use history::Session;
use launch::{Launch, Prepared};
use menu::Menu;
use models::{Model, Models};
use picker::Picker;
use ratatui::crossterm::{
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
        EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, poll, read,
    },
    execute,
    terminal::{SetTitle, supports_keyboard_enhancement},
};
use ratatui::{
    Terminal,
    backend::Backend,
    widgets::{Paragraph, Wrap},
};
use text::one_line;
use tokio::{
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    task::JoinHandle,
};

/// How often a window checks for messages and alerts.
const TICK: Duration = Duration::from_millis(500);
/// How long to look for a model named on the command line.
const LOOK: Duration = Duration::from_secs(30);

/// Run a coding agent in the terminal.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Agent to start: claude, gemini, or one from ~/.config/booth/config.toml.
    /// Or a model one of them offers, as MODEL or AGENT/MODEL.
    /// Chosen from a menu if you don't name one
    agent: Option<String>,
    /// Pick up an earlier session, chosen from a list if you don't name one.
    /// A session on its own is Claude's unless you name the agent.
    /// Repeat it for several, as AGENT=SESSION if they're of different kinds
    #[arg(long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    resume: Vec<String>,
    /// Which of several sessions to show, counted from 1
    #[arg(long, hide = true)]
    show: Option<usize>,
    /// These sessions were open here until just now
    #[arg(long, hide = true)]
    reload: bool,
    /// What other agents call this one
    #[arg(long)]
    name: Option<String>,
    #[command(subcommand)]
    tool: Option<Tool>,
}

#[derive(clap::Subcommand)]
enum Tool {
    /// Used by agents to reach each other. Not for running by hand.
    #[command(hide = true)]
    Mcp {
        #[arg(long)]
        session: String,
    },
    /// Show me around booth, with a scripted guide. Needs no account
    Tour {
        /// Be the guide, over ACP. booth starts this itself
        #[arg(long, hide = true)]
        agent: bool,
    },
    /// Search old conversations and messages between agents
    Search {
        #[arg(required = true)]
        words: Vec<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Tool::Mcp { session }) = &cli.tool {
        return mcp::serve(&bus::default_path()?, session, std::io::stdin().lock(), stdout().lock());
    }
    if let Some(Tool::Search { words }) = &cli.tool {
        // Whoever reads this may stop early, as `head` does.
        _ = stdout().write_all(history::report(&words.join(" "), stdout().is_terminal())?.as_bytes());
        return Ok(());
    }
    if let Some(Tool::Tour { agent }) = cli.tool {
        if !agent {
            return tour::run();
        }
        guide::run();
        return Ok(());
    }
    // What isn't an agent may be a model, which only the agents can tell.
    let names = config::names()?;
    let agent = cli.agent.as_deref().filter(|a| !cli.resume.is_empty() || names.iter().any(|n| n == a));
    if let Some(agent) = agent {
        config::agent(agent)?;
    }
    // Each session loads its own; a mistake in the config is reported here.
    status::Status::load()?;
    let cwd = std::env::current_dir().context("Can't read the current folder")?;
    let launches = launch::read(agent, &cli.resume, cli.name.as_deref(), cli.show, &cwd)?;
    anyhow::ensure!(
        launches.is_some() || (std::io::stdin().is_terminal() && stdout().is_terminal()),
        "Choosing from a list needs a terminal. Name an agent, as in \"booth claude\", and a session after --resume."
    );
    let menu = (launches.is_none() && cli.resume.is_empty() && cli.agent.is_none()).then(|| menu(&cwd)).transpose()?;
    for launch in launches.iter().flat_map(|(list, _)| list) {
        launch.config()?;
    }
    // If a reload can't bring them back, only this still says which sessions they were.
    let reloaded = launches.iter().flat_map(|(list, _)| list).filter(|_| cli.reload);
    let back: Vec<String> =
        reloaded.filter_map(|l| launch::resume_command(&l.agent, l.resume.as_deref()?, &l.folder)).collect();
    let runtime = tokio::runtime::Runtime::new()?;

    let mut terminal = ratatui::init();
    let enhanced = supports_keyboard_enhancement().unwrap_or(false);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore(enhanced);
        hook(info);
    }));
    capture(enhanced)?;
    let mut reload = None;
    let result = runtime.block_on(run(&mut terminal, enhanced, cli, launches, menu, cwd, &mut reload));
    restore(enhanced);
    ratatui::restore();
    runtime.shutdown_timeout(Duration::from_secs(1));
    let resume = result.inspect_err(|_| back.iter().for_each(|command| println!("To pick up again: {command}")))?;
    // The new booth takes over this process, so this comes back only if it can't start.
    let failed = reload.map(|mut again| std::os::unix::process::CommandExt::exec(&mut again));
    for command in resume {
        println!("To pick up again: {command}");
    }
    failed.map_or(Ok(()), |e| Err(e).context("Can't start booth again"))
}

/// Every agent that can be started in `cwd`, with the one used last selected.
fn menu(cwd: &Path) -> Result<Menu> {
    let problem = |agent: String| {
        let launch = Launch { agent, resume: None, name: None, model: None, folder: cwd.into() };
        let problem = launch.config().err().map(|e| e.to_string());
        (launch.agent, problem)
    };
    // Without the store there's nothing to go by, which is no reason not to start.
    let used = bus::agents_used(&bus::default_path()?).unwrap_or_default();
    Ok(Menu::new(config::names()?.into_iter().map(problem).collect(), &used))
}

/// Shows that a restart or `:reload` really picked up what was just installed.
fn new_version(age: Duration) -> Option<String> {
    let minutes = age.as_secs() / 60;
    let ago = match minutes {
        0 => "less than a minute ago".into(),
        1 => "1 minute ago".into(),
        _ => format!("{minutes} minutes ago"),
    };
    (minutes < 15).then(|| format!("Running the new booth, installed {ago}."))
}

/// The installed booth, which may be newer than this one, with the same agents. Fails
/// if it couldn't start all of them with the current settings.
fn again(agents: &Agents) -> Result<Command> {
    let (list, shown) = agents.launches();
    for launch in &list {
        launch.config()?;
    }
    status::Status::load()?;
    let program = std::env::current_exe()?;
    anyhow::ensure!(program.is_file(), "booth is no longer at {}", program.display());
    let mut command = Command::new(program);
    command.args(launch::write(&list, shown)?).arg("--reload").current_dir(&list[shown].folder);
    Ok(command)
}

/// Let the user change `text` in their editor. Returns what they saved.
fn edit(text: &str) -> Result<String> {
    let chosen = ["VISUAL", "EDITOR"].iter().find_map(|v| std::env::var(v).ok().filter(|e| !e.trim().is_empty()));
    let editor = chosen.unwrap_or_else(|| if config::installed("zed", Path::new("/")) { "zed" } else { "vi" }.into());
    let mut words = editor.split_whitespace();
    let program = words.next().context("no editor is set")?;
    let mut args: Vec<&str> = words.collect();
    // These return at once unless told to wait for the file to be closed.
    let name = program.rsplit('/').next().unwrap_or(program);
    if ["zed", "code", "cursor", "subl"].contains(&name) && !args.iter().any(|a| ["--wait", "-w"].contains(a)) {
        args.push("--wait");
    }
    // A folder only this user can open, removed when dropped.
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("booth.md");
    std::fs::File::create_new(&path)?.write_all(text.as_bytes())?;
    println!("Editing in {name}. Save and close the file to come back.");
    let status = Command::new(program).args(args).arg(&path).status().with_context(|| format!("can't start {name}"))?;
    anyhow::ensure!(status.success(), "{name} reported a problem, so nothing was changed");
    std::fs::read_to_string(&path).context("can't read the edited file")
}

fn capture(enhanced: bool) -> Result<()> {
    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste, EnableFocusChange)?;
    if enhanced {
        // Event types tell a key that is held down from one pressed again.
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES | KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
        execute!(stdout(), PushKeyboardEnhancementFlags(flags))?;
    }
    Ok(())
}

fn restore(enhanced: bool) {
    if enhanced {
        _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste, DisableFocusChange, SetTitle(""));
}

async fn run(
    terminal: &mut ratatui::DefaultTerminal,
    enhanced: bool,
    cli: Cli,
    launches: Option<(Vec<Launch>, usize)>,
    menu: Option<Menu>,
    cwd: PathBuf,
    reload: &mut Option<Command>,
) -> Result<Vec<String>> {
    let (input_tx, mut input) = mpsc::unbounded_channel();
    // Reading the terminal blocks, so it gets a thread. It ends with the process.
    // Holding the gate keeps it off the keyboard while an editor runs.
    let gate = Arc::new(Mutex::new(()));
    let reader = gate.clone();
    std::thread::spawn(move || {
        loop {
            let event = {
                let Ok(_gate) = reader.lock() else { break };
                match poll(Duration::from_millis(20)) {
                    Ok(true) => read(),
                    Ok(false) => Err(std::io::ErrorKind::WouldBlock.into()),
                    Err(_) => break,
                }
            };
            match event {
                Ok(event) => {
                    if input_tx.send(event).is_err() {
                        break;
                    }
                }
                // Let a waiting editor take the gate.
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                Err(_) => break,
            }
        }
    });
    // Index what's new for searching. Searching reports any problem itself.
    std::thread::spawn(history::update);
    let store = bus::default_path()?;
    let mut models = Models::start();
    let chosen = match (menu, &cli.agent) {
        (Some(menu), _) => Some(choose(terminal, &mut input, menu, &mut models).await?),
        (None, Some(text)) if launches.is_none() && cli.resume.is_empty() => {
            let model = look_up(terminal, &mut input, text, &mut models, LOOK).await?;
            Some(model.map(|m| (m.agent, Some(m.id))))
        }
        _ => None,
    };
    let launches = match chosen {
        Some(Some((agent, model))) => {
            Some((vec![Launch { agent, resume: None, name: cli.name.clone(), model, folder: cwd.clone() }], 0))
        }
        Some(None) => return Ok(Vec::new()),
        None => launches,
    };
    let ready = match launches {
        Some((list, shown)) => {
            let list = list.into_iter().map(|l| l.config().map(|config| (l, config))).collect::<Result<Vec<_>>>()?;
            // The booth that `:reload` replaced may still be letting go of the sessions.
            let limit = if cli.reload { bus::LET_GO } else { Duration::ZERO };
            let mut ready = tokio::task::spawn_blocking(move || launch::prepare_all(list, &store, limit));
            let ready = match tokio::time::timeout(TICK, &mut ready).await {
                Ok(ready) => ready,
                Err(_) => {
                    terminal.draw(|frame| frame.render_widget("Opening...", frame.area()))?;
                    ready.await
                }
            };
            (ready??, shown)
        }
        None => {
            let mut problem: Option<String> = None;
            loop {
                let (index, home) = history_paths()?;
                let agent = cli.agent.as_deref().unwrap_or("claude");
                let mut picker = Picker::open(index, home, cwd.clone(), agent, "");
                if let Some(problem) = problem.take() {
                    picker.say(&problem);
                }
                let Some(session) = pick(terminal, &mut input, picker, can_open).await? else {
                    return Ok(Vec::new());
                };
                let launch = Launch { name: cli.name.clone(), ..session.into() };
                // Another window may have opened the session since it was checked.
                match launch.config().and_then(|config| launch.prepare(config, &store)) {
                    Ok(ready) => break (vec![ready], 0),
                    Err(e) => problem = Some(e.to_string()),
                }
            }
        }
    };
    session(terminal, enhanced, ready, models, &mut input, &gate, reload).await
}

/// Whether a session can be opened now, by an agent that is configured and installed.
fn can_open(session: &Session) -> Result<()> {
    picker::check(session, &bus::default_path()?)?;
    Launch::from(session.clone()).config().map(drop)
}

/// The index of past sessions, and the home folder it covers.
fn history_paths() -> Result<(PathBuf, PathBuf)> {
    Ok((history::default_path()?, config::home()?))
}

/// Let the user choose the agent for a new session, and maybe its model. `None` if they'd rather quit.
async fn choose<B: Backend<Error: Send + Sync + 'static>>(
    terminal: &mut Terminal<B>,
    input: &mut UnboundedReceiver<Event>,
    mut menu: Menu,
    models: &mut Models,
) -> Result<Option<(String, Option<String>)>> {
    loop {
        menu.found(&models.list);
        terminal.draw(|frame| menu.draw(frame))?;
        let event = tokio::select! {
            event = input.recv() => event,
            () = models.changed() => continue,
        };
        let Some(event) = event else { return Ok(None) };
        match menu.input(event) {
            menu::Outcome::Open => {}
            menu::Outcome::Close => return Ok(None),
            menu::Outcome::Start(agent, model) => return Ok(Some((agent, model))),
        }
    }
}

/// Find the model named on the command line once the agents have answered. `None` if the user would
/// rather quit.
async fn look_up<B: Backend<Error: Send + Sync + 'static>>(
    terminal: &mut Terminal<B>,
    input: &mut UnboundedReceiver<Event>,
    text: &str,
    models: &mut Models,
    limit: Duration,
) -> Result<Option<Model>> {
    let end = tokio::time::Instant::now() + limit;
    let mut late = false;
    loop {
        if let Some(model) = models.named(text, late)? {
            return Ok(Some(model));
        }
        let asked = models.waiting.iter().map(|a| one_line(a)).collect::<Vec<_>>().join(", ");
        let what = format!("Looking for {}. Asking {asked} for models... · esc quit", one_line(text));
        terminal.draw(|frame| frame.render_widget(Paragraph::new(what).wrap(Wrap { trim: true }), frame.area()))?;
        tokio::select! {
            event = input.recv() => match event {
                Some(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                    let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                    if ctrl_c || k.code == KeyCode::Esc {
                        return Ok(None);
                    }
                }
                Some(_) => {}
                None => return Ok(None),
            },
            () = models.changed() => {}
            () = tokio::time::sleep_until(end) => late = true,
        }
    }
}

/// Let the user choose a session while no agent runs. `None` if they'd rather quit.
async fn pick<B: Backend<Error: Send + Sync + 'static>>(
    terminal: &mut Terminal<B>,
    input: &mut UnboundedReceiver<Event>,
    mut picker: Picker,
    can_open: impl Fn(&Session) -> Result<()>,
) -> Result<Option<Session>> {
    loop {
        terminal.draw(|frame| picker.draw(frame, false))?;
        let event = tokio::select! {
            event = input.recv() => event,
            () = picker.changed() => continue,
        };
        let Some(event) = event else { return Ok(None) };
        match picker.input(event) {
            picker::Outcome::Open => {}
            picker::Outcome::Close => return Ok(None),
            picker::Outcome::Resume(session) => match can_open(&session) {
                Ok(()) => return Ok(Some(session)),
                Err(e) => picker.say(&e.to_string()),
            },
        }
    }
}

/// End one agent, as a window with only that one does.
#[cfg(test)]
async fn close(app: app::App, agent: JoinHandle<()>) -> Option<String> {
    Agents::new(app, mpsc::unbounded_channel().1, agent).0.close().await.pop()
}

/// Start an agent and the app in front of it. Only a new session gets the `context`.
fn start(
    (launch, config, bus): Prepared,
    context: Option<String>,
) -> (app::App, UnboundedReceiver<FromAgent>, JoinHandle<()>) {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let tools = bus.as_ref().ok().and_then(|bus| {
        let args = ["mcp", "--session", &bus.key].map(String::from).to_vec();
        Some(McpServer::Stdio(McpServerStdio::new("booth", std::env::current_exe().ok()?).args(args)))
    });
    let Launch { agent, resume, model, folder: cwd, .. } = launch;
    let mut app = app::App::new(agent, cwd.clone(), config.mode.clone(), command_tx, Box::new(app::pbcopy));
    app.ask_mode = config.ask_mode.clone();
    app.quota = status::Quota::for_agent(&config.command, &cwd);
    app.context = context.filter(|_| resume.is_none());
    app.resumed = resume.clone();
    app.started_on = model.clone();
    app.attach.events = Some(event_tx.clone());
    app.read_branch();
    let agent = tokio::spawn(agent::run(config, cwd, resume, model, tools, command_rx, event_tx));
    app.use_bus(bus);
    (app, events, agent)
}

/// `start`, with what the user has set up for every agent.
fn open(ready: Prepared) -> (app::App, UnboundedReceiver<FromAgent>, JoinHandle<()>) {
    let mut started = start(ready, config::context());
    let app = &mut started.0;
    app.status = status::Status::load().unwrap_or_default();
    app.history = history_paths().ok();
    app.kinds = config::names().unwrap_or_default();
    started
}

/// A session checked for the agent with the id `by`, which it may take the place of.
struct Opened {
    by: usize,
    replace: bool,
    /// The model the conversation of `by` moves to.
    to: Option<Model>,
    result: Result<Prepared>,
}

/// Do what the user asked for with `:new`, `:resume` or `:model`. Checking takes a while, so the
/// result comes later.
fn open_asked(agents: &mut Agents, opened: &UnboundedSender<Opened>) {
    let by = agents.shown_id();
    let app = agents.shown();
    let to = app.move_to.take();
    let start = |m: &Model| Launch {
        agent: m.agent.clone(),
        resume: None,
        name: None,
        model: None,
        folder: app.folder().into(),
    };
    let new = to.as_ref().map(start).or_else(|| app.new.take());
    let (launch, replace) = match (app.switch.take(), new) {
        (Some(session), _) => (Launch::from(session), true),
        (None, Some(launch)) => (launch, false),
        (None, None) => return,
    };
    let open = launch.resume.as_deref().and_then(|id| agents.refusal(&launch.agent, id));
    if let Some(why) = open.or_else(|| agents.is_opening().then(|| "Wait for the last one to open".into())) {
        return agents.shown().refused(&why);
    }
    agents.opening = true;
    match &mut agents.shown().picker {
        Some(picker) => picker.say("Opening..."),
        None => agents.shown().say("Starting..."),
    }
    let opened = opened.clone();
    tokio::task::spawn_blocking(move || {
        let store = bus::default_path();
        let ready = launch.config().and_then(|config| launch.prepare_asked(config, &store?));
        _ = opened.send(Opened { by, replace, to, result: ready });
    });
}

/// Run the window's agents. Returns how to pick up each of them again.
async fn session(
    terminal: &mut ratatui::DefaultTerminal,
    enhanced: bool,
    (ready, shown): (Vec<Prepared>, usize),
    mut models: Models,
    input: &mut UnboundedReceiver<Event>,
    gate: &Mutex<()>,
    reload: &mut Option<Command>,
) -> Result<Vec<String>> {
    let mut ready = ready.into_iter().map(open);
    let (app, events, agent) = ready.next().context("no agent to start")?;
    let (mut agents, mut events) = Agents::new(app, events, agent);
    for (app, events, agent) in ready {
        agents.add(app, events, agent);
    }
    agents.show(agents.list[shown].id);
    agents.apps().for_each(|app| app.models = models.list.clone());
    // Nothing was on screen before it.
    agents.switched = None;
    let age = std::env::current_exe().and_then(|p| p.metadata()?.modified()).ok().and_then(|t| t.elapsed().ok());
    agents.shown().greeting = age.and_then(new_version);
    let (opened_tx, mut opened) = mpsc::unbounded_channel();
    let mut folder = PathBuf::new();
    let mut title = String::new();
    let mut ticked = Instant::now();
    // Whether the screen may have changed. What hidden agents do doesn't change it.
    let mut stale = true;
    loop {
        open_asked(&mut agents, &opened_tx);
        if std::mem::take(&mut agents.shown().close) && agents.agreed(Losing::Close) && !agents.close_shown() {
            break;
        }
        if agents.ended {
            break;
        }
        if std::mem::take(&mut agents.shown().quit) && agents.agreed(Losing::Quit) {
            break;
        }
        if std::mem::take(&mut agents.shown().reload) && agents.agreed(Losing::Reload) {
            // Checked before closing anything, so a refusal leaves every agent running.
            match again(&agents) {
                Ok(command) => {
                    *reload = Some(command);
                    break;
                }
                Err(e) => agents.shown().reload_refused(&format!("{e:#}")),
            }
        }
        if agents.shown().folder() != folder {
            folder = agents.shown().folder().into();
            // The user's status commands may look at it.
            _ = std::env::set_current_dir(&folder);
        }
        if ticked.elapsed() >= TICK {
            agents.tick();
            ticked = Instant::now();
            stale = true;
        }
        for text in agents.apps().flat_map(|app| app.notify.drain(..)) {
            // OSC 9, a desktop notification. The text has been through the sanitizer.
            write!(stdout(), "\x1b]9;{text}\x07")?;
            stdout().flush()?;
        }
        let wanted = agents.window_title();
        if wanted != title {
            execute!(stdout(), SetTitle(&wanted))?;
            title = wanted;
        }
        if let Some(text) = agents.shown().edit.take() {
            let _gate = gate.lock();
            restore(enhanced);
            ratatui::restore();
            let result = tokio::task::block_in_place(|| app::while_away(agents.apps(), || edit(&text)));
            let result = result.map_err(|e| e.to_string());
            *terminal = ratatui::init();
            capture(enhanced)?;
            agents.shown().edited(result);
        }
        if std::mem::take(&mut stale) {
            terminal.draw(|frame| agents.draw(frame))?;
        }
        let app = agents.shown();
        let wait = if app.animated() { TICK / 2 } else { TICK };
        tokio::select! {
            event = input.recv() => match event {
                Some(event) => {
                    agents.input(event);
                    stale = true;
                }
                None => break,
            },
            Some(event) = events.recv() => stale |= agents.event(event),
            Some(Opened { by, replace, to, result }) = opened.recv() => {
                (agents.opening, stale) = (false, true);
                match result {
                    Ok(ready) => {
                        let (mut app, events, agent) = open(ready);
                        app.models = models.list.clone();
                        if let Some(to) = to {
                            agents.start_move(by, app, events, agent, to);
                        } else {
                            let new = agents.add(app, events, agent);
                            if replace { agents.replace(by, new) } else { agents.show_new(new) }
                        }
                    }
                    Err(e) => agents.refused(by, &format!("{e:#}")),
                }
            }
            () = app.search_results() => stale = true,
            () = models.changed() => {
                agents.apps().for_each(|app| app.models = models.list.clone());
                stale = true;
            }
            () = tokio::time::sleep(wait) => stale = true,
        }
        // Handle everything that arrived meanwhile before drawing again.
        // What the user asked of this agent comes first, as the next key may switch to another.
        while !agents.ended
            && !agents.shown().asked()
            && let Ok(event) = input.try_recv()
        {
            agents.input(event);
            stale = true;
        }
        for _ in 0..1000 {
            let Ok(event) = events.try_recv() else { break };
            stale |= agents.event(event);
        }
    }
    Ok(agents.close().await)
}
