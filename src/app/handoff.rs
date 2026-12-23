//! `:handoff <name>`, and the context line a new session starts with.

use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    process::Command,
    sync::mpsc::{self, TryRecvError},
    time::Instant,
};

use agent_client_protocol::v1::schema::StopReason;

use super::{App, CONFIRM, State};
use crate::{
    agent::ToAgent,
    bus,
    text::{clean, one_line},
    transcript::Item,
};

const ASK: &str = "Write a handoff for another agent that hasn't seen this conversation: the goal, what is done, \
    what is left, the files involved and anything that would surprise them. Reply with the handoff only, under 12 KB. \
    Don't send it yourself; booth will.";
const CUT: &str = "\n[cut to fit the size limit]";
/// How much the stand-in for a summary takes; together they stay under the message limit.
const PROMPTS: usize = 5;
const PROMPT_BYTES: usize = 2 * 1024;
const FILES_BYTES: usize = 4 * 1024;

pub(super) enum Handoff {
    /// The agent is writing the summary, after this transcript entry.
    Asked { to: String, from: usize },
    /// The agent can't, so git is listing changes for booth's own version.
    Gathering { to: String, upto: usize, files: mpsc::Receiver<String> },
}

impl App {
    pub(super) fn send_context(&mut self) {
        if let Some(context) = self.context.take() {
            self.transcript.push(Item::Notice(clean(&format!(
                "The context from your config goes with the first prompt:\n{context}"
            ))));
            self.send(ToAgent::Context(context));
        }
    }

    pub(super) fn handoff_command(&mut self, to: &str) {
        if to.is_empty() {
            return self.say("Use :handoff and an agent's name");
        }
        let Some(bus) = &self.bus else { return self.say("Messages between agents are off") };
        if to == bus.name {
            return self.say("That's this agent");
        }
        // Also keeps anything odd out of the command suggested below.
        if let Err(e) = bus::valid_name(to) {
            return self.say(&format!("Couldn't hand off: {e}"));
        }
        match bus.find_agent(to) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return self.transcript.push(Item::Notice(format!(
                    "No agent here is called {to}. Open one in another terminal in this project, then try again:\n\
                     booth claude --name {to}"
                )));
            }
            Err(e) => return self.say(&format!("Couldn't hand off: {e}")),
        }
        let from = self.transcript.len();
        // Some can't be stopped, and may never say that they are done.
        let agreed = self.handoff_warned.take().filter(|(_, since)| since.elapsed() < CONFIRM);
        let working: Vec<usize> =
            (0..self.children.len()).filter(|i| self.children[*i].state == State::Working).collect();
        let agreed = agreed.is_some_and(|(about, _)| working.iter().all(|i| about.contains(i)));
        match self.state {
            // A summary written now would miss what they find.
            State::Idle if !working.is_empty() && !agreed => {
                self.handoff_warned = Some((working, Instant::now()));
                self.say("Wait for its subagents to finish, or :handoff again within 5 seconds");
            }
            // A message the agent hasn't confirmed goes first.
            State::Idle if self.steering.sent.is_none() => {
                // Not the user's words, so nothing in them is looked up as a file.
                self.start_turn(ASK.into(), vec![ASK.into()]);
                self.handoff = Some(Handoff::Asked { to: to.into(), from });
            }
            State::Gone => self.gather(to.into(), from),
            _ => self.say("Wait for the agent to finish, or press esc first"),
        }
    }

    pub(super) fn handoff_turn(&mut self, result: &Result<StopReason, String>) {
        let Some(Handoff::Asked { to, from }) = self.handoff.take_if(|h| matches!(h, Handoff::Asked { .. })) else {
            return;
        };
        if matches!(result, Ok(StopReason::Cancelled)) {
            return self.transcript.push(Item::Notice("Handoff stopped; nothing was sent.".into()));
        }
        let said: Vec<&str> = self
            .transcript
            .items()
            .skip(from)
            .filter_map(|i| match i {
                Item::Agent(t) => Some(t.trim()),
                _ => None,
            })
            .collect();
        let summary = said.join("\n\n");
        if matches!(result, Err(_) | Ok(StopReason::Refusal)) || summary.trim().is_empty() {
            return self.gather(to, from);
        }
        let short = if matches!(result, Ok(StopReason::MaxTokens)) { "\n[the reply hit the length limit]" } else { "" };
        let body = format!("Handoff from {}:\n\n{summary}{short}", self.name());
        self.deliver(&to, &body);
    }

    /// The user stopped the turn, so they don't want it sent.
    pub(super) fn handoff_stop(&mut self) {
        if self.handoff.take_if(|h| matches!(h, Handoff::Asked { .. })).is_some() {
            self.transcript.push(Item::Notice("Handoff stopped; nothing was sent.".into()));
        }
    }

    pub(super) fn handoff_gone(&mut self) {
        if let Some(Handoff::Asked { to, from }) = self.handoff.take_if(|h| matches!(h, Handoff::Asked { .. })) {
            self.gather(to, from);
        }
    }

    /// git can be slow, so it gets a thread; `handoff_step` picks up its answer.
    fn gather(&mut self, to: String, upto: usize) {
        let (tx, files) = mpsc::channel();
        let cwd = self.cwd.clone();
        std::thread::spawn(move || _ = tx.send(changed_files(&cwd)));
        self.handoff = Some(Handoff::Gathering { to, upto, files });
        self.say("The agent can't write a summary, so sending what booth has...");
    }

    pub(super) fn handoff_step(&mut self) {
        let Some(Handoff::Gathering { to, upto, files }) = &self.handoff else { return };
        let files = match files.try_recv() {
            Ok(files) => files,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => "unknown".into(),
        };
        let (to, upto) = (to.clone(), *upto);
        self.handoff = None;
        let mut prompts: Vec<String> = self
            .transcript
            .items()
            .take(upto)
            .filter_map(|i| match i {
                Item::User(t) if t != ASK => Some(cut(t, PROMPT_BYTES)),
                _ => None,
            })
            .collect();
        prompts.drain(..prompts.len().saturating_sub(PROMPTS));
        let session = self.session.as_deref().map_or_else(|| "none".into(), one_line);
        let body = format!(
            "Handoff from {}. It couldn't write a summary, so this is what booth knows.\n\
             Agent: {} · session id: {session}\n\n\
             Changed files (git status):\n{files}\n\n\
             The user's recent prompts, oldest first:\n\n{}",
            self.name(),
            self.agent,
            if prompts.is_empty() { "none".into() } else { prompts.join("\n---\n") },
        );
        self.deliver(&to, &body);
    }

    /// Send as this window's own session and show exactly what went.
    fn deliver(&mut self, to: &str, body: &str) {
        let Some(bus) = &mut self.bus else { return };
        let body = clean(body);
        let sent = cut(&body, bus::BODY_LIMIT);
        let open = matches!(bus.find_agent(to), Ok(Some(true)));
        // The user asked for this, so it starts a thread of its own and isn't held back.
        let result = bus.user_spoke().and_then(|()| bus.send(to, "task", &sent, None));
        self.transcript.push(match result {
            Ok(_) => {
                let closed = if open { "" } else { ", which is closed and gets it when reopened" };
                let short = if sent == body { "" } else { ", cut to fit the 16 KB limit" };
                Item::Notice(format!("✉ Handoff sent to {to}{closed}{short}:\n\n{sent}"))
            }
            Err(e) => Item::Error(format!("Couldn't send the handoff: {e}. Run :handoff {to} to try again.")),
        });
    }
}

