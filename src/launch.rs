//! Which agents a window starts with, as the command line says it and as `:reload` writes it.

use std::{
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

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
    /// The id of the model a new session starts with, instead of the agent's default.
    pub model: Option<String>,
    pub folder: PathBuf,
}

/// An agent that passed every check and is registered with the other windows.
pub type Prepared = (Launch, AgentConfig, Result<Bus, String>);

impl From<Session> for Launch {
    fn from(s: Session) -> Self {
        Self { agent: s.agent, resume: Some(s.id), name: None, model: None, folder: s.folder }
    }
}

impl Launch {
    /// `SESSION`, or `AGENT=SESSION[@FOLDER]`. With `+NAME` in place of the session, or
    /// nothing, it starts a new one, which `+MODEL` after that sets the model of. No session
    /// id or name holds a `=`, `@` or `+`, and no model id an `@/`.
    fn parse(spec: &str, agent: &str, cwd: &Path) -> Result<Self> {
        let Some((agent, rest)) = spec.split_once('=') else {
            let resume = Some(spec.into());
            return Ok(Self { agent: agent.into(), resume, name: None, model: None, folder: cwd.into() });
        };
        // The folder starts with a `/`, and a model's id may hold an `@`.
        let at = rest.find("@/").or_else(|| rest.find('@').filter(|_| !rest.starts_with('+')));
        let (what, folder) = at.map_or((rest, cwd), |at| (&rest[..at], Path::new(&rest[at + 1..])));
        let (resume, name, model) = match what.strip_prefix('+').map(|new| (new, new.split_once('+'))) {
            Some((_, Some((name, model)))) => {
                (None, Some(name.to_owned()).filter(|n| !n.is_empty()), Some(model.to_owned()))
            }
            Some((name, None)) => (None, Some(name.to_owned()), None),
            None => (Some(what.to_owned()).filter(|id| !id.is_empty()), None, None),
        };
        name.as_deref().map_or(Ok(()), bus::valid_name)?;
        ensure!(resume.as_deref().is_none_or(valid_id), "\"{}\" isn't a session id", one_line(what));
        ensure!(folder.is_absolute(), "\"{}\" isn't a full path", one_line(&folder.to_string_lossy()));
        Ok(Self { agent: agent.into(), resume, name, model, folder: folder.into() })
    }

