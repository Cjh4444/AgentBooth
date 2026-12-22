//! The status line: which parts it shows and in what order, what the agent
//! reports about usage, and the user's own commands.

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{Meta, PromptResponse, UsageUpdate};
use anyhow::{Result, bail};
use ratatui::style::{Color, Style};
use serde::Deserialize;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::oneshot::{self, error::TryRecvError},
};

use crate::text::{Row, Spans, dim, one_line, spans_width, wrap};

const TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_BYTES: u64 = 4096;
const OUTPUT_CHARS: usize = 40;
const NAMES: [&str; 8] = ["agent", "unread", "model", "mode", "context", "cache", "usage", "folder"];
const BETWEEN: &str = " · ";
/// The plan windows Claude Code names, and what to call them.
const WINDOWS: [(&str, &str); 4] =
    [("five_hour", "5h"), ("seven_day", "7d"), ("seven_day_opus", "Opus 7d"), ("seven_day_sonnet", "Sonnet 7d")];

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
    /// Everything there is.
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

    /// The parts to show, in order. `named` gives the ones the app knows.
    pub fn parts(&self, named: impl Fn(&str) -> Option<Part>) -> Vec<Part> {
        let parts = self.items.iter().flat_map(|item| match item {
            Item::Name("usage") => self.reported.parts(),
            Item::Name(name) => named(name).into_iter().collect(),
            Item::Command(r) => vec![(r.shown.clone(), dim())],
        });
        parts.filter(|(text, _)| !text.is_empty()).collect()
    }
}

/// One piece of the line and its color.
pub type Part = (String, Style);

/// Put the parts on as many rows as they need. The first has only `first` columns.
pub fn rows(parts: Vec<Part>, first: usize, width: usize) -> Vec<Row> {
    let (mut rows, mut line, mut room) = (Vec::new(), Spans::new(), first);
    for part in parts {
        let size = spans_width(&vec![part.clone()]);
        let gap = if line.is_empty() { 0 } else { BETWEEN.chars().count() };
        if spans_width(&line) + gap + size > room {
            rows.push(Row::new(std::mem::take(&mut line)));
            room = width;
            if size > width {
                let mut pieces = wrap(&vec![part], width, true);
                line = pieces.pop().unwrap_or_default().spans;
                rows.extend(pieces);
                continue;
            }
        } else if gap > 0 {
            line.push((BETWEEN.into(), dim()));
        }
        line.push(part);
    }
    rows.push(Row::new(line));
    rows
}

/// Green, then yellow, then red as something fills up.
pub fn level(percent: u64) -> Style {
    Style::new().fg(match percent {
        0..60 => Color::Green,
        60..85 => Color::Yellow,
        _ => Color::Red,
    })
}

/// What the agent has said about usage. Only numbers and a known kind of model
/// name are kept, so nothing else, such as an account email, can reach the screen.
#[derive(Default)]
pub struct Reported {
    /// The model that wrote the last reply.
    pub model: Option<String>,
    /// Whether the agent says how full its context is, which tells more than a turn's tokens.
    context: bool,
    tokens: Option<u64>,
    /// Percent used and when that starts over, in Unix seconds if known, in the order of `WINDOWS`.
    plan: [Option<(u64, Option<i64>)>; WINDOWS.len()],
}

impl Reported {
    /// Plan limits, which claude-agent-acp puts in `_meta["_claude/rateLimit"]`
    /// as fractions: one window by name, and sometimes all of them.
    pub fn take_update(&mut self, u: &UsageUpdate) {
        self.context |= u.size > 0;
        let meta = |key| u.meta.as_ref().and_then(|m| m.get(key));
        if let Some(name) = meta("_claude/model").and_then(|m| model_name(m.as_str()?)) {
            self.model = Some(name);
        }
        let Some(limit) = meta("_claude/rateLimit") else { return };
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
        // A turn the agent took by itself counts as 0, which says nothing.
        if let Some(n) = tokens.or_else(|| response.meta.as_ref().and_then(in_meta)).filter(|n| *n > 0) {
            self.tokens = Some(n);
        }
    }

    fn parts(&self) -> Vec<Part> {
        self.parts_at(crate::bus::now() / 1000)
    }

    /// Without plan windows that have started over by `now`: their numbers are out of date.
    fn parts_at(&self, now: i64) -> Vec<Part> {
        let tokens = self.tokens.filter(|_| !self.context).map(|n| (format!("{} tokens", compact(n)), Style::new()));
        let plan = self.plan.iter().zip(WINDOWS).filter_map(|(plan, (_, label))| {
            let (used, _) = plan.filter(|(_, resets)| resets.is_none_or(|at| at > now))?;
            Some((format!("{label} limit {used}%"), level(used)))
        });
        tokens.into_iter().chain(plan).collect()
    }
}

/// "Opus 5.6" from `claude-opus-5-6`. `None` for anything of another form.
fn model_name(id: &str) -> Option<String> {
    let mut parts = id.split('[').next()?.strip_prefix("claude-")?.split('-');
    let family = parts.next().filter(|f| (1..=12).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_lowercase()))?;
    // A date may follow the version.
    let version: Vec<&str> =
        parts.take_while(|p| (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())).take(2).collect();
    Some(format!("{}{} {}", family[..1].to_uppercase(), &family[1..], version.join(".")).trim_end().to_owned())
}