/// At most `limit` bytes of `text`, marked if any of it was left off.
fn cut(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit.saturating_sub(CUT.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CUT}", &text[..end])
}

/// Names only. Programs the repository's settings name stay off: its file system monitor,
/// its filters, and those of submodules, which are only checked for a different commit.
/// A file a filter changes, as Git LFS does, may be listed although it's the same.
fn changed_files(cwd: &Path) -> String {
    let status = || {
        let args = ["config", "--null", "--name-only", "--get-regexp", r"^filter\."];
        let filters = Command::new("git").args(args).current_dir(cwd).output().ok()?;
        // 1 means there are none.
        if !matches!(filters.status.code(), Some(0 | 1)) {
            return None;
        }
        let mut git = Command::new("git");
        let mut count = 0;
        for key in filters.stdout.split(|b| *b == 0).filter(|k| !k.is_empty()) {
            // Empty means no program, and not required. A name may hold a `=`, which `-c` would split at.
            git.env(format!("GIT_CONFIG_KEY_{count}"), OsStr::from_bytes(key));
            git.env(format!("GIT_CONFIG_VALUE_{count}"), "");
            count += 1;
        }
        git.env("GIT_CONFIG_COUNT", count.to_string())
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false"])
            .args(["status", "--porcelain", "--ignore-submodules=dirty"])
            .current_dir(cwd)
            .output()
            .ok()
    };
    match status() {
        Some(o) if o.status.success() => {
            let list = clean(&String::from_utf8_lossy(&o.stdout));
            if list.is_empty() { "none".into() } else { cut(list.trim_end(), FILES_BYTES) }
        }
        _ => "unknown (git status failed)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_changes_never_runs_the_repositorys_monitor() {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git").args(args).current_dir(repo.path()).status().unwrap().success())
        };
        git(&["init", "-q"]);
        git(&["config", "core.fsmonitor", "touch monitor-ran; false"]);
        assert_eq!(changed_files(repo.path()), "none");
        assert!(!repo.path().join("monitor-ran").exists());
    }

    #[test]
    fn listing_changes_never_runs_the_repositorys_filters() {
        let room = tempfile::tempdir().unwrap();
        let (repo, marker) = (room.path().join("repo"), room.path().join("ran"));
        let sub = repo.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let git = |folder: &Path, args: &[&str]| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "advice.addEmbeddedRepo=false"];
            assert!(Command::new("git").args(who).args(args).current_dir(folder).status().unwrap().success());
        };
        let program = format!("touch '{}'; cat", marker.display());
        let write = |folder: &Path, text: &str| {
            for name in ["a.clean", "b.process"] {
                std::fs::write(folder.join(name), text).unwrap();
            }
        };
        for folder in [&sub, &repo] {
            git(folder, &["init", "-q"]);
            write(folder, "old");
            std::fs::write(folder.join(".gitattributes"), "*.clean filter=a=b\n*.process filter=p\n").unwrap();
            git(folder, &["add", "."]);
            git(folder, &["commit", "-qm", "x"]);
            git(folder, &["config", "filter.a=b.clean", &program]);
            git(folder, &["config", "filter.a=b.required", "true"]);
            git(folder, &["config", "filter.p.process", &program]);
            // The same size, so git has to read them to compare.
            write(folder, "new");
        }
        assert_eq!(changed_files(&repo), " M a.clean\n M b.process");
        assert!(!marker.exists());
        Command::new("git").arg("status").current_dir(&repo).output().unwrap();
        assert!(marker.exists(), "the filters do run without this");
    }
}
