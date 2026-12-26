//! The models each installed agent offers, found by asking the agents in the background.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    pin::pin,
    time::Duration,
};

use agent_client_protocol::v1::schema::{SessionConfigOption, SessionConfigOptionCategory};
use anyhow::{Result, bail};
use tokio::{
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    time::{sleep, timeout},
};

use crate::{
    agent::{self, FromAgent},
    app::choices,
    config::{self, AgentConfig},
    text::one_line,
};

/// How long an agent gets to say its models. `agy` can take a minute when Google is slow.
const LIMIT: Duration = Duration::from_secs(90);
/// How long it then gets to exit by itself.
const GRACE: Duration = Duration::from_secs(3);
/// The wait before an agent that sent no models is asked again. It doubles each time, up to the second.
const PAUSES: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(3600));
/// More models, or longer ids and names, than any agent has.
const MOST: usize = 100;
const LONGEST: usize = 200;
/// More words than a model's name has.
const WORDS: usize = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    /// The agent's name in the config.
    pub agent: String,
    /// What the agent calls it when it's set.
    pub id: String,
    /// What the user sees.
    pub name: String,
}

impl Model {
    /// Names it for certain, whatever the others are called.
    fn full(&self) -> String {
        format!("{}/{}", self.agent, self.id)
    }

    /// How well some text fits it, the best first.
    fn fits(&self, text: &str) -> Option<u8> {
        let tests = [self.id == text, self.id.eq_ignore_ascii_case(text), self.name.eq_ignore_ascii_case(text)];
        tests.iter().position(|t| *t).map(|i| i as u8)
    }
}

/// Whether a model's id can be typed, shown and passed on. `launch` takes `@/` for the start of a folder.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= LONGEST && one_line(id) == id && !id.contains("@/")
}

/// The models in what an agent sent.
fn read(agent: &str, command: &[String], options: &[SessionConfigOption]) -> Vec<Model> {
    let option = options.iter().find(|o| o.category == Some(SessionConfigOptionCategory::Model));
    let Some((_, choices, _)) = option.and_then(choices) else { return Vec::new() };
    let agy = Path::new(&command[0]).file_name().is_some_and(|f| f == "agy");
    let mut list: Vec<Model> = Vec::new();
    for (label, id) in choices {
        let name: String = label.split(" - ").next().unwrap_or_default().chars().take(LONGEST).collect();
        // The limits on these are too small to be of use.
        let other = |s: &str| ["claude", "gpt"].iter().any(|m| s.to_lowercase().contains(m));
        if valid_id(&id) && !(agy && (other(&id) || other(&name))) && list.iter().all(|m| m.id != id) {
            let name = if name.is_empty() { id.clone() } else { name };
            list.push(Model { agent: agent.into(), id, name });
        }
    }
    list.truncate(MOST);
    list
}

/// The model with this id or name, or `agent/model`. Fails if there are several.
pub fn find<'a>(models: &'a [Model], text: &str) -> Result<Option<&'a Model>> {
    let own = |m: &'a Model| Some((m, m.fits(text.strip_prefix(m.agent.as_str())?.strip_prefix('/')?)?));
    let mut fit: Vec<(&Model, u8)> = models.iter().filter_map(own).collect();
    if fit.is_empty() {
        fit = models.iter().filter_map(|m| Some((m, m.fits(text)?))).collect();
    }
    // Of one agent's, only those that fit best.
    let best = |(m, how): &&(&Model, u8)| !fit.iter().any(|(o, h)| o.agent == m.agent && h < how);
    match fit.iter().filter(best).map(|(m, _)| *m).collect::<Vec<_>>()[..] {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        ref several => {
            let names: Vec<String> = several.iter().map(|m| m.full()).collect();
            bail!("Several models are called \"{}\". Choose one: {}", one_line(text), names.join(" · "))
        }
    }
}

