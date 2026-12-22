mod agent;
mod agents;
mod app;
mod attach;
mod bus;
mod cache;
mod composer;
mod config;
mod grid;
mod history;
mod mcp;
mod panel;
mod picker;
mod review;
mod status;
mod text;
mod thumb;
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
use agents::Agents;
use anyhow::{Context, Result};
use bus::Bus;
use clap::Parser;
use history::Session;
use picker::Picker;
use ratatui::crossterm::{
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
        EnableMouseCapture, Event, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
        poll, read,
    },
    execute,
    terminal::{SetTitle, supports_keyboard_enhancement},
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver},
    task::JoinHandle,
};

/// How often a window checks for messages and alerts.
const TICK: Duration = Duration::from_millis(500);

/// Run a coding agent in the terminal.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Agent to run: claude, gemini, or one from ~/.config/booth/config.toml
    #[arg(default_value = "claude")]
    agent: String,
    /// Pick up an earlier session, chosen from a list if you don't name one
    #[arg(long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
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
    if let Some(name) = &cli.name {
        bus::valid_name(name)?;
    }
    let config = config::agent(&cli.agent)?;
    // Each session loads its own; a mistake in the config is reported here.
    status::Status::load()?;
    let cwd = std::env::current_dir().context("Can't read the current folder")?;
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
    let result = runtime.block_on(run(&mut terminal, enhanced, cli, config, cwd, &mut reload));
    restore(enhanced);
    ratatui::restore();
    runtime.shutdown_timeout(Duration::from_secs(1));
    let resume = result?;
    // The new booth takes over this process, so this comes back only if it can't start.
    let failed = reload.map(|mut again| std::os::unix::process::CommandExt::exec(&mut again));
    if let Some(command) = resume {
        println!("To pick up again: {command}");
    }
    failed.map_or(Ok(()), |e| Err(e).context("Can't start booth again"))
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

/// The installed booth, which may be newer than this one. Fails if it couldn't
/// start with the current settings.
fn again(agent: &str) -> Result<Command> {
    config::agent(agent)?;
    status::Status::load()?;
    let program = std::env::current_exe()?;
    anyhow::ensure!(program.is_file(), "booth is no longer at {}", program.display());
    Ok(Command::new(program))
}

/// Let the user change `text` in their editor. Returns what they saved.
fn edit(text: &str) -> Result<String> {
    let chosen = ["VISUAL", "EDITOR"].iter().find_map(|v| std::env::var(v).ok().filter(|e| !e.trim().is_empty()));
    let installed = |name: &str| {
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|dir| dir.join(name).is_file()))
    };
    let editor = chosen.unwrap_or_else(|| if installed("zed") { "zed" } else { "vi" }.into());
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
        execute!(stdout(), PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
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
    mut cli: Cli,
    mut config: config::AgentConfig,
    mut cwd: PathBuf,
    reload: &mut Option<Command>,
) -> Result<Option<String>> {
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
    let (mut chosen, mut problem) = (None, None);
    loop {
        if chosen.is_none() && (cli.resume.as_deref() == Some("") || problem.is_some()) {
            chosen = pick(terminal, &mut input, &cli.agent, &cwd, problem.take()).await?;
            if chosen.is_none() {
                return Ok(None);
            }
        }
        let picked: Option<Session> = chosen.take();
        if let Some(s) = &picked {
            // As if booth had been started there: agents may look at the process's own folder.
            match can_open(s).and_then(|config| Ok((config, std::env::set_current_dir(&s.folder)?))) {
                Ok((found, ())) => config = found,
                Err(e) => {
                    problem = Some(e.to_string());
                    continue;
                }
            }
            (cli.agent, cli.resume, cwd) = (s.agent.clone(), Some(s.id.clone()), s.folder.clone());
        }
        let bus = bus::default_path().and_then(|path| {
            Bus::join(&path, bus::project(&cwd), &cli.agent, cli.name.as_deref(), cli.resume.as_deref())
        });
        // Another window may have opened the session since it was checked.
        if let (Some(s), Err(_)) = (&picked, &bus)
            && let Err(e) = can_open(s)
        {
            problem = Some(e.to_string());
            continue;
        }
        let bus = bus.map_err(|e| e.to_string());
        let (resume, next) =
            session(terminal, enhanced, &cli, config.clone(), cwd.clone(), bus, &mut input, &gate, reload).await?;
        if next.is_none() {
            return Ok(resume);
        }
        // The name was for the first session only.
        (chosen, cli.name) = (next, None);
    }
}

/// The agent to run for a session, if it can be opened now.
fn can_open(session: &Session) -> Result<config::AgentConfig> {
    let config = config::agent(&session.agent)?;
    picker::check(session, &bus::default_path()?)?;
    Ok(config)
}

