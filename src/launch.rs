//! Which agents a window starts with, as the command line says it and as `:reload` writes it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::{
    bus::{self, Bus},
    config::{self, AgentConfig},
    history::{Session, valid_id},
    picker,
    text::one_line,
};

/// One agent to start.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    pub agent: String,
    pub resume: Option<String>,
    /// What to call it, instead of the name it had or a default one.
    pub name: Option<String>,
    pub folder: PathBuf,
}

/// An agent that passed every check and is registered with the other windows.
pub type Prepared = (Launch, AgentConfig, Result<Bus, String>);

impl From<Session> for Launch {
    fn from(s: Session) -> Self {
        Self { agent: s.agent, resume: Some(s.id), name: None, folder: s.folder }
    }
}

impl Launch {
    /// `SESSION`, or `AGENT=SESSION[@FOLDER]`. With `+NAME` in place of the session, or
    /// nothing, it starts a new one. No session id or name holds a `=`, `@` or `+`.
    fn parse(spec: &str, agent: &str, cwd: &Path) -> Result<Self> {
        let Some((agent, rest)) = spec.split_once('=') else {
            return Ok(Self { agent: agent.into(), resume: Some(spec.into()), name: None, folder: cwd.into() });
        };
        let (what, folder) = rest.split_once('@').map_or((rest, cwd), |(what, folder)| (what, Path::new(folder)));
        let (resume, name) = match what.strip_prefix('+') {
            Some(name) => (None, Some(name.to_owned())),
            None => (Some(what.to_owned()).filter(|id| !id.is_empty()), None),
        };
        name.as_deref().map_or(Ok(()), bus::valid_name)?;
        ensure!(resume.as_deref().is_none_or(valid_id), "\"{}\" isn't a session id", one_line(what));
        ensure!(folder.is_absolute(), "\"{}\" isn't a full path", one_line(&folder.to_string_lossy()));
        Ok(Self { agent: agent.into(), resume, name, folder: folder.into() })
    }

    fn spec(&self, cwd: &Path) -> String {
        let name = self.name.as_ref().map(|n| format!("+{n}"));
        let what = self.resume.clone().or(name).unwrap_or_default();
        let folder = if self.folder == cwd { String::new() } else { format!("@{}", self.folder.display()) };
        format!("{}={what}{folder}", self.agent)
    }

    /// The program to run, if it can start. Nothing the user typed is ever run.
    pub fn config(&self) -> Result<AgentConfig> {
        let config = config::agent(&self.agent)?;
        ensure!(self.folder.is_dir(), "Its folder is gone: {}", one_line(&self.folder.to_string_lossy()));
        let program = &config.command[0];
        ensure!(
            config::installed(program, &self.folder),
            "Can't find {}, the program for \"{}\". Install it, or correct its command in config.toml.",
            one_line(program),
            one_line(&self.agent)
        );
        Ok(config)
    }

    /// Register with the other windows, in place of the session with the key `old` if there is one.
    /// Without the store the agent still runs, but a `picked` session that is open is refused.
    /// May wait for git and the store, so keep it off the UI thread.
    pub fn prepare(self, config: AgentConfig, store: &Path, picked: bool, old: Option<&str>) -> Result<Prepared> {
        let check = || match &self.resume {
            Some(id) if picked => {
                let (agent, folder) = (self.agent.clone(), self.folder.clone());
                picker::check(&Session { agent, id: id.clone(), title: String::new(), folder, updated: 0 }, store)
            }
            _ => Ok(()),
        };
        check()?;
        let (name, resume) = (self.name.as_deref(), self.resume.as_deref());
        let bus = Bus::take_over(store, bus::project(&self.folder), &self.agent, name, resume, old);
        if bus.is_err() {
            // Another window may have opened it since it was checked.
            check()?;
        }
        Ok((self, config, bus.map_err(|e| e.to_string())))
    }
}

/// What the command line asks for: the agents in order, and which of them to show.
/// `None` if the user has yet to choose a session.
pub fn read(
    agent: &str,
    resume: &[String],
    name: Option<&str>,
    show: Option<usize>,
    cwd: &Path,
) -> Result<Option<(Vec<Launch>, usize)>> {
    if let Some(name) = name {
        bus::valid_name(name)?;
    }
    if resume == [""] {
        return Ok(None);
    }
    ensure!(!resume.iter().any(String::is_empty), "With several sessions, --resume needs an id for each");
    let mut list = resume.iter().map(|spec| Launch::parse(spec, agent, cwd)).collect::<Result<Vec<_>>>()?;
    if list.is_empty() {
        list.push(Launch { agent: agent.into(), resume: None, name: None, folder: cwd.into() });
    }
    if let Some(name) = name {
        ensure!(list.len() == 1, "--name is for one agent. With several, use :name in each");
        list[0].name = Some(name.into());
    }
    for (i, one) in list.iter().enumerate() {
        let twice = list[..i].iter().any(|l| l.resume.is_some() && (&l.agent, &l.resume) == (&one.agent, &one.resume));
        ensure!(!twice, "The same session is listed twice");
    }
    let shown = show.unwrap_or(1).checked_sub(1).filter(|i| *i < list.len());
    Ok(Some((list, shown.context("--show is the number of an agent to show, from 1")?)))
}