pub fn compact(n: u64) -> String {
    let (n, unit) = match n {
        0..1000 => return n.to_string(),
        1000..1_000_000 => (n as f64 / 1e3, "k"),
        _ => (n as f64 / 1e6, "M"),
    };
    format!("{}{unit}", format!("{n:.1}").trim_end_matches(".0"))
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

    fn joined(parts: Vec<Part>) -> String {
        parts.into_iter().map(|(text, _)| text).collect::<Vec<_>>().join(BETWEEN)
    }

    impl Reported {
        fn text_at(&self, now: i64) -> String {
            joined(self.parts_at(now))
        }
        fn text(&self) -> String {
            self.text_at(0)
        }
    }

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
        let line = |s: &Status| joined(s.parts(|n| Some((n.to_owned(), Style::new()))));
        status.poll();
        assert_eq!(line(&status), "folder · agent", "nothing is waited for");
        for _ in 0..500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            status.poll();
            if line(&status).contains("hi") {
                break;
            }
        }
        assert_eq!(line(&status), "folder · hi · agent");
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
        assert_eq!(r.text(), "");
        let update = |limit: Value| -> UsageUpdate {
            serde_json::from_value(json!({"used": 1, "size": 0, "_meta": {"_claude/rateLimit": limit}})).unwrap()
        };
        let response: PromptResponse = serde_json::from_value(json!({"stopReason": "end_turn",
            "usage": {"totalTokens": 12345, "inputTokens": 1, "outputTokens": 1, "email": "me@example.com"},
            "_meta": {"account": "me@example.com"}}))
        .unwrap();
        r.take_response(&response);
        r.take_update(&update(json!({"rateLimitType": "five_hour", "utilization": 0.25, "email": "me@example.com",
            "unifiedWindows": {"seven_day": {"utilization": 0.5}, "me@example.com": {"utilization": 1}}})));
        let text = "12.3k tokens · 5h limit 25% · 7d limit 50%";
        assert_eq!(r.text(), text);
        for junk in [
            json!("me@example.com"),
            json!({"rateLimitType": "me@example.com", "utilization": 1}),
            json!({"rateLimitType": "five_hour", "utilization": "me@example.com"}),
            json!({"rateLimitType": "five_hour", "utilization": -1}),
        ] {
            r.take_update(&update(junk));
            assert_eq!(r.text(), text);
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
        assert_eq!(r.text_at(999), "5h limit 90% · 7d limit 50% · Opus 7d limit 10%");
        assert_eq!(r.text_at(1000), "7d limit 50% · Opus 7d limit 10%");
        assert_eq!(r.text_at(2000), "Opus 7d limit 10%", "no usable reset time was given");
    }

    #[test]
    fn tokens_can_come_from_meta_alone() {
        let mut r = Reported::default();
        let response: PromptResponse = serde_json::from_value(
            json!({"stopReason": "end_turn", "_meta": {"quota": {"token_count": {"totalTokens": 900}}}}),
        )
        .unwrap();
        r.take_response(&response);
        assert_eq!(r.text(), "900 tokens");
        r.take_response(
            &serde_json::from_value(json!({"stopReason": "end_turn", "usage":
            {"totalTokens": 0, "inputTokens": 0, "outputTokens": 0}}))
            .unwrap(),
        );
        assert_eq!(r.text(), "900 tokens", "0 says nothing");
        r.take_update(&serde_json::from_value(json!({"used": 1, "size": 2})).unwrap());
        assert_eq!(r.text(), "", "the context says more");
    }

    #[test]
    fn model_names_are_short_and_only_from_known_ids() {
        for (id, name) in [
            ("claude-opus-5-6", "Opus 5.6"),
            ("claude-sonnet-5[1m]", "Sonnet 5"),
            ("claude-haiku-4-5-20251001", "Haiku 4.5"),
        ] {
            assert_eq!(model_name(id).as_deref(), Some(name));
        }
        for id in ["", "claude-", "me@example.com", "claude-me@example.com", "claude-\u{1b}[2J", "claude-3-5-sonnet"] {
            assert_eq!(model_name(id), None, "{id}");
        }
        assert_eq!([999, 1000, 79_300, 1_000_000].map(compact), ["999", "1k", "79.3k", "1M"]);
    }

    #[test]
    fn parts_that_do_not_fit_go_on_another_row() {
        let lines = |first, width| -> Vec<String> {
            let parts = ["agent", "Opus 5.6", "a very long folder"].map(|p| (p.to_owned(), Style::new())).to_vec();
            rows(parts, first, width).iter().map(|r| r.slice(0..99)).collect()
        };
        assert_eq!(lines(40, 40), ["agent · Opus 5.6 · a very long folder"]);
        assert_eq!(lines(10, 30), ["agent", "Opus 5.6 · a very long folder"]);
        assert_eq!(lines(3, 11), ["", "agent", "Opus 5.6", "a very long", "folder"]);
    }
}
