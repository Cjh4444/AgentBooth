//! `~/.config/acpx/config.toml`. Works without one.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub agents: BTreeMap<String, AgentConfig>,
    /// A pointer for the agent at the start of a new session, such as where the notes are.
    pub context: Option<String>,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub command: Vec<String>,
    /// Mode to switch to at the start, if the agent offers it.
    pub mode: Option<String>,
}

pub fn home() -> Result<PathBuf> {
    std::env::home_dir().context("Can't find your home folder.")
}

pub fn agent(name: &str) -> Result<AgentConfig> {
    let path = home()?.join(".config/acpx/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        other => other.with_context(|| format!("Can't read {}", path.display()))?,
    };
    let config: Config = toml::from_str(&text).with_context(|| format!("Problem in {}", path.display()))?;
    find(config, name)
}

/// The `context` line, if there is one. Problems in the file are reported by `agent`.
pub fn context() -> Option<String> {
    let text = std::fs::read_to_string(home().ok()?.join(".config/acpx/config.toml")).ok()?;
    toml::from_str::<Config>(&text).ok()?.context.filter(|c| !c.trim().is_empty())
}

fn find(mut config: Config, name: &str) -> Result<AgentConfig> {
    for (slug, command) in [("claude", vec!["claude-agent-acp"]), ("gemini", vec!["agy", "acp"])] {
        config.agents.entry(slug.into()).or_insert_with(|| AgentConfig {
            command: command.into_iter().map(Into::into).collect(),
            mode: Some("auto".into()),
        });
    }
    match config.agents.get(name) {
        Some(a) if a.command.is_empty() => bail!("Agent \"{name}\" has an empty command in config.toml."),
        Some(a) => Ok(a.clone()),
        None => {
            let known: Vec<_> = config.agents.keys().map(String::as_str).collect();
            bail!("No agent called \"{name}\". Configured agents: {}.", known.join(", "))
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
    fn built_in_agents_can_be_replaced_and_added_to() {
        let config = || {
            toml::from_str("[agents.gemini]\ncommand = [\"x\"]\n[agents.qwen]\ncommand = [\"qwen\", \"--acp\"]")
                .unwrap()
        };
        assert_eq!(find(config(), "gemini").unwrap().command, ["x"]);
        assert_eq!(find(config(), "claude").unwrap().command, ["claude-agent-acp"]);
        assert!(find(config(), "nope").err().unwrap().to_string().contains("claude, gemini, qwen"));
    }
}