/// The arguments `read` turns back into this, for a booth started in the folder of the one shown.
pub fn write(list: &[Launch], shown: usize) -> Result<Vec<String>> {
    let cwd = &list[shown].folder;
    if let [one] = list {
        let (flag, value) = if one.resume.is_some() { ("--resume", &one.resume) } else { ("--name", &one.name) };
        let mut args = vec![one.agent.clone()];
        args.extend(value.iter().flat_map(|v| [flag.to_owned(), v.clone()]));
        return Ok(args);
    }
    let specs: Vec<String> = list.iter().map(|l| l.spec(cwd)).collect();
    // Odd agent or folder names could read back as something else.
    let same = read("", &specs, None, Some(shown + 1), cwd)?;
    ensure!(same.is_some_and(|s| s.0 == list), "An agent or folder has a name booth can't pass on");
    Ok(specs.into_iter().map(|s| format!("--resume={s}")).chain([format!("--show={}", shown + 1)]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(agent: &str, resume: Option<&str>, name: Option<&str>, folder: &str) -> Launch {
        Launch {
            agent: agent.into(),
            resume: resume.map(Into::into),
            name: name.map(Into::into),
            folder: folder.into(),
        }
    }

    fn cli(args: &[&str]) -> Result<Option<(Vec<Launch>, usize)>> {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from([&["booth"], args].concat())?;
        read(&cli.agent, &cli.resume, cli.name.as_deref(), cli.show, Path::new("/here"))
    }

    #[test]
    fn command_lines_for_one_agent_still_mean_the_same() {
        let one = |l: Launch| Some((vec![l], 0));
        assert_eq!(cli(&[]).unwrap(), one(launch("claude", None, None, "/here")));
        assert_eq!(cli(&["gemini", "--name", "helper"]).unwrap(), one(launch("gemini", None, Some("helper"), "/here")));
        assert_eq!(cli(&["gemini", "--resume", "a-1"]).unwrap(), one(launch("gemini", Some("a-1"), None, "/here")));
        assert_eq!(
            cli(&["--resume", "a", "--name", "x"]).unwrap(),
            one(launch("claude", Some("a"), Some("x"), "/here"))
        );
        assert_eq!(cli(&["gemini", "--resume"]).unwrap(), None, "choose from a list");
    }

    #[test]
    fn several_agents_survive_a_reload_in_order() {
        let list = [
            launch("claude", Some("a:1"), None, "/here"),
            launch("gemini", None, Some("helper"), "/here"),
            launch("my agent", None, None, "/a=b@c d"),
            launch("gemini", Some("a:1"), None, "/else where"),
        ];
        for shown in 0..list.len() {
            let args = write(&list, shown).unwrap();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let cli = <crate::Cli as clap::Parser>::parse_from([&["booth"], &args[..]].concat());
            let back = read(&cli.agent, &cli.resume, None, cli.show, &list[shown].folder).unwrap();
            assert_eq!(back, Some((list.to_vec(), shown)), "{args:?}");
        }
        let mixed = cli(&["claude", "--resume", "a", "--resume", "gemini=b"]).unwrap().unwrap().0;
        assert_eq!(mixed, [launch("claude", Some("a"), None, "/here"), launch("gemini", Some("b"), None, "/here")]);
    }

    #[test]
    fn what_cannot_be_opened_as_written_is_refused() {
        for bad in [
            &["--resume", "a", "--resume", "a"][..],
            &["--resume", "a", "--resume", "claude=a"],
            &["--resume", "a", "--resume"],
            &["--resume", "a", "--resume", "b", "--name", "x"],
            &["--resume", "gemini=-rf", "--resume", "b"],
            &["--resume", "gemini=a b"],
            &["--resume", "gemini=+Bad Name"],
            &["--resume", "gemini=a@there"],
            &["--name", "Bad Name"],
            &["--show", "2"],
            &["--show", "0"],
        ] {
            assert!(cli(bad).is_err(), "{bad:?}");
        }
        let odd = launch("a=b", Some("x"), None, "/here");
        assert!(write(&[odd, launch("claude", None, None, "/here")], 1).is_err());
    }

    #[test]
    fn an_open_session_is_refused_and_a_replaced_agent_hands_over_its_name() {
        let room = tempfile::tempdir().unwrap();
        let (store, folder) = (room.path().join("booth.db"), room.path().to_str().unwrap());
        let config = || AgentConfig { command: vec!["x".into()], mode: None };
        let open =
            |resume, old: Option<&str>| launch("mock", resume, None, folder).prepare(config(), &store, true, old);
        let first = open(None, None).unwrap().2.unwrap();
        first.ready("s1").unwrap();
        assert!(open(Some("s1"), None).err().unwrap().to_string().contains("already open"));
        // Refused at the last step, so the agent to be replaced keeps its place.
        let other = open(None, None).unwrap().2.unwrap();
        other.ready("s3").unwrap();
        let project = bus::project(room.path());
        assert!(Bus::take_over(&store, project, "mock", None, Some("s1"), Some(&other.key)).is_err());
        assert!(Bus::is_open(&store, "mock", "s3").unwrap());

        let second = open(Some("s2"), Some(&first.key)).unwrap().2.unwrap();
        assert_eq!((first.name.as_str(), second.name.as_str()), ("mock", "mock"));
        assert!(!Bus::is_open(&store, "mock", "s1").unwrap());
        assert_eq!(open(None, None).unwrap().2.unwrap().name, "mock-3", "a default name of its own");
    }
}