    fn spec(&self, cwd: &Path) -> String {
        let new = match (&self.name, &self.model) {
            (name, Some(model)) => format!("+{}+{model}", name.as_deref().unwrap_or_default()),
            (Some(name), None) => format!("+{name}"),
            (None, None) => String::new(),
        };
        let what = self.resume.clone().unwrap_or(new);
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

    /// Whether its session can be opened now. A new one always can.
    fn check(&self, store: &Path) -> Result<()> {
        let Some(id) = &self.resume else { return Ok(()) };
        let (agent, folder) = (self.agent.clone(), self.folder.clone());
        picker::check(&Session { agent, id: id.clone(), title: String::new(), folder, updated: 0 }, store)
    }

    /// Register with the other windows. Without the store the agent still runs, but a session
    /// that is open is refused. May wait for git and the store, so keep it off the UI thread.
    pub fn prepare(self, config: AgentConfig, store: &Path) -> Result<Prepared> {
        self.check(store)?;
        let (name, resume) = (self.name.as_deref(), self.resume.as_deref());
        let bus = Bus::join(store, bus::project(&self.folder), &self.agent, name, resume);
        if bus.is_err() {
            // Another window may have opened it since it was checked.
            self.check(store)?;
        }
        Ok((self, config, bus.map_err(|e| e.to_string())))
    }

    /// `prepare` for what is asked of a running window. A name asked for is part of the
    /// request, so an agent that can't have it doesn't start.
    pub fn prepare_asked(self, config: AgentConfig, store: &Path) -> Result<Prepared> {
        let ready = self.prepare(config, store)?;
        if let (Some(_), Err(e)) = (&ready.0.name, &ready.2) {
            bail!("Couldn't do that: {e}");
        }
        Ok(ready)
    }
}

/// `prepare` for everything a window starts with, or nothing if one session can't be opened.
/// Gives whoever still has one open until `limit` to let go of it.
pub fn prepare_all(list: Vec<(Launch, AgentConfig)>, store: &Path, limit: Duration) -> Result<Vec<Prepared>> {
    let start = Instant::now();
    let check = |launch: &Launch| {
        let id = launch.resume.as_deref().unwrap_or_default();
        launch.check(store).with_context(|| format!("Can't resume {}", one_line(id)))
    };
    // All are checked before any is registered, so a refusal leaves nothing looking open.
    while let Err(e) = list.iter().try_for_each(|(launch, _)| check(launch)) {
        if start.elapsed() >= limit {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    list.into_iter().map(|(launch, config)| launch.prepare(config, store)).collect()
}

/// What the user can paste in any folder to pick up a session. `None` if its id can't be in a command.
pub fn resume_command(agent: &str, id: &str, folder: &Path) -> Option<String> {
    let (folder, agent) = (quote(folder.as_os_str().as_bytes()), quote(agent.as_bytes()));
    valid_id(id).then(|| format!("cd -- {folder} && booth {agent} --resume {id}"))
}

/// One word for bash or zsh that means exactly these bytes, and looks the same on screen.
fn quote(bytes: &[u8]) -> String {
    match str::from_utf8(bytes) {
        Ok(text) if !text.is_empty() && bytes.iter().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b)) => {
            text.to_owned()
        }
        // Cleaning it for the screen would change nothing.
        Ok(text) if !text.is_empty() && one_line(text) == text => format!("'{}'", text.replace('\'', r"'\''")),
        _ => {
            let byte = |b: &u8| match b {
                b'!'..=b'~' if !b"'\\!".contains(b) => char::from(*b).to_string(),
                _ => format!("\\{b:03o}"),
            };
            format!("$'{}'", bytes.iter().map(byte).collect::<String>())
        }
    }
}

/// What the command line asks for: the agents in order, and which of them to show.
/// `None` if the user has yet to choose: a session after a bare `--resume`, else an agent.
pub fn read(
    agent: Option<&str>,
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
    let unnamed = agent.is_none() && resume.is_empty();
    // A session without an agent has always been Claude's.
    let agent = agent.unwrap_or("claude");
    let mut list = resume.iter().map(|spec| Launch::parse(spec, agent, cwd)).collect::<Result<Vec<_>>>()?;
    if list.is_empty() {
        list.push(Launch { agent: agent.into(), resume: None, name: None, model: None, folder: cwd.into() });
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
    let shown = shown.context("--show is the number of an agent to show, from 1")?;
    Ok((!unnamed).then_some((list, shown)))
}

/// The arguments `read` turns back into this, for a booth started in the folder of the one shown.
pub fn write(list: &[Launch], shown: usize) -> Result<Vec<String>> {
    let cwd = &list[shown].folder;
    if let [one] = list
        && one.model.is_none()
    {
        let (flag, value) = if one.resume.is_some() { ("--resume", &one.resume) } else { ("--name", &one.name) };
        let mut args = vec![one.agent.clone()];
        args.extend(value.iter().flat_map(|v| [flag.to_owned(), v.clone()]));
        return Ok(args);
    }
    let specs: Vec<String> = list.iter().map(|l| l.spec(cwd)).collect();
    // Odd agent or folder names could read back as something else.
    let same = read(None, &specs, None, Some(shown + 1), cwd)?;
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
            model: None,
            folder: folder.into(),
        }
    }

    fn cli(args: &[&str]) -> Result<Option<(Vec<Launch>, usize)>> {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from([&["booth"], args].concat())?;
        read(cli.agent.as_deref(), &cli.resume, cli.name.as_deref(), cli.show, Path::new("/here"))
    }

