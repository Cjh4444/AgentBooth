mod agent;
mod app;
mod composer;
mod config;
mod panel;
mod text;
mod transcript;

use std::{io::stdout, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use ratatui::crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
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
    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    if enhanced {
        execute!(stdout(), PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
    }
    let result = runtime.block_on(run(&mut terminal, cli, config, cwd));
    restore(enhanced);
    ratatui::restore();
    runtime.shutdown_timeout(Duration::from_secs(1));
    if let Some(command) = result? {
        println!("To pick up again: {command}");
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
    cli: Cli,
    config: config::AgentConfig,
    cwd: std::path::PathBuf,
) -> Result<Option<String>> {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let (input_tx, mut input) = mpsc::unbounded_channel();
    // Reading the terminal blocks, so it gets a thread. It ends with the process.
    std::thread::spawn(move || {
        while let Ok(event) = ratatui::crossterm::event::read() {
            if input_tx.send(event).is_err() {
                break;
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