/// The model that some words start with, and the words after it.
pub fn leading<'a, 'w>(models: &'a [Model], words: &'w [&'w str]) -> Result<Option<(&'a Model, &'w [&'w str])>> {
    for n in (1..=words.len().min(WORDS)).rev() {
        if let Some(model) = find(models, &words[..n].join(" "))? {
            return Ok(Some((model, &words[n..])));
        }
    }
    Ok(None)
}

/// What to type for each model, and what it is. `agents` are the names that mean an agent instead.
pub fn typed(models: &[Model], agents: &[String]) -> Vec<(String, String)> {
    let short = |m: &Model| {
        let own = matches!(find(models, &m.id), Ok(Some(found)) if found == m);
        own && !agents.iter().any(|a| m.id.split(' ').next() == Some(a))
    };
    let text = |m: &Model| if short(m) { m.id.clone() } else { m.full() };
    models.iter().map(|m| (text(m), format!("{} · {}", m.name, one_line(&m.agent)))).collect()
}

/// An agent, and its models if it said them.
type Found = (String, Vec<Model>);

/// What is known so far in this window.
pub struct Models {
    pub list: Vec<Model>,
    /// Every agent that is asked.
    agents: Vec<String>,
    /// Those that have yet to answer or fail for the first time.
    pub waiting: BTreeSet<String>,
    found: UnboundedReceiver<Found>,
}

impl Models {
    /// Start asking every configured agent.
    pub fn start() -> Self {
        // A folder of their own, so that no project's settings run programs for an agent the user
        // didn't start there. Always the same one, as agents may remember the folders they were in.
        let folder = config::home().unwrap_or_default().join(".cache/booth/models");
        let names =
            std::fs::create_dir_all(&folder).map_or_else(|_| Vec::new(), |()| config::names().unwrap_or_default());
        let agents = names.into_iter().filter_map(|name| config::agent(&name).ok().map(|config| (name, config)));
        Self::of(agents.collect(), &folder)
    }

    fn of(agents: Vec<(String, AgentConfig)>, folder: &Path) -> Self {
        let (tx, found) = unbounded_channel();
        let names: Vec<String> = agents.iter().map(|(name, _)| name.clone()).collect();
        // Those that share a program take turns.
        let mut programs: BTreeMap<String, Vec<(String, AgentConfig)>> = BTreeMap::new();
        for (name, config) in agents {
            programs.entry(config.command[0].clone()).or_default().push((name, config));
        }
        for agents in programs.into_values() {
            tokio::spawn(keep_asking(agents, folder.to_owned(), tx.clone(), LIMIT, PAUSES));
        }
        Self { list: Vec::new(), waiting: names.iter().cloned().collect(), agents: names, found }
    }

    /// Wait until an agent has said its models or failed to, forever if none will.
    pub async fn changed(&mut self) {
        let Some((agent, models)) = self.found.recv().await else { return std::future::pending().await };
        self.waiting.remove(&agent);
        self.list.extend(models);
    }

    /// The model the user named on the command line. `None` until enough agents have answered to tell.
    /// `late` if there's no more time for that.
    pub fn named(&self, text: &str, late: bool) -> Result<Option<Model>> {
        let done = late || self.waiting.is_empty();
        let found = find(&self.list, text)?;
        // One that hasn't answered may have it too.
        let sure = |m: &&Model| done || text.strip_prefix(m.agent.as_str()).is_some_and(|rest| rest.starts_with('/'));
        if let Some(model) = found {
            return Ok(Some(model).filter(sure).cloned());
        }
        if !done {
            return Ok(None);
        }
        let agents = &self.agents;
        let known: Vec<String> = typed(&self.list, agents).into_iter().map(|(text, _)| text).collect();
        let silent: Vec<&String> = agents.iter().filter(|a| self.list.iter().all(|m| m.agent != **a)).collect();
        let agents = one_line(&agents.join(", "));
        let mut why = format!("No agent or model called \"{}\". Agents: {agents}.", one_line(text));
        if !known.is_empty() {
            why += &format!(" Models: {}.", known.join(", "));
        }
        if !silent.is_empty() {
            let silent = silent.iter().map(|a| one_line(a)).collect::<Vec<_>>().join(", ");
            why += &format!(" No models came from {silent}, which may not be installed or signed in.");
        }
        bail!(why)
    }
}

