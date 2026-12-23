//! The status line: which parts it shows and in what order, what the agent
//! reports about usage, and the user's own commands.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use agent_client_protocol::v1::schema::{Meta, PromptResponse, UsageUpdate};
use anyhow::{Result, bail};
use ratatui::style::{Color, Style};
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::oneshot::{self, error::TryRecvError},
};

use crate::text::{Row, Spans, dim, one_line, spans_width, wrap};

const TIMEOUT: Duration = Duration::from_secs(5);
const QUOTA_TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_BYTES: u64 = 4096;
const QUOTA_BYTES: u64 = 65_536;
const QUOTA_COOLDOWN: Duration = Duration::from_secs(30);
const QUOTA_REFRESH: Duration = Duration::from_secs(300);
const NAMES: [&str; 8] = ["agent", "unread", "folder", "model", "context", "cache", "usage", "mode"];
const OUTPUT_CHARS: usize = 40;
const BETWEEN: &str = "  ";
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

    /// Whether the status line includes the `usage` segment.
    pub fn shows_usage(&self) -> bool {
        self.items.iter().any(|item| matches!(item, Item::Name("usage")))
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

    /// The rows to show. The first has only `first` columns. `named` gives the parts
    /// the app knows. The mode gets a row of its own when it comes last.
    pub fn rows(&self, named: impl Fn(&str) -> Option<Spans>, first: usize, width: usize) -> Vec<Row> {
        let part = |item: &Item| match item {
            Item::Name("usage") => self.reported.part(),
            Item::Name(name) => named(name),
            Item::Command(r) => Some(vec![(r.shown.clone(), dim())]),
        };
        let parts = |items: &[Item]| items.iter().filter_map(part).filter(|p| spans_width(p) > 0).collect();
        match self.items.split_last() {
            Some((mode @ Item::Name("mode"), rest)) if !rest.is_empty() => {
                let mut rows = fill(parts(rest), first, width);
                if let Some(mode) = part(mode) {
                    rows.extend(fill(vec![mode], width, width));
                }
                rows
            }
            _ => fill(parts(&self.items), first, width),
        }
    }
}

/// A dim name and its value.
pub fn labelled(name: &str, value: String, style: Style) -> Spans {
    vec![(format!("{name}:"), Style::new().fg(Color::Gray)), (value, style)]
}

/// Put parts on as many rows as they need.
fn fill(parts: Vec<Spans>, first: usize, width: usize) -> Vec<Row> {
    let (mut rows, mut line, mut room) = (Vec::new(), Spans::new(), first);
    for part in parts {
        let size = spans_width(&part);
        let gap = if line.is_empty() { 0 } else { BETWEEN.chars().count() };
        if spans_width(&line) + gap + size > room {
            rows.push(Row::new(std::mem::take(&mut line)));
            room = width;
            if size > width {
                let mut pieces = wrap(&part, width, true);
                line = pieces.pop().unwrap_or_default().spans;
                rows.extend(pieces);
                continue;
            }
        } else if gap > 0 {
            line.push((BETWEEN.into(), dim()));
        }
        line.extend(part);
    }
    rows.push(Row::new(line));
    rows
}

/// Cyan, then yellow, then red as something fills up.
pub fn level(percent: u64) -> Style {
    Style::new().fg(match percent {
        0..60 => Color::Cyan,
        60..90 => Color::Yellow,
        _ => Color::Red,
    })
}

