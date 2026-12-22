//! The status line: which parts it shows and in what order, what the agent
//! reports about usage, and the user's own commands.

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{Meta, PromptResponse, UsageUpdate};
use anyhow::{Result, bail};
use serde::Deserialize;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::oneshot::{self, error::TryRecvError},
};

use crate::text::one_line;

const TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_BYTES: u64 = 4096;
const OUTPUT_CHARS: usize = 40;
const NAMES: [&str; 7] = ["agent", "unread", "model", "mode", "context", "usage", "folder"];
/// The plan windows Claude Code names, and what to call them.
const WINDOWS: [(&str, &str); 4] =
    [("five_hour", "5h"), ("seven_day", "week"), ("seven_day_opus", "Opus week"), ("seven_day_sonnet", "Sonnet week")];

/// One entry of `status = [...]` in config.toml.
#[derive(Deserialize, Clone)]
#[serde(untagged, deny_unknown_fields)]
pub enum Segment {
    Name(String),
    Command { command: Vec<String>, every: Option<u64> },
}

enum Item {
    Name(&'static str),
    Command(Runner),
}

pub struct Status {
    items: Vec<Item>,
    pub reported: Reported,
}

impl Default for Status {
    /// The line as it has always looked, plus usage.
    fn default() -> Self {
        Self { items: NAMES.into_iter().map(Item::Name).collect(), reported: Reported::default() }
    }
}

impl Status {
    /// What config.toml asks for, or the default line.
    pub fn load() -> Result<Self> {
        crate::config::read()?.status.map_or_else(|| Ok(Self::default()), |s| Self::new(&s))
    }

    pub fn new(segments: &[Segment]) -> Result<Self> {
        let mut items = Vec::new();
        for segment in segments {
            items.push(match segment {
                Segment::Name(n) => match NAMES.iter().find(|k| **k == n) {
                    Some(k) => Item::Name(k),
                    None => bail!("Unknown status segment \"{}\". Choose from {}.", one_line(n), NAMES.join(", ")),
                },
                Segment::Command { command, .. } if command.is_empty() => {
                    bail!("A status command in config.toml is empty.")
                }
                Segment::Command { command, every } => Item::Command(Runner::new(command.clone(), *every)),
            });
        }
        Ok(Self { items, reported: Reported::default() })
    }

    /// Collect finished commands and start any that are due. Never waits.
    /// Needs a tokio runtime only if there are commands.
    pub fn poll(&mut self) {
        for item in &mut self.items {
            if let Item::Command(r) = item {
                r.poll();
            }
        }
    }

    /// The left side of the line. `named` gives the parts the app knows.
    pub fn line(&self, named: impl Fn(&str) -> Option<String>) -> String {
        let parts: Vec<String> = self
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Name("usage") => self.reported.text(),
                Item::Name(name) => named(name),
                Item::Command(r) => Some(r.shown.clone()),
            })
            .filter(|p| !p.is_empty())
            .collect();
        parts.join(" · ")
    }
}

/// What the agent has said about usage. Only numbers are kept, so nothing
/// else in the agent's data, such as an account email, can reach the screen.
#[derive(Default)]
pub struct Reported {
    tokens: Option<u64>,
    /// Percent used and when that starts over, in Unix seconds if known, in the order of `WINDOWS`.
    plan: [Option<(u64, Option<i64>)>; WINDOWS.len()],
}

impl Reported {
    /// Plan limits, which claude-agent-acp puts in `_meta["_claude/rateLimit"]`
    /// as fractions: one window by name, and sometimes all of them.
    pub fn take_update(&mut self, u: &UsageUpdate) {
        let Some(limit) = u.meta.as_ref().and_then(|m| m.get("_claude/rateLimit")) else { return };
        for (slot, (window, _)) in self.plan.iter_mut().zip(WINDOWS) {
            let named = (limit["rateLimitType"] == window).then_some(limit);
            let number = |field: &str| {
                named.and_then(|l| l[field].as_f64()).or_else(|| limit["unifiedWindows"][window][field].as_f64())
            };
            if let Some(used) = number("utilization").filter(|n| n.is_finite() && *n >= 0.0) {
                let resets = number("resetsAt").map(|n| n as i64);
                *slot = Some(((used * 100.0).round().min(999.0) as u64, resets));
            }
        }
    }

