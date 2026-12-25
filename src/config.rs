//! `~/.config/booth/config.toml`. Works without one.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub agents: BTreeMap<String, AgentConfig>,
    /// What the status line shows, in order.
    pub status: Option<Vec<crate::status::Segment>>,
    /// A pointer for the agent at the start of a new session, such as where the notes are.
    pub context: Option<String>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub command: Vec<String>,
    /// Mode to switch to at the start, if the agent offers it.
    pub mode: Option<String>,
    /// Mode that asks for permission before changes, used when switching a conversation to this agent.
    pub ask_mode: Option<String>,
}

pub fn home() -> Result<PathBuf> {
    std::env::home_dir().context("Can't find your home folder.")
}

pub fn agent(name: &str) -> Result<AgentConfig> {
    find(read()?, name)
}

pub fn read() -> Result<Config> {
    let path = home()?.join(".config/booth/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        other => other.with_context(|| format!("Can't read {}", path.display()))?,
    };
    toml::from_str(&text).with_context(|| format!("Problem in {}", path.display()))
}

/// The `context` line, if there is one. Problems in the file are reported by `agent`.
pub fn context() -> Option<String> {
    read().ok()?.context.filter(|c| !c.trim().is_empty())
}

/// Every agent that can be started.
pub fn names() -> Result<Vec<String>> {
    Ok(with_built_in(read()?).agents.into_keys().collect())
}

/// Whether a program can be started from `folder`: at its path, or by name on `PATH`.
pub fn installed(program: &str, folder: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |path: PathBuf| path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if program.contains('/') {
        return runs(folder.join(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| runs(folder.join(dir).join(program))))
}

fn with_built_in(mut config: Config) -> Config {
    for (slug, command) in [("claude", vec!["claude-agent-acp"]), ("gemini", vec!["agy", "acp"])] {
        config.agents.entry(slug.into()).or_insert_with(|| AgentConfig {
            command: command.into_iter().map(Into::into).collect(),
            mode: Some("auto".into()),
            ask_mode: None,
        });
    }
    config
}

fn find(config: Config, name: &str) -> Result<AgentConfig> {
    let config = with_built_in(config);
    match config.agents.get(name) {
        Some(a) if a.command.is_empty() => bail!("Agent \"{name}\" has an empty command in config.toml."),
        // `env`, which starts agents, would set a variable and run the next word instead.
        Some(a) if a.command[0].contains('=') => {
            bail!("The program for agent \"{name}\" has a = in its path, which booth can't start. Use a link to it.")
        }
        Some(a) if a.ask_mode.as_deref().is_some_and(|m| m.trim().is_empty()) => {
            bail!("Agent \"{name}\" has an empty ask_mode in config.toml.")
        }
        Some(a)
            if a.ask_mode.as_deref().is_some_and(|m| {
                let lower = m.to_lowercase();
                ["bypass", "yolo", "dontask"].iter().any(|bad| lower.contains(bad))
            }) =>
        {
            bail!(
                "ask_mode for agent \"{name}\" must be a mode that asks for permission, not \"{}\".",
                a.ask_mode.as_deref().unwrap_or_default()
            )
        }
        Some(a) => Ok(a.clone()),
        None => {
            let known: Vec<_> = config.agents.keys().map(String::as_str).collect();
            bail!(
                "No agent called \"{name}\", and no model found by that name so far. Configured agents: {}.",
                known.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_is_read_from_the_top_level() {
        let config: Config = toml::from_str("context = \"notes are in ~/wiki\"").unwrap();
        assert_eq!(config.context.as_deref(), Some("notes are in ~/wiki"));
    }

    #[test]
    fn only_a_program_that_can_run_counts_as_installed() {
        use std::os::unix::fs::PermissionsExt;
        let room = tempfile::tempdir().unwrap();
        let file = room.path().join("agent");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!installed("./agent", room.path()));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(installed("./agent", room.path()) && installed(file.to_str().unwrap(), Path::new("/")));
        assert!(installed("sh", Path::new("/")));
        for bad in ["agent", "sh -c ls", "", "/", "./gone"] {
            assert!(!installed(bad, room.path()), "{bad:?}");
        }
    }

    #[test]
    fn built_in_agents_can_be_replaced_and_added_to() {
        let config = || {
            toml::from_str(
                "[agents.gemini]\ncommand = [\"x\"]\n[agents.qwen]\ncommand = [\"qwen\", \"--acp\"]\nask_mode = \"build\"",
            )
            .unwrap()
        };
        let odd: Config = toml::from_str("[agents.odd]\ncommand = [\"/opt/a=b/agent\", \"rm\"]").unwrap();
        assert!(find(odd, "odd").err().unwrap().to_string().contains("="), "env would run rm");
        assert_eq!(find(config(), "gemini").unwrap().command, ["x"]);
        assert_eq!(find(config(), "qwen").unwrap().ask_mode.as_deref(), Some("build"));
        assert_eq!(find(config(), "claude").unwrap().command, ["claude-agent-acp"]);
        assert!(find(config(), "nope").err().unwrap().to_string().contains("claude, gemini, qwen"));
        for bad in ["", "  ", "yolo", "bypassPermissions", "dontAsk"] {
            let cfg: Config = toml::from_str(&format!("[agents.x]\ncommand = [\"a\"]\nask_mode = \"{bad}\"")).unwrap();
            assert!(find(cfg, "x").is_err(), "{bad:?}");
        }
    }
}