    #[test]
    fn command_lines_for_one_agent_still_mean_the_same() {
        let one = |l: Launch| Some((vec![l], 0));
        assert_eq!(cli(&["claude"]).unwrap(), one(launch("claude", None, None, "/here")));
        for choose in [&[][..], &["--name", "helper"], &["--resume"], &["--resume", "--name", "helper"]] {
            assert_eq!(cli(choose).unwrap(), None, "choose from a list: {choose:?}");
        }
        assert_eq!(cli(&["--resume", "a"]).unwrap(), one(launch("claude", Some("a"), None, "/here")));
        assert_eq!(cli(&["--resume", "gemini=a"]).unwrap(), one(launch("gemini", Some("a"), None, "/here")));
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
        let on = |model: &str, launch| Launch { model: Some(model.into()), ..launch };
        let list = [
            launch("claude", Some("a:1"), None, "/here"),
            on("opus[1m]", launch("claude", None, None, "/here")),
            on("x/y+z@2026=1 (High)", launch("gemini", None, Some("critic"), "/there")),
            launch("gemini", None, Some("helper"), "/here"),
            launch("my agent", None, None, "/a=b@c d"),
            launch("gemini", Some("a:1"), None, "/else where"),
        ];
        for shown in 0..list.len() {
            let args = write(&list, shown).unwrap();
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let cli = <crate::Cli as clap::Parser>::parse_from([&["booth"], &args[..]].concat());
            let back = read(cli.agent.as_deref(), &cli.resume, None, cli.show, &list[shown].folder).unwrap();
            assert_eq!(back, Some((list.to_vec(), shown)), "{args:?}");
        }
        for one in [launch("claude", None, Some("x"), "/here"), on("a@b", launch("claude", None, None, "/here"))] {
            let args = write(std::slice::from_ref(&one), 0).unwrap();
            assert_eq!(cli(&args.iter().map(String::as_str).collect::<Vec<_>>()).unwrap(), Some((vec![one], 0)));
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
    fn a_resume_command_goes_to_its_folder_and_runs_nothing_else() {
        let room = tempfile::tempdir().unwrap();
        let root = room.path().canonicalize().unwrap();
        // What a shell makes of some code, run where a stray program would leave a mark.
        let shell = |shell: &str, code: &str| {
            let mut command = std::process::Command::new(shell);
            let out = command.args(["-c", code]).current_dir(&root).output().unwrap();
            assert!(out.status.success(), "{shell}: {code}\n{}", String::from_utf8_lossy(&out.stderr));
            out.stdout
        };
        let names = [
            "plain",
            "two words",
            "two  spaces ",
            "it's \"quoted\" \\ `touch ran`",
            "$(touch ran) ${HOME} ; touch ran & * ? ~ !x #",
            "line\ntouch ran\n",
            "-rf",
            "-",
            "''",
            "日本\u{202e}語\u{1b}]0;OWNED\u{7}",
        ];
        for name in names {
            let folder = root.join(name);
            std::fs::create_dir(&folder).unwrap();
            let command = resume_command("my agent's", "a-1", &folder).unwrap();
            assert_eq!(one_line(&command), command, "the screen shows it as it is");
            let mut wanted = folder.as_os_str().as_bytes().to_vec();
            wanted.extend(b"\0my agent's\0--resume\0a-1\0");
            for sh in ["/bin/bash", "/bin/zsh"] {
                let ran = shell(sh, &format!("booth() {{ printf '%s\\0' \"$PWD\" \"$@\"; }}\n{command}"));
                assert_eq!(String::from_utf8_lossy(&ran), String::from_utf8_lossy(&wanted), "{sh}: {command}");
            }
        }
        for bytes in [&b"-x"[..], b"", b"\xff'\\\x01\n", b"~", b"=x"] {
            for sh in ["/bin/bash", "/bin/zsh"] {
                assert_eq!(shell(sh, &format!("printf %s {}", quote(bytes))), bytes, "{sh}: {}", quote(bytes));
            }
        }
        assert!(!root.join("ran").exists());
        assert_eq!(
            resume_command("claude", "a", Path::new("/x/y-1")).unwrap(),
            "cd -- /x/y-1 && booth claude --resume a"
        );
        assert_eq!(resume_command("claude", "a; rm", Path::new("/x")), None);
    }

    #[test]
    fn a_name_asked_for_is_had_or_nothing_starts() {
        let room = tempfile::tempdir().unwrap();
        let (store, folder) = (room.path().join("booth.db"), room.path().to_str().unwrap());
        let open = |name| {
            let config = AgentConfig { command: vec!["x".into()], mode: None, ask_mode: None };
            launch("mock", None, name, folder).prepare_asked(config, &store)
        };
        let first = open(Some("reviewer")).unwrap().2.unwrap();
        assert_eq!(first.name, "reviewer");
        assert_eq!(
            open(Some("reviewer")).err().unwrap().to_string(),
            "Couldn't do that: another open agent here is already called \"reviewer\""
        );
        assert!(open(Some("\u{1b}[2J")).is_err());
        assert!(Bus::by_key(&store, &first.key).is_ok_and(|b| b.name == "reviewer"), "it keeps its name");
        assert_eq!(open(None).unwrap().2.unwrap().name, "mock", "the default, and no refused one left behind");
        assert_eq!(open(None).unwrap().2.unwrap().name, "mock-2");
    }

    #[test]
    fn an_open_session_is_refused_and_a_replaced_agent_hands_over_its_name() {
        let room = tempfile::tempdir().unwrap();
        let (store, folder) = (room.path().join("booth.db"), room.path().to_str().unwrap());
        let config = || AgentConfig { command: vec!["x".into()], mode: None, ask_mode: None };
        let open = |resume| launch("mock", resume, None, folder).prepare(config(), &store);
        let first = open(None).unwrap().2.unwrap();
        first.ready("s1").unwrap();
        assert!(open(Some("s1")).err().unwrap().to_string().contains("already open"));

        let mut second = open(Some("s2")).unwrap().2.unwrap();
        let mut third = open(Some("s3")).unwrap().2.unwrap();
        assert_eq!((first.name.as_str(), second.name.as_str()), ("mock", "mock-2"), "both may stay");
        second.replace(&first).unwrap();
        assert_eq!(second.name, "mock");
        assert!(Bus::is_open(&store, "mock", "s1").unwrap(), "its agent hasn't exited yet");
        assert_eq!(open(None).unwrap().2.unwrap().name, "mock-2", "a default name of its own");
        // One that has a name of its own is left alone.
        let mut helper = launch("mock", None, Some("helper"), folder).prepare(config(), &store).unwrap().2.unwrap();
        helper.replace(&second).unwrap();
        assert_eq!(helper.name, "helper");
        second.rename("critic").unwrap();
        third.replace(&second).unwrap();
        assert_eq!(third.name, "mock-3", "and so is the user's name for the one replaced");
    }

    /// Another window can open the session at any moment while this one starts it.
    #[test]
    fn a_session_opened_elsewhere_after_the_first_check_is_refused_too() {
        let room = tempfile::tempdir().unwrap();
        let (store, folder) = (room.path().join("booth.db"), room.path().to_str().unwrap());
        let open = || {
            let config = AgentConfig { command: vec!["x".into()], mode: None, ask_mode: None };
            launch("mock", Some("held"), None, folder).prepare(config, &store)
        };
        open().unwrap().2.unwrap();
        let other = rusqlite::Connection::open(&store).unwrap();
        other.busy_timeout(Duration::from_secs(5)).unwrap();
        let seen = |at: i64| _ = other.execute("UPDATE sessions SET seen = ?1", [at]).unwrap();
        for round in 0..150 {
            seen(0);
            let opened = std::thread::scope(|s| {
                let opening = s.spawn(open);
                std::thread::sleep(Duration::from_micros(round % 30 * 100));
                seen(bus::now());
                opening.join().unwrap()
            });
            // Refused, or here first. Never started beside the other.
            assert!(opened.is_err() || opened.is_ok_and(|(.., bus)| bus.is_ok()), "round {round}");
        }
    }

    #[test]
    fn a_session_open_in_another_window_is_refused_once_it_had_time_to_close() {
        let room = tempfile::tempdir().unwrap();
        let (store, folder) = (room.path().join("booth.db"), room.path().to_str().unwrap());
        let config = || AgentConfig { command: vec!["x".into()], mode: None, ask_mode: None };
        let list = || ["free", "held"].map(|id| (launch("mock", Some(id), None, folder), config())).to_vec();
        let other = launch("mock", Some("held"), None, folder).prepare(config(), &store).unwrap().2.unwrap();
        let start = Instant::now();
        let refused = prepare_all(list(), &store, Duration::ZERO).err().expect("it's open");
        assert!(start.elapsed() < Duration::from_secs(2), "only a reload waits");
        assert_eq!(format!("{refused:#}"), "Can't resume held: This session is already open in another window");
        assert!(prepare_all(list(), &store, Duration::from_millis(300)).is_err(), "still open");
        assert!(!Bus::is_open(&store, "mock", "free").unwrap(), "a refusal opens nothing");

        let closes = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            other.leave().unwrap();
        });
        assert_eq!(prepare_all(list(), &store, bus::LET_GO).unwrap().len(), 2);
        closes.join().unwrap();
        assert!(<crate::Cli as clap::Parser>::parse_from(["booth", "mock", "--resume", "a", "--reload"]).reload);
    }
}
