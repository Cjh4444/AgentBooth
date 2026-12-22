//! `~/.config/acpx/config.toml`. Works without one.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub agents: BTreeMap<String, AgentConfig>,
    /// What the status line shows, in order.
    pub status: Option<Vec<crate::status::Segment>>,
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
    find(read()?, name)
}

pub fn read() -> Result<Config> {
    let path = home()?.join(".config/acpx/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        other => other.with_context(|| format!("Can't read {}", path.display()))?,
    };
    toml::from_str(&text).with_context(|| format!("Problem in {}", path.display()))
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