/// The index of past sessions, and the home folder it covers.
fn history_paths() -> Result<(PathBuf, PathBuf)> {
    Ok((history::default_path()?, config::home()?))
}

/// Let the user choose a session while no agent runs. `None` if they'd rather quit.
async fn pick(
    terminal: &mut ratatui::DefaultTerminal,
    input: &mut UnboundedReceiver<Event>,
    agent: &str,
    cwd: &Path,
    problem: Option<String>,
) -> Result<Option<Session>> {
    let (store, home) = history_paths()?;
    let mut picker = Picker::open(store, home, cwd.to_owned(), agent, "");
    if let Some(problem) = problem {
        picker.say(&problem);
    }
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
                Ok(_) => return Ok(Some(session)),
                Err(e) => picker.say(&e.to_string()),
            },
        }
    }
}

/// End one agent, as a window with only that one does.
#[cfg(test)]
async fn close(app: app::App, agent: JoinHandle<()>) -> Option<String> {
    Agents::new(app, mpsc::unbounded_channel().1, agent).0.close().await
}

/// Start an agent and the app in front of it. Only a new session gets the `context`.
fn start(
    cli: &Cli,
    config: config::AgentConfig,
    context: Option<String>,
    cwd: PathBuf,
    bus: Result<Bus, String>,
) -> (app::App, UnboundedReceiver<FromAgent>, JoinHandle<()>) {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let tools = bus.as_ref().ok().and_then(|bus| {
        let args = ["mcp", "--session", &bus.key].map(String::from).to_vec();
        Some(McpServer::Stdio(McpServerStdio::new("booth", std::env::current_exe().ok()?).args(args)))
    });
    let mut app = app::App::new(cli.agent.clone(), cwd.clone(), config.mode.clone(), command_tx, Box::new(app::pbcopy));
    app.context = context.filter(|_| cli.resume.is_none());
    app.attach.events = Some(event_tx.clone());
    let agent = tokio::spawn(agent::run(config, cwd, cli.resume.clone(), tools, command_rx, event_tx));
    app.use_bus(bus);
    (app, events, agent)
}

/// Run the window's agents, beginning with one session. Returns how to pick up the one
/// on screen again, and which session to open next, if any.
#[allow(clippy::too_many_arguments)]
async fn session(
    terminal: &mut ratatui::DefaultTerminal,
    enhanced: bool,
    cli: &Cli,
    config: config::AgentConfig,
    cwd: PathBuf,
    bus: Result<Bus, String>,
    input: &mut UnboundedReceiver<Event>,
    gate: &Mutex<()>,
    reload: &mut Option<Command>,
) -> Result<(Option<String>, Option<Session>)> {
    let (mut app, events, agent) = start(cli, config, config::context(), cwd, bus);
    app.status = status::Status::load().unwrap_or_default();
    app.history = history_paths().ok();
    let age = std::env::current_exe().and_then(|p| p.metadata()?.modified()).ok().and_then(|t| t.elapsed().ok());
    app.greeting = age.and_then(new_version);
    let (mut agents, mut events) = Agents::new(app, events, agent);
    let mut next = None;
    let mut title = String::new();
    let mut ticked = Instant::now();
    // Whether the screen may have changed. What hidden agents do doesn't change it.
    let mut stale = true;
    while !agents.shown().quit {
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
        let app = agents.shown();
        if let Some(session) = app.switch.take() {
            // Checked before closing anything, so a refusal leaves this session running.
            let refused = can_open(&session).err().map(|e| e.to_string());
            if let Some(picker) = &mut app.picker {
                picker.say(refused.as_deref().unwrap_or("Closing this session..."));
            }
            next = refused.is_none().then_some(session);
        }
        if app.reload {
            // Checked before closing anything, as above.
            match again(&cli.agent) {
                Ok(mut command) => {
                    command.args(app.reload_args(cli.resume.as_deref()));
                    *reload = Some(command);
                }
                Err(e) => app.reload_refused(&format!("{e:#}")),
            }
        }
        if std::mem::take(&mut stale) {
            terminal.draw(|frame| agents.draw(frame))?;
        }
        if next.is_some() || reload.is_some() {
            break;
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
            () = app.search_results() => stale = true,
            () = tokio::time::sleep(wait) => stale = true,
        }
        // Handle everything that arrived meanwhile before drawing again.
        while let Ok(event) = input.try_recv() {
            agents.input(event);
            stale = true;
        }
        for _ in 0..1000 {
            let Ok(event) = events.try_recv() else { break };
            stale |= agents.event(event);
        }
    }
    Ok((agents.close().await, next))
}