/// Yellow from 100k tokens and red from 150k, as a large window is far from full when replies get
/// worse and dearer. A small one goes by how full it is.
pub fn context_level(tokens: u64, percent: u64) -> Style {
    level(match tokens {
        0..100_000 => percent,
        100_000..150_000 => percent.max(60),
        _ => 100,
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
    /// In the order of `WINDOWS`.
    plan: [Option<Limit>; WINDOWS.len()],
}

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    /// Percent.
    used: u64,
    /// When it starts over, in Unix seconds and as the day and time on the user's clock.
    resets: Option<(i64, String, String)>,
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
                let resets = number("resetsAt").and_then(|n| {
                    let (day, time) = local(n as i64)?;
                    Some((n as i64, day, time))
                });
                *slot = Some(Limit { used: (used * 100.0).round().min(999.0) as u64, resets });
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

    /// Replace the 5-hour and 7-day plan limits (from `agy usage --json`).
    pub fn set_limits(&mut self, five_hour: Option<Limit>, seven_day: Option<Limit>) {
        self.plan[0] = five_hour;
        self.plan[1] = seven_day;
    }

    fn part(&self) -> Option<Spans> {
        self.part_at(crate::bus::now() / 1000)
    }

    /// Without plan windows that have started over by `now`: their numbers are out of date.
    fn part_at(&self, now: i64) -> Option<Spans> {
        let mut out = Spans::new();
        if let Some(n) = self.tokens.filter(|_| !self.context) {
            out = labelled("tokens", compact(n), Style::new().fg(Color::Cyan));
        }
        let current = self.plan.iter().zip(WINDOWS).filter_map(|(limit, (_, label))| Some((limit.as_ref()?, label)));
        let mut open = false;
        for (limit, label) in current.filter(|(l, _)| l.resets.as_ref().is_none_or(|(at, ..)| *at > now)) {
            let before = if open { " " } else { if out.is_empty() { "[" } else { "  [" } };
            open = true;
            let style = level(limit.used);
            out.push((before.into(), dim()));
            out.push((format!("{label}:"), Style::new().fg(Color::Yellow)));
            out.push((format!("{}%", limit.used), style));
            if let Some((at, day, time)) = &limit.resets {
                // A time alone would be unclear once it's a day away.
                let day = if at - now >= 20 * 3600 { format!("{day} ") } else { String::new() };
                let text = format!("({}→{day}{time})", span(at - now));
                out.push((text, if limit.used < 60 { dim() } else { style }));
            }
        }
        if open {
            out.push(("]".into(), dim()));
        }
        (!out.is_empty()).then_some(out)
    }
}

/// "2d1h", "2h22m" or "5m".
fn span(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    match (minutes / 1440, minutes / 60 % 24, minutes % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h{m}m"),
        (d, h, _) => format!("{d}d{h}h"),
    }
}

/// The day and time on the user's clock, such as "Wed" and "10pm". SQLite knows the time zone.
fn local(at: i64) -> Option<(String, String)> {
    let clock: String = rusqlite::Connection::open_in_memory()
        .ok()?
        .query_row("SELECT strftime('%w %H %M', ?1, 'unixepoch', 'localtime')", [at.checked_add(30)?], |r| r.get(0))
        .ok()?;
    let mut numbers = clock.split(' ').filter_map(|n| n.parse::<usize>().ok());
    let (day, hour, minute) = (numbers.next()?, numbers.next()?, numbers.next()?);
    let day = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"].get(day)?;
    let half = if hour < 12 { "am" } else { "pm" };
    let hour = (hour + 11) % 12 + 1;
    Some(((*day).into(), if minute == 0 { format!("{hour}{half}") } else { format!("{hour}:{minute:02}{half}") }))
}

/// The date, as "2026-12-22", and time, as "3:04pm", on the user's clock now.
pub fn local_now() -> Option<(String, String)> {
    let at = crate::bus::now() / 1000;
    let db = rusqlite::Connection::open_in_memory().ok()?;
    let day = db.query_row("SELECT date(?1, 'unixepoch', 'localtime')", [at], |r| r.get(0)).ok()?;
    // `local` rounds to the nearest minute; a message was sent in the one that had started.
    Some((day, local(at - 30)?.1))
}

/// Parse an ISO-8601 date-time such as `"2026-12-27T23:11:01Z"` into Unix seconds.
fn unix_seconds(iso: &str) -> Option<i64> {
    if iso.len() < 19 || !iso.is_ascii() {
        return None;
    }
    let b = iso.as_bytes();
    let digits = |range: std::ops::Range<usize>| b[range].iter().all(u8::is_ascii_digit);
    let shape = digits(0..4)
        && b[4] == b'-'
        && digits(5..7)
        && b[7] == b'-'
        && digits(8..10)
        && matches!(b[10], b'T' | b't' | b' ')
        && digits(11..13)
        && b[13] == b':'
        && digits(14..16)
        && b[16] == b':'
        && digits(17..19);
    if !shape {
        return None;
    }
    rusqlite::Connection::open_in_memory().ok()?.query_row("SELECT unixepoch(?1)", [iso], |r| r.get(0)).ok()
}

/// One model group from `agy usage --json`. Only `limits` ever reaches the screen.
#[derive(Clone, Debug, PartialEq)]
struct QuotaGroup {
    models: Vec<String>,
    default: bool,
    third_party: bool,
    /// `[5h, 7d]`.
    limits: [Option<Limit>; 2],
}

impl QuotaGroup {
    fn has_expired(&self, now: i64) -> bool {
        self.limits.iter().flatten().any(|l| l.resets.as_ref().is_some_and(|(at, ..)| *at <= now))
    }
}

/// Parse `agy usage --json` output into per-group 5-hour and 7-day limits.
/// Only finite remaining fractions in `0..=1` and ISO reset timestamps are kept.
fn parse_agy_usage(bytes: &[u8]) -> Option<Vec<QuotaGroup>> {
    let text = String::from_utf8_lossy(bytes);
    let root: Value = serde_json::from_str(&text)
        .ok()
        .or_else(|| text.find('{').and_then(|i| serde_json::from_str(&text[i..]).ok()))
        .or_else(|| text.lines().find_map(|line| serde_json::from_str(line.trim()).ok()))?;
    if root.get("status").and_then(Value::as_str).is_some_and(|s| s != "SUCCESS") {
        return None;
    }
    let groups = root.pointer("/command/data/groups")?.as_array()?;
    let mut out = Vec::new();
    for g in groups {
        let Some(buckets) = g.get("buckets").and_then(Value::as_array) else { continue };
        let mut limits: [Option<Limit>; 2] = [None, None];
        let (mut has_gemini_id, mut has_3p_id) = (false, false);
        for b in buckets {
            let id = b.get("id").and_then(Value::as_str).unwrap_or("");
            has_gemini_id |= id.starts_with("gemini-");
            has_3p_id |= id.starts_with("3p-");
            let slot = match b.get("window").and_then(Value::as_str) {
                Some("5h") => Some(0),
                Some("weekly" | "7d") => Some(1),
                _ if id.ends_with("-5h") => Some(0),
                _ if id.ends_with("-weekly") => Some(1),
                _ => None,
            };
            let Some(slot) = slot else { continue };
            let Some(rem) = b
                .get("remaining_fraction")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
            else {
                continue;
            };
            let used = ((1.0 - rem) * 100.0).round().clamp(0.0, 100.0) as u64;
            let resets = b
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(unix_seconds)
                .and_then(|at| local(at).map(|(day, time)| (at, day, time)));
            limits[slot] = Some(Limit { used, resets });
        }
        if limits.iter().all(Option::is_none) {
            continue;
        }
        let name = g.get("name").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let models = g
            .get("description")
            .and_then(Value::as_str)
            .and_then(|d| d.split_once(':').map(|(_, list)| list))
            .map(|list| {
                list.split(',').map(|m| m.trim().to_ascii_lowercase()).filter(|m| !m.is_empty()).take(32).collect()
            })
            .unwrap_or_default();
        out.push(QuotaGroup {
            models,
            default: has_gemini_id || name.contains("gemini"),
            third_party: has_3p_id || name.contains("claude") || name.contains("gpt"),
            limits,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// If `command` runs `agy acp` (or `antigravity acp`), returns the program and args to query quota.
fn agy_usage_command(command: &[String], cwd: &Path) -> Option<(PathBuf, Vec<String>)> {
    let program = command.first()?;
    let name = Path::new(program).file_name()?.to_str()?;
    if !matches!(name, "agy" | "antigravity") || !command[1..].iter().any(|a| a == "acp") {
        return None;
    }
    let resolved = if program.contains('/') { cwd.join(program) } else { PathBuf::from(program) };
    Some((resolved, vec!["usage".into(), "--json".into()]))
}

/// Polls `agy usage --json` off the UI thread so Gemini's 5-hour and 7-day limits show on the status line.
pub struct Quota {
    program: PathBuf,
    args: Vec<String>,
    /// Something changed (ready, or a turn ended), so refresh once cooldown allows.
    pub due: bool,
    last: Option<Instant>,
    running: Option<oneshot::Receiver<Option<Vec<QuotaGroup>>>>,
    groups: Vec<QuotaGroup>,
    cooldown: Duration,
    refresh: Duration,
}

impl Quota {
    pub fn for_agent(command: &[String], cwd: &Path) -> Option<Self> {
        let (program, args) = agy_usage_command(command, cwd)?;
        Some(Self::new(program, args))
    }

    pub fn new(program: PathBuf, args: Vec<String>) -> Self {
        Self {
            program,
            args,
            due: false,
            last: None,
            running: None,
            groups: Vec::new(),
            cooldown: QUOTA_COOLDOWN,
            refresh: QUOTA_REFRESH,
        }
    }

    /// Collect any finished query and start a new one when due, expired, or periodic. Never waits.
    pub fn poll(&mut self, reported: &mut Reported, model: Option<(&str, &str)>) {
        if let Some(running) = &mut self.running {
            match running.try_recv() {
                Err(TryRecvError::Empty) => return,
                Ok(Some(groups)) if !groups.is_empty() => {
                    self.groups = groups;
                    self.apply(reported, model);
                }
                _ => {}
            }
            self.running = None;
        }
        let now = crate::bus::now() / 1000;
        let expired = self.selected(model).is_some_and(|g| g.has_expired(now));
        let should_run = match self.last {
            None => self.due,
            Some(t) => {
                let elapsed = t.elapsed();
                elapsed >= self.refresh || ((self.due || expired) && elapsed >= self.cooldown)
            }
        };
        if !should_run {
            return;
        }
        self.due = false;
        self.last = Some(Instant::now());
        let (tx, rx) = oneshot::channel();
        let (program, args) = (self.program.clone(), self.args.clone());
        tokio::spawn(async move {
            let out = run_bytes(&program, &args, Some(Path::new("/")), QUOTA_BYTES, QUOTA_TIMEOUT).await;
            _ = tx.send(out.as_deref().and_then(parse_agy_usage));
        });
        self.running = Some(rx);
    }

    /// Update `reported` with the cached group matching the current model, if any.
    pub fn apply(&self, reported: &mut Reported, model: Option<(&str, &str)>) {
        if let Some(group) = self.selected(model) {
            reported.set_limits(group.limits[0].clone(), group.limits[1].clone());
        }
    }

    fn selected(&self, model: Option<(&str, &str)>) -> Option<&QuotaGroup> {
        if self.groups.is_empty() {
            return None;
        }
        if let Some((id, label)) = model {
            let label = label.trim().to_ascii_lowercase();
            if !label.is_empty()
                && let Some(g) = self
                    .groups
                    .iter()
                    .find(|g| g.models.iter().any(|m| *m == label || label.starts_with(&format!("{m} ("))))
            {
                return Some(g);
            }
            let id = id.to_ascii_lowercase();
            if (id.starts_with("claude-") || id.starts_with("gpt-"))
                && let Some(g) = self.groups.iter().find(|g| g.third_party)
            {
                return Some(g);
            }
        }
        self.groups.iter().find(|g| g.default).or_else(|| self.groups.first())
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

/// Run a program (no shell) and return up to `limit` bytes of stdout.
/// `None` if it fails or takes longer than `timeout`.
async fn run_bytes(
    program: &Path,
    args: &[String],
    dir: Option<&Path>,
    limit: u64,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let child = cmd.spawn().ok()?;
    let mut child = Group(child);
    let out = child.0.stdout.take()?;
    // Running out of time drops this, which closes the pipe and kills everything it started.
    let work = async move {
        let mut head = Vec::new();
        let mut out = out.take(limit);
        out.read_to_end(&mut head).await.ok()?;
        // Read the rest and throw it away, so a long output still finishes.
        tokio::io::copy(&mut out.into_inner(), &mut tokio::io::sink()).await.ok()?;
        child.0.wait().await.ok()?.success().then_some(head)
    };
    tokio::time::timeout(timeout, work).await.ok()?
}

/// Run a program (no shell) and return the first line of what it printed,
/// cleaned and cut short. `None` if it fails or takes longer than `timeout`.
async fn run(argv: &[String], timeout: Duration) -> Option<String> {
    let head = run_bytes(Path::new(argv.first()?), &argv[1..], None, OUTPUT_BYTES, timeout).await?;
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

    fn joined(part: Option<Spans>) -> String {
        part.into_iter().flatten().map(|(text, _)| text).collect()
    }

    impl Reported {
        fn text_at(&self, now: i64) -> String {
            joined(self.part_at(now))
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
        let line = |s: &Status| s.rows(|n| Some(vec![(n.to_owned(), Style::new())]), 99, 99)[0].slice(0..99);
        status.poll();
        assert_eq!(line(&status), "folder  agent", "nothing is waited for");
        for _ in 0..500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            status.poll();
            if line(&status).contains("hi") {
                break;
            }
        }
        assert_eq!(line(&status), "folder  hi  agent");
    }

    #[test]
    fn a_large_context_warns_long_before_it_is_full() {
        let color = |tokens, percent| context_level(tokens, percent).fg.unwrap();
        // Of a million.
        assert_eq!([color(99_999, 10), color(100_000, 10)], [Color::Cyan, Color::Yellow]);
        assert_eq!([color(149_999, 15), color(150_000, 15)], [Color::Yellow, Color::Red]);
        // Of 50k.
        assert_eq!([color(20_000, 40), color(30_000, 60), color(45_000, 90)], [Color::Cyan, Color::Yellow, Color::Red]);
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
        let text = "tokens:12.3k  [5h:25% 7d:50%]";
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
        let (_, soon) = local(1000).unwrap();
        let (day, later) = local(2000).unwrap();
        assert_eq!(r.text_at(400), format!("[5h:90%(10m→{soon}) 7d:50%(26m→{later}) Opus 7d:10%]"));
        assert!(r.text_at(-200_000).contains(&format!("7d:50%(2d8h→{day} {later})")));
        assert_eq!(r.text_at(1000), format!("[7d:50%(16m→{later}) Opus 7d:10%]"));
        assert_eq!(r.text_at(2000), "[Opus 7d:10%]", "no usable reset time was given");
        assert_eq!([59, 8520, 176_400].map(span), ["0m", "2h22m", "2d1h"]);
    }

    #[test]
    fn tokens_can_come_from_meta_alone() {
        let mut r = Reported::default();
        let response: PromptResponse = serde_json::from_value(
            json!({"stopReason": "end_turn", "_meta": {"quota": {"token_count": {"totalTokens": 900}}}}),
        )
        .unwrap();
        r.take_response(&response);
        assert_eq!(r.text(), "tokens:900");
        r.take_response(
            &serde_json::from_value(json!({"stopReason": "end_turn", "usage":
            {"totalTokens": 0, "inputTokens": 0, "outputTokens": 0}}))
            .unwrap(),
        );
        assert_eq!(r.text(), "tokens:900", "0 says nothing");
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
            let parts = ["agent", "Opus 5.6", "a very long folder"].map(|p| vec![(p.to_owned(), Style::new())]);
            fill(parts.to_vec(), first, width).iter().map(|r| r.slice(0..99)).collect()
        };
        assert_eq!(lines(40, 40), ["agent  Opus 5.6  a very long folder"]);
        assert_eq!(lines(10, 30), ["agent", "Opus 5.6  a very long folder"]);
        assert_eq!(lines(3, 11), ["", "agent", "Opus 5.6", "a very long", "folder"]);
    }

    fn agy_sample() -> Value {
        json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "response": "me@example.com",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "description": "Models within this group: Gemini Neon, Orchestrator (Neon)",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.6211410164833069,
                                    "reset_time": "2026-12-27T23:11:01Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.6319333910942078,
                                    "reset_time": "2026-12-23T03:46:15Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                            "buckets": [
                                {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 1},
                                {"id": "3p-5h", "window": "5h", "remaining_fraction": 0.25}
                            ]
                        }
                    ]
                }
            }
        })
    }

    #[test]
    fn agy_usage_parses_both_windows_and_picks_the_current_model_group() {
        let raw = format!("I1222 leading log line\n{}", agy_sample());
        let groups = parse_agy_usage(raw.as_bytes()).unwrap();
        let mut quota = Quota::new(PathBuf::from("agy"), vec!["usage".into(), "--json".into()]);
        quota.groups = groups;

        let mut r = Reported::default();
        let at_5h = unix_seconds("2026-12-23T03:46:15Z").unwrap();
        let at_7d = unix_seconds("2026-12-27T23:11:01Z").unwrap();
        let (_, t5) = local(at_5h).unwrap();
        let (d7, t7) = local(at_7d).unwrap();
        let now = at_5h - (2 * 3600 + 48 * 60);

        quota.apply(&mut r, None);
        assert_eq!(r.text_at(now), format!("[5h:37%(2h48m→{t5}) 7d:38%(4d22h→{d7} {t7})]"));

        quota.apply(&mut r, Some(("gemini-pro-orchestrator-neon", "Orchestrator (Neon)")));
        assert!(r.text_at(now).starts_with("[5h:37%"));

        quota.apply(&mut r, Some(("claude-opus-5-5", "Claude Opus 5.5")));
        assert_eq!(r.text_at(now), "[5h:75% 7d:0%]");

        // Fallback by model id when the model isn't named in the group's description.
        quota.apply(&mut r, Some(("gpt-6", "GPT 6")));
        assert_eq!(r.text_at(now), "[5h:75% 7d:0%]");

        // Expired 5h window drops out until refreshed.
        quota.apply(&mut r, Some(("gemini-4-neon", "Gemini Neon")));
        assert_eq!(r.text_at(at_5h), format!("[7d:38%(4d19h→{d7} {t7})]"));
    }

    #[test]
    fn agy_usage_rejects_bad_numbers_and_hostile_strings() {
        assert_eq!(unix_seconds("now"), None);
        assert_eq!(unix_seconds("+1 day"), None);
        assert_eq!(unix_seconds("me@example.com"), None);
        assert_eq!(unix_seconds("2026-12-27\u{1b}[2J"), None);

        let err = json!({"status": "ERROR", "command": agy_sample()["command"]});
        assert!(parse_agy_usage(err.to_string().as_bytes()).is_none());

        let hostile = json!({
            "status": "SUCCESS",
            "account": "me@example.com",
            "command": {"data": {"groups": [{
                "name": "me@example.com",
                "description": "me@example.com",
                "buckets": [
                    {"id": "gemini-5h", "window": "5h", "remaining_fraction": -0.5, "reset_time": "now"},
                    {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 1.5},
                    {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.0, "reset_time": "now"}
                ]
            }]}}
        });
        let groups = parse_agy_usage(hostile.to_string().as_bytes()).unwrap();
        let mut r = Reported::default();
        r.set_limits(groups[0].limits[0].clone(), groups[0].limits[1].clone());
        assert_eq!(r.text(), "[5h:100%]");
    }

    #[test]
    fn detects_only_agy_acp_commands_for_quota_polling() {
        let cmd = |parts: &[&str]| parts.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let cwd = Path::new("/work/repo");
        assert_eq!(
            agy_usage_command(&cmd(&["agy", "acp"]), cwd),
            Some((PathBuf::from("agy"), cmd(&["usage", "--json"])))
        );
        assert_eq!(
            agy_usage_command(&cmd(&["/opt/homebrew/bin/agy", "acp", "--sandbox"]), cwd),
            Some((PathBuf::from("/opt/homebrew/bin/agy"), cmd(&["usage", "--json"])))
        );
        assert_eq!(
            agy_usage_command(&cmd(&["./agy", "acp"]), cwd),
            Some((PathBuf::from("/work/repo/./agy"), cmd(&["usage", "--json"])))
        );
        assert_eq!(
            agy_usage_command(&cmd(&["antigravity", "acp"]), cwd),
            Some((PathBuf::from("antigravity"), cmd(&["usage", "--json"])))
        );
        for other in [&["claude-agent-acp"][..], &["agy", "--help"], &["my-agy", "acp"], &[]] {
            assert_eq!(agy_usage_command(&cmd(other), cwd), None, "{other:?}");
        }
    }

    #[tokio::test]
    async fn quota_polls_from_root_respects_cooldown_and_keeps_last_limits_on_failure() {
        let room = tempfile::tempdir().unwrap();
        let count = room.path().join("count");
        // The sample's reset times pass, and an expired limit is fetched again at once.
        let payload = agy_sample().to_string().replace("2026-12-2", "2099-12-2");
        // Fails unless run from `/`, increments a counter, and fails on the second run.
        let script = format!(
            "test \"$PWD\" = / || exit 2; n=$(cat '{0}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{0}'; \
             if [ \"$n\" -eq 1 ]; then printf '%s' '{1}'; else exit 1; fi",
            count.display(),
            payload.replace('\'', r"'\''")
        );
        let mut quota = Quota::new(PathBuf::from("sh"), vec!["-c".into(), script]);
        quota.cooldown = Duration::from_secs(60);
        let mut r = Reported::default();

        // Does not run before it is due.
        quota.poll(&mut r, None);
        assert!(quota.running.is_none());

        quota.due = true;
        quota.poll(&mut r, None);
        assert!(quota.running.is_some());
        for _ in 0..500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            quota.poll(&mut r, None);
            if quota.running.is_none() {
                break;
            }
        }
        assert!(r.text_at(0).contains("5h:37%") && r.text_at(0).contains("7d:38%"), "{}", r.text_at(0));
        assert_eq!(std::fs::read_to_string(&count).unwrap().trim(), "1");

        // A second turn during cooldown waits instead of spawning again.
        quota.due = true;
        quota.poll(&mut r, None);
        assert!(quota.running.is_none() && quota.due);

        // After cooldown, a failing fetch leaves the previously known limits intact.
        quota.cooldown = Duration::ZERO;
        quota.poll(&mut r, None);
        assert!(quota.running.is_some());
        for _ in 0..500 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            quota.poll(&mut r, None);
            if quota.running.is_none() {
                break;
            }
        }
        assert_eq!(std::fs::read_to_string(&count).unwrap().trim(), "2");
        assert!(r.text_at(0).contains("5h:37%") && r.text_at(0).contains("7d:38%"));
    }
}
