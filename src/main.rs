mod agent;
mod app;
mod composer;
mod config;
mod panel;
mod review;
mod text;
mod transcript;

use std::{
    io::{Write, stdout},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use clap::Parser;
use ratatui::crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags, poll, read,
    },
    execute,
    terminal::{SetTitle, supports_keyboard_enhancement},
};
use tokio::sync::mpsc;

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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = config::agent(&cli.agent)?;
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
    let result = runtime.block_on(run(&mut terminal, enhanced, cli, config, cwd));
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
    let path = folder.path().join("plan.md");
    std::fs::File::create_new(&path)?.write_all(text.as_bytes())?;
    println!("Editing in {name}. Save and close the file to come back.");
    let status = Command::new(program).args(args).arg(&path).status().with_context(|| format!("can't start {name}"))?;
    anyhow::ensure!(status.success(), "{name} reported a problem, so nothing was changed");
    std::fs::read_to_string(&path).context("can't read the edited file")
}

fn capture(enhanced: bool) -> Result<()> {
    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    if enhanced {
        execute!(stdout(), PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
    }
    Ok(())
}

fn restore(enhanced: bool) {
    if enhanced {
        _ = execute!(stdout(), PopKeyboardEnhancementFlags);
    }
    _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste, SetTitle(""));
}

async fn run(
    terminal: &mut ratatui::DefaultTerminal,
    enhanced: bool,
    cli: Cli,
    config: config::AgentConfig,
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
    let mut app = app::App::new(cli.agent, cwd.clone(), config.mode.clone(), command_tx, Box::new(app::pbcopy));
    let agent = tokio::spawn(agent::run(config, cwd, cli.resume, command_rx, event_tx));
    let mut title = String::new();
    while !app.quit {
        let wanted = format!("{}{}", if app.needs_you() { "● " } else { "" }, app.title);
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
            () = tokio::time::sleep(Duration::from_millis(250)), if app.animated() => {}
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
    let resume = app.resume_command();
    // Dropping the app closes the command channel, which ends the agent cleanly.
    drop(app);
    _ = tokio::time::timeout(Duration::from_secs(3), agent).await;
    Ok(resume)
}