    /// Tokens from the response's `usage`, or from `_meta.quota` for agents
    /// that only send that.
    pub fn take_response(&mut self, response: &PromptResponse) {
        let in_meta = |m: &Meta| m.get("quota")?.pointer("/token_count/totalTokens")?.as_u64();
        let tokens = response.usage.as_ref().map(|u| u.total_tokens);
        if let Some(n) = tokens.or_else(|| response.meta.as_ref().and_then(in_meta)) {
            self.tokens = Some(n);
        }
    }

    fn text(&self) -> Option<String> {
        self.text_at(crate::bus::now() / 1000)
    }

    /// Without plan windows that have started over by `now`: their numbers are out of date.
    fn text_at(&self, now: i64) -> Option<String> {
        let tokens = self.tokens.map(|n| format!("{} tokens", compact(n)));
        let plan = self.plan.iter().zip(WINDOWS).filter_map(|(plan, (_, label))| {
            let (used, _) = plan.filter(|(_, resets)| resets.is_none_or(|at| at > now))?;
            Some(format!("{label} limit {used}%"))
        });
        let parts: Vec<String> = tokens.into_iter().chain(plan).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

fn compact(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// A command the user wrote in their config, run now and then off the UI thread.
struct Runner {
    argv: Vec<String>,
    every: Duration,
    last: Option<Instant>,
    running: Option<oneshot::Receiver<String>>,
    shown: String,
}

impl Runner {
    fn new(argv: Vec<String>, every: Option<u64>) -> Self {
        let every = Duration::from_secs(every.unwrap_or(10).max(1));
        Self { argv, every, last: None, running: None, shown: String::new() }
    }

    /// One run at a time.
    fn poll(&mut self) {
        if let Some(running) = &mut self.running {
            match running.try_recv() {
                Err(TryRecvError::Empty) => return,
                done => self.shown = done.unwrap_or_default(),
            }
            self.running = None;
        }
        if self.last.is_some_and(|t| t.elapsed() < self.every) {
            return;
        }
        self.last = Some(Instant::now());
        let (tx, rx) = oneshot::channel();
        let argv = self.argv.clone();
        tokio::spawn(async move { _ = tx.send(run(&argv, TIMEOUT).await.unwrap_or_default()) });
        self.running = Some(rx);
    }
}

/// A program in a process group of its own. Dropping it before it's done kills the group.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        // There's no id once the program has been waited for, so this can't hit a reused one.
        if let Some(id) = self.0.id() {
            _ = std::process::Command::new("/bin/kill").args(["-KILL", "--", &format!("-{id}")]).status();
        }
    }
}

/// Run a program (no shell) and return the first line of what it printed,
/// cleaned and cut short. `None` if it fails or takes longer than `timeout`.
async fn run(argv: &[String], timeout: Duration) -> Option<String> {
    let child = Command::new(argv.first()?)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut child = Group(child);
    let out = child.0.stdout.take()?;
    // Running out of time drops this, which closes the pipe and kills everything it started.
    let work = async move {
        let mut head = Vec::new();
        let mut out = out.take(OUTPUT_BYTES);
        out.read_to_end(&mut head).await.ok()?;
        // Read the rest and throw it away, so a long output still finishes.
        tokio::io::copy(&mut out.into_inner(), &mut tokio::io::sink()).await.ok()?;
        child.0.wait().await.ok()?.success().then_some(head)
    };
    let head = tokio::time::timeout(timeout, work).await.ok()??;
    let line = String::from_utf8_lossy(&head).lines().map(one_line).find(|l| !l.is_empty())?;
    Some(if line.chars().count() > OUTPUT_CHARS {
        line.chars().take(OUTPUT_CHARS - 1).chain(['…']).collect()
    } else {
        line
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn sh(script: &str) -> Vec<String> {
        ["sh", "-c", script].map(String::from).to_vec()
    }

    #[tokio::test]
    async fn output_is_cleaned_and_cut_to_one_short_line() {
        let hostile = r"printf '\033]0;owned\007\n\033[31mred\033[0m \r\n second line'";
        assert_eq!(run(&sh(hostile), TIMEOUT).await.unwrap(), "red");
        let long = run(&sh("printf '%0100000d' 7"), TIMEOUT).await.unwrap();
        assert_eq!(long.chars().count(), OUTPUT_CHARS);
        assert!(long.ends_with('…'));
    }

    #[tokio::test]
    async fn a_hanging_or_failing_command_shows_nothing() {
        let started = Instant::now();
        // The second leaves a grandchild holding the pipe open.
        for script in ["exec sleep 30", "sleep 3 & echo hi"] {
            assert_eq!(run(&sh(script), Duration::from_millis(200)).await, None);
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(run(&sh("echo hi; exit 1"), TIMEOUT).await, None);
        assert_eq!(run(&["/no/such/program".into()], TIMEOUT).await, None);
    }

    #[tokio::test]
    async fn running_out_of_time_also_ends_what_the_command_started() {
        let room = tempfile::tempdir().unwrap();
        let path = |name: &str| room.path().join(name);
        let script =
            format!("(touch '{}'; sleep 1; touch '{}') & wait", path("began").display(), path("ran").display());
        assert_eq!(run(&sh(&script), Duration::from_millis(400)).await, None);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(path("began").exists() && !path("ran").exists());
    }

    #[tokio::test]
    async fn a_command_from_config_reaches_the_line_in_its_place() {
        let config: crate::config::Config =
            toml::from_str("status = [\"folder\", { command = [\"echo\", \"hi\"], every = 60 }, \"agent\"]").unwrap();
        let mut status = Status::new(&config.status.unwrap()).unwrap();
        let named = |n: &str| Some(n.to_owned());
        status.poll();
        assert_eq!(status.line(named), "folder · agent", "nothing is waited for");
        for _ in 0..500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            status.poll();
            if status.line(named).contains("hi") {
                break;
            }
        }
        assert_eq!(status.line(named), "folder · hi · agent");
    }

    #[test]
    fn config_mistakes_are_refused() {
        assert!(Status::new(&[Segment::Name("emial".into())]).is_err());
        assert!(Status::new(&[Segment::Command { command: vec![], every: None }]).is_err());
        assert!(toml::from_str::<crate::config::Config>("status = [{ cmd = [\"x\"] }]").is_err());
    }

    #[test]
    fn keeps_only_numbers_from_what_the_agent_sends() {
        let mut r = Reported::default();
        assert_eq!(r.text(), None);
        let update = |limit: Value| -> UsageUpdate {
            serde_json::from_value(json!({"used": 1, "size": 2, "_meta": {"_claude/rateLimit": limit}})).unwrap()
        };
        let response: PromptResponse = serde_json::from_value(json!({"stopReason": "end_turn",
            "usage": {"totalTokens": 12345, "inputTokens": 1, "outputTokens": 1, "email": "me@example.com"},
            "_meta": {"account": "me@example.com"}}))
        .unwrap();
        r.take_response(&response);
        r.take_update(&update(json!({"rateLimitType": "five_hour", "utilization": 0.25, "email": "me@example.com",
            "unifiedWindows": {"seven_day": {"utilization": 0.5}, "me@example.com": {"utilization": 1}}})));
        let text = "12.3k tokens · 5h limit 25% · week limit 50%";
        assert_eq!(r.text().unwrap(), text);
        for junk in [
            json!("me@example.com"),
            json!({"rateLimitType": "me@example.com", "utilization": 1}),
            json!({"rateLimitType": "five_hour", "utilization": "me@example.com"}),
            json!({"rateLimitType": "five_hour", "utilization": -1}),
        ] {
            r.take_update(&update(junk));
            assert_eq!(r.text().unwrap(), text);
        }
    }

    #[test]
    fn a_plan_limit_goes_once_its_window_has_reset() {
        let mut r = Reported::default();
        let limit = json!({"rateLimitType": "five_hour", "utilization": 0.9, "resetsAt": 1000, "unifiedWindows": {
            "five_hour": {"resetsAt": 5000}, "seven_day": {"utilization": 0.5, "resetsAt": 2000},
            "seven_day_opus": {"utilization": 0.1, "resetsAt": "soon"}}});
        let update = json!({"used": 1, "size": 2, "_meta": {"_claude/rateLimit": limit}});
        r.take_update(&serde_json::from_value(update).unwrap());
        assert_eq!(r.text_at(999).unwrap(), "5h limit 90% · week limit 50% · Opus week limit 10%");
        assert_eq!(r.text_at(1000).unwrap(), "week limit 50% · Opus week limit 10%");
        assert_eq!(r.text_at(2000).unwrap(), "Opus week limit 10%", "no usable reset time was given");
    }

    #[test]
    fn tokens_can_come_from_meta_alone() {
        let mut r = Reported::default();
        let response: PromptResponse = serde_json::from_value(
            json!({"stopReason": "end_turn", "_meta": {"quota": {"token_count": {"totalTokens": 900}}}}),
        )
        .unwrap();
        r.take_response(&response);
        assert_eq!(r.text().unwrap(), "900 tokens");
    }
}
