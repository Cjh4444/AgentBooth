mod agent;
mod app;
mod attach;
mod bus;
mod composer;
mod config;
mod history;
mod mcp;
mod panel;
mod review;
mod status;
mod text;
mod transcript;

use std::{
    io::{IsTerminal, Write, stdout},
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{McpServer, McpServerStdio};
use anyhow::{Context, Result};
use bus::Bus;
use clap::Parser;
use ratatui::crossterm::{
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
        EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, poll,
        read,
    },
    execute,
    terminal::{SetTitle, supports_keyboard_enhancement},
};
use tokio::sync::mpsc;

/// How often a window checks for messages and alerts.
const TICK: Duration = Duration::from_millis(500);

/// Run a coding agent in the terminal.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Agent to run: claude, gemini, or one from ~/.config/acpx/config.toml
    #[arg(default_value = "claude")]
    agent: String,
    /// Pick up an earlier session
    #[arg(long, value_name = "SESSION")]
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
    let status = status::Status::load()?;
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
    let result = runtime.block_on(run(&mut terminal, enhanced, cli, config, status, cwd));
    restore(enhanced);
    ratatui::restore();
    runtime.shutdown_timeout(Duration::from_secs(1));
    if let Some(command) = result? {
        println!("To pick up again: {command}");
    }
    Ok(())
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
    let path = folder.path().join("acpx.md");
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
    cli: Cli,
    config: config::AgentConfig,
    status: status::Status,
    cwd: std::path::PathBuf,
) -> Result<Option<String>> {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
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
    let bus = bus::default_path()
        .and_then(|path| Bus::join(&path, bus::project(&cwd), &cli.agent, cli.name.as_deref(), cli.resume.as_deref()))
        .map_err(|e| e.to_string());
    let tools = bus.as_ref().ok().and_then(|bus| {
        let args = ["mcp", "--session", &bus.key].map(String::from).to_vec();
        Some(McpServer::Stdio(McpServerStdio::new("acpx", std::env::current_exe().ok()?).args(args)))
    });
    let mut app = app::App::new(cli.agent, cwd.clone(), config.mode.clone(), command_tx, Box::new(app::pbcopy));
    if cli.resume.is_none() {
        app.context = config::context();
    }
    app.attach.events = Some(event_tx.clone());
    let agent = tokio::spawn(agent::run(config, cwd, cli.resume, tools, command_rx, event_tx));
    app.use_bus(bus);
    app.status = status;
    let mut title = String::new();
    let mut ticked = Instant::now();
    while !app.quit {
        if ticked.elapsed() >= TICK {
            app.tick();
            ticked = Instant::now();
        }
        for text in app.notify.drain(..) {
            // OSC 9, a desktop notification. The text has been through the sanitizer.
            write!(stdout(), "\x1b]9;{text}\x07")?;
            stdout().flush()?;
        }
        let wanted = app.window_title();
        if wanted != title {
            execute!(stdout(), SetTitle(&wanted))?;
            title = wanted;
        }
        if let Some(text) = app.edit.take() {
            let _gate = gate.lock();
            restore(enhanced);
            ratatui::restore();
            let result = tokio::task::block_in_place(|| edit(&text)).map_err(|e| e.to_string());
            *terminal = ratatui::init();
            capture(enhanced)?;
            app.edited(result);
        }
        terminal.draw(|frame| app.draw(frame))?;
        tokio::select! {
            event = input.recv() => match event {
                Some(event) => app.input(event),
                None => break,
            },
            Some(event) = events.recv() => app.agent_event(event),
            () = tokio::time::sleep(if app.animated() { TICK / 2 } else { TICK }) => {}
        }
        // Handle everything that arrived meanwhile before drawing again.
        while let Ok(event) = input.try_recv() {
            app.input(event);
        }
        for _ in 0..1000 {
            let Ok(event) = events.try_recv() else { break };
            app.agent_event(event);
        }
    }
    app.cancel_panels();
    app.leave();
    let resume = app.resume_command();
    // Dropping the app closes the command channel, which ends the agent cleanly.
    drop(app);
    _ = tokio::time::timeout(Duration::from_secs(3), agent).await;
    Ok(resume)
}