/// Ask agents one after the other, and again later those that sent no models.
async fn keep_asking(
    mut agents: Vec<(String, AgentConfig)>,
    folder: PathBuf,
    found: UnboundedSender<Found>,
    limit: Duration,
    (mut pause, longest): (Duration, Duration),
) {
    loop {
        let mut silent = Vec::new();
        for (name, config) in agents {
            if !config::installed(&config.command[0], &folder) {
                _ = found.send((name.clone(), Vec::new()));
                silent.push((name, config));
            } else if !ask(&name, &config, &folder, &found, limit).await {
                silent.push((name, config));
            }
        }
        if silent.is_empty() || found.is_closed() {
            return;
        }
        agents = silent;
        sleep(pause).await;
        pause = (pause * 2).min(longest);
    }
}

/// Start an agent, pass on its models and stop it. No prompt is sent. Returns whether it had any.
async fn ask(name: &str, config: &AgentConfig, folder: &Path, found: &UnboundedSender<Found>, limit: Duration) -> bool {
    let (commands, rx) = unbounded_channel();
    let (tx, mut events) = unbounded_channel();
    // Dropping this kills the agent, and so does anything that ends this task.
    let mut run = pin!(agent::run(config.clone(), folder.into(), None, None, None, rx, tx));
    let answer = async {
        loop {
            match events.recv().await {
                Some(FromAgent::Ready { options, .. }) => break Some(options),
                // Why it failed may name an account, so it goes no further.
                None | Some(FromAgent::Exited(_)) => break None,
                Some(_) => {}
            }
        }
    };
    let answer = async {
        tokio::select! {
            biased;
            options = answer => options,
            () = &mut run => None,
        }
    };
    let options = timeout(limit, answer).await.ok().flatten();
    let models = read(name, &config.command, options.as_deref().unwrap_or_default());
    let any = !models.is_empty();
    _ = found.send((name.into(), models));
    // Only one that got this far can end cleanly. It may even have ended already.
    if options.is_some() {
        drop((commands, events));
        _ = timeout(GRACE, run).await;
    }
    any
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::fs::PermissionsExt;

    use ratatui::{
        Terminal,
        backend::TestBackend,
        crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers},
    };
    use serde_json::{Value, json};

    use super::*;

    fn list(models: &[(&str, &str, &str)]) -> Vec<Model> {
        let model = |(a, i, n): &(&str, &str, &str)| Model { agent: (*a).into(), id: (*i).into(), name: (*n).into() };
        models.iter().map(model).collect()
    }

    /// What a window knows once every agent has answered.
    pub fn models(found: &[(&str, &str, &str)]) -> Models {
        let agents = ["claude", "gemini"].map(String::from).to_vec();
        Models { list: list(found), agents, waiting: BTreeSet::new(), found: unbounded_channel().1 }
    }

    fn mock(args: &[&str]) -> AgentConfig {
        let exe = std::env::current_exe().unwrap();
        let mock = exe.parent().unwrap().parent().unwrap().join("examples/mock_agent");
        let command = [mock.to_str().unwrap()].iter().chain(args).map(|a| a.to_string()).collect();
        AgentConfig { command, mode: None, ask_mode: None }
    }

    fn offered(choices: Value) -> Vec<SessionConfigOption> {
        serde_json::from_value(json!([{"id": "m", "name": "Model", "category": "model", "type": "select",
            "currentValue": "x", "options": choices}]))
        .unwrap()
    }

    async fn soon<T>(what: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(10), what).await.expect("it never came")
    }

    #[test]
    fn hostile_ids_are_dropped_and_names_are_cleaned() {
        let long = "x".repeat(LONGEST + 1);
        let options = offered(json!([
            {"value": "opus[1m]", "name": "Opus\u{1b}]0;OWNED\u{7} 1M", "description": "the big one"},
            {"value": "opus[1m]", "name": "Again"},
            {"value": "bare", "name": "\u{202e}"},
            {"value": "\u{1b}[2Jx", "name": "a"}, {"value": "a\nb", "name": "b"}, {"value": "a@/etc", "name": "c"},
            {"value": "", "name": "d"}, {"value": long, "name": "e"}]));
        let command = ["claude-agent-acp".to_owned()];
        assert_eq!(read("c", &command, &options), list(&[("c", "opus[1m]", "Opus 1M"), ("c", "bare", "bare")]));
        let many: Vec<Value> = (0..1000).map(|i| json!({"value": format!("m{i}"), "name": long})).collect();
        let many = read("c", &command, &offered(many.into()));
        assert!(many.len() == MOST && many.iter().all(|m| m.name.len() == LONGEST));
        assert!(read("c", &command, &[]).is_empty());
    }

    #[test]
    fn the_claude_and_gpt_models_of_agy_are_left_out() {
        let options = offered(json!([{"value": "gemini-4-neon", "name": "Gemini Neon"},
            {"value": "claude-opus-5-5", "name": "Opus"}, {"value": "m7", "name": "GPT-OSS 120B"}]));
        let count = |program: &str| read("gemini", &[program.into(), "acp".into()], &options).len();
        assert_eq!((count("agy"), count("/opt/bin/agy"), count("other")), (1, 1, 3));
    }

    #[test]
    fn a_name_two_agents_offer_is_never_guessed() {
        let all = list(&[
            ("a", "opus", "Opus"),
            ("a", "opus-1m", "Opus"),
            ("b", "x1", "OPUS"),
            ("b", "gemini 3 (High)", "Gemini 3 (High)"),
            ("b", "a", "A"),
            ("c", "b/x1", "Routed"),
        ]);
        let id = |text: &str| find(&all, text).map(|m| m.map(|m| m.id.as_str()));
        let refused = id("opus").unwrap_err().to_string();
        assert_eq!(refused, "Several models are called \"opus\". Choose one: a/opus · b/x1");
        assert_eq!(id("a/Opus").unwrap(), Some("opus"), "an id before a name");
        assert_eq!(id("b/opus").unwrap(), Some("x1"));
        assert_eq!(id("b/x1").unwrap(), Some("x1"), "an agent's own before a name that only looks like it");
        assert_eq!(id("OPUS-1M").unwrap(), Some("opus-1m"));
        for none in ["", "opu", "/opus", "a/", "d/opus", "opus; rm -rf /"] {
            assert_eq!(id(none).unwrap(), None, "{none:?}");
        }
        let words = ["gemini", "3", "(high)", "critic"];
        let (model, rest) = leading(&all, &words).unwrap().unwrap();
        assert_eq!((model.id.as_str(), rest), ("gemini 3 (High)", &["critic"][..]));

        // Whatever is offered to type means that model and no other.
        let agents = ["a", "b", "c", "gemini"].map(String::from);
        let texts: Vec<String> = typed(&all, &agents).into_iter().map(|(text, _)| text).collect();
        assert_eq!(texts, ["a/opus", "opus-1m", "x1", "b/gemini 3 (High)", "b/a", "c/b/x1"]);
        for (text, model) in texts.iter().zip(&all) {
            assert_eq!(find(&all, text).unwrap(), Some(model), "{text}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn installed_agents_say_their_models_and_the_rest_only_have_none() {
        let room = tempfile::tempdir().unwrap();
        let gone = AgentConfig { command: vec!["/no/such/agent".into()], mode: None, ask_mode: None };
        let agents = [("good", mock(&["models=default,opus"])), ("out", mock(&["signed-out"])), ("gone", gone)];
        let mut m = Models::of(agents.map(|(name, config)| (name.to_owned(), config)).to_vec(), room.path());
        assert!(m.list.is_empty() && m.waiting.len() == 3, "nothing is waited for");
        assert_eq!(m.named("opus", false).unwrap(), None, "too early to tell");
        while !m.waiting.is_empty() {
            soon(m.changed()).await;
        }
        assert_eq!(m.list, list(&[("good", "default", "Default"), ("good", "opus", "Opus")]));
        assert_eq!(m.named("Opus", false).unwrap().unwrap().id, "opus");
        let why = m.named("nope\u{1b}[2J", false).unwrap_err().to_string();
        assert!(why.starts_with("No agent or model called \"nope\". Agents: good, out, gone."), "{why}");
        assert!(why.contains("Models: default, opus.") && why.contains("came from out, gone,"), "{why}");
        assert!(!why.contains("me@example.com"), "{why}");
    }

    /// Each run fails if the one before it still lives.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_that_hangs_is_killed_before_it_is_asked_again() {
        let room = tempfile::tempdir().unwrap();
        let folder = room.path().canonicalize().unwrap();
        let script = "#!/bin/sh\ntrap '' TERM\nfor p in $(cat ran); do kill -0 $p && echo $p >> both; done\n\
                      echo $$ >> ran\nwhile :; do sleep 1; done\n";
        std::fs::write(folder.join("ran"), "").unwrap();
        std::fs::write(folder.join("agent"), script).unwrap();
        std::fs::set_permissions(folder.join("agent"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = AgentConfig { command: vec!["./agent".into()], mode: None, ask_mode: None };
        // Two that share a program.
        let agents = ["one", "two"].map(|a| (a.to_owned(), config.clone())).to_vec();
        let (tx, mut found) = unbounded_channel();
        let (limit, pause) = (Duration::from_millis(700), Duration::from_millis(50));
        let asking = tokio::spawn(keep_asking(agents, folder.clone(), tx, limit, (pause, pause)));
        for name in ["one", "two", "one", "two"] {
            assert_eq!(soon(found.recv()).await, Some((name.to_owned(), Vec::new())));
        }
        asking.abort();
        _ = asking.await;
        let ran = std::fs::read_to_string(folder.join("ran")).unwrap();
        assert!(ran.lines().count() >= 4, "{ran}");
        assert!(!folder.join("both").exists(), "two ran at once");
        let alive = |pid: &str| {
            std::process::Command::new("kill").args(["-0", pid]).output().is_ok_and(|out| out.status.success())
        };
        let start = std::time::Instant::now();
        while ran.lines().any(alive) {
            assert!(start.elapsed() < Duration::from_secs(3), "one still runs");
            sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_named_at_the_start_is_looked_for_with_a_limit() {
        let mut screen = Terminal::new(TestBackend::new(80, 5)).unwrap();
        let (keys, mut input) = unbounded_channel();
        let (tx, found) = unbounded_channel();
        let mut m = models(&[]);
        m.found = found;
        m.waiting = ["claude", "gemini"].map(String::from).into();
        tx.send(("claude".into(), list(&[("claude", "opus", "Opus")]))).unwrap();
        let short = Duration::from_millis(100);
        let model = crate::look_up(&mut screen, &mut input, "claude/opus", &mut m, short).await.unwrap();
        assert_eq!(model.unwrap().id, "opus", "no need to wait for the others");
        assert_eq!(m.waiting.len(), 1);
        let why = crate::look_up(&mut screen, &mut input, "son\u{1b}[2Jnet", &mut m, short).await.unwrap_err();
        assert!(why.to_string().starts_with("No agent or model called \"sonnet\""), "{why}");
        let shown: String = screen.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(shown.contains("Looking for sonnet. Asking gemini"), "{shown}");
        let model = crate::look_up(&mut screen, &mut input, "opus", &mut m, short).await.unwrap();
        assert_eq!(model.unwrap().agent, "claude", "the other has had its time");

        keys.send(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))).unwrap();
        let quit = soon(crate::look_up(&mut screen, &mut input, "opus", &mut m, LIMIT)).await.unwrap();
        assert_eq!(quit, None);
        tx.send(("gemini".into(), list(&[("gemini", "opus", "Opus")]))).unwrap();
        let why = soon(crate::look_up(&mut screen, &mut input, "opus", &mut m, LIMIT)).await.unwrap_err();
        assert!(why.to_string().contains("claude/opus · gemini/opus"), "{why}");
    }
}
