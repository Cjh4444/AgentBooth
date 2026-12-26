//! Subagents of `agy`. It doesn't report them to its client, but it keeps a list of its
//! conversations and a transcript of each. This follows those files and tells of the subagents
//! in the way of agents that do report them.

use std::{
    collections::HashMap,
    fs::File,
    io::{ErrorKind, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};

use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, IdleStateUpdate, IdleStopReason, Notice, NoticeSeverity, RunningStateUpdate, SessionId,
    SessionMessage, SessionUpdate, StateUpdate, SubagentUpdate, ToolCall, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields,
};
use anyhow::{Context, Result};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    agent::FromAgent,
    history::{read_only, tool_title, valid_id},
    text::one_line,
};

const EVERY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// How much of a transcript is read at a time. A longer line is skipped.
const CHUNK: u64 = 8 << 20;

/// An update and the session it's for.
type Told = (String, SessionUpdate);

/// Whether this command runs agy as an ACP agent.
pub fn is_acp(command: &[String]) -> bool {
    let name = command.first().and_then(|p| Path::new(p).file_name()?.to_str());
    matches!(name, Some("agy" | "antigravity")) && command[1..].iter().any(|a| a == "acp")
}

/// Tell of the subagents of `session` until dropped.
pub async fn follow(home: PathBuf, session: String, events: UnboundedSender<FromAgent>) {
    if !valid_id(&session) {
        return;
    }
    let mut watch = Watch::new(home, session);
    let mut failed = false;
    loop {
        let look = tokio::task::spawn_blocking(move || {
            let mut told = Vec::new();
            let result = watch.look(&mut told);
            (watch, told, result)
        });
        let Ok((same, told, result)) = look.await else { return };
        watch = same;
        for (session, update) in told {
            _ = events.send(FromAgent::In(session, Box::new(FromAgent::Update(Box::new(update)))));
        }
        // It may work again, but saying so every second helps nobody.
        if let Err(e) = result
            && !std::mem::replace(&mut failed, true)
        {
            let why = one_line(&format!("{e:#}"));
            _ = events.send(FromAgent::Failed(format!("Some subagents may not show: {why}")));
        }
        tokio::time::sleep(EVERY).await;
    }
}

struct Watch {
    /// agy's own folder.
    folder: PathBuf,
    root: String,
    /// The subagents from before this window opened the conversation, and when each last changed.
    past: Option<HashMap<String, String>>,
    logs: HashMap<String, Log>,
    /// The subagents told of, and whether each was at work.
    known: HashMap<String, bool>,
    /// What subagents were called when they were started, until that is told.
    names: HashMap<String, String>,
}

/// How far a transcript was read.
#[derive(Default)]
struct Log {
    offset: u64,
    /// The steps that will say which subagent was started, and what it's called.
    launches: HashMap<u64, String>,
}

struct Row {
    id: String,
    parent: String,
    kind: String,
    changed: String,
    working: bool,
    killed: bool,
}

impl Watch {
    fn new(home: PathBuf, root: String) -> Self {
        Self {
            folder: home.join(".gemini/antigravity-cli"),
            root,
            past: None,
            logs: HashMap::new(),
            known: HashMap::new(),
            names: HashMap::new(),
        }
    }

    /// The subagents and theirs, each after the one that started it.
    fn rows(&self) -> Result<Vec<Row>> {
        let path = self.folder.join("conversation_summaries.db");
        if !path.try_exists()? {
            return Ok(Vec::new());
        }
        let db = read_only(&path)?;
        // Each has one parent, so without the root there are no circles.
        let mut rows = db.prepare(
            "WITH RECURSIVE kids(id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT s.conversation_id, depth + 1 FROM conversation_summaries s
                 JOIN kids ON s.parent_conversation_id = kids.id WHERE s.conversation_id != ?1)
             SELECT s.conversation_id, s.parent_conversation_id, s.agent_name, CAST(s.last_modified_time AS TEXT),
                 s.status = 'CASCADE_RUN_STATUS_RUNNING' OR s.not_fully_idle, s.killed
             FROM kids JOIN conversation_summaries s ON s.conversation_id = kids.id
             WHERE depth > 0 ORDER BY depth, s.rowid",
        )?;
        let rows = rows.query_map([&self.root], |r| {
            Ok(Row {
                id: r.get(0)?,
                parent: r.get(1)?,
                kind: r.get(2)?,
                changed: r.get(3)?,
                working: r.get(4)?,
                killed: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Add what is new since the last look. Slow; call off the UI thread.
    /// One unreadable transcript doesn't keep the others out; the first problem is returned at the end.
    fn look(&mut self, told: &mut Vec<Told>) -> Result<()> {
        let rows = self.rows().context("can't read agy's list of conversations")?;
        let Some(past) = &self.past else {
            let log = Log { offset: self.log(&self.root).metadata().map_or(0, |m| m.len()), ..Log::default() };
            self.logs.insert(self.root.clone(), log);
            self.past = Some(rows.into_iter().map(|r| (r.id, r.changed)).collect());
            return Ok(());
        };
        // One from before counts again once it goes back to work.
        let new = |r: &Row| past.get(&r.id).is_none_or(|changed| r.working && *changed != r.changed);
        let mut seen: Vec<Row> = Vec::new();
        for row in rows {
            let started_here = row.parent == self.root || seen.iter().any(|r| r.id == row.parent);
            if valid_id(&row.id) && started_here && (self.known.contains_key(&row.id) || new(&row)) {
                seen.push(row);
            }
        }
        // Only for the names; the agent tells the rest itself.
        let mut result = self.read(&self.root.clone(), "", &mut Vec::new());
        for row in seen {
            let update = || SubagentUpdate::new(id(&row.id));
            let mut say = |u: SubagentUpdate| told.push((row.parent.clone(), SessionUpdate::SubagentUpdate(u)));
            let before = self.known.insert(row.id.clone(), row.working);
            if before.is_none() {
                say(update().title(row.kind.clone()).description(row.kind.clone()));
            }
            if let Some(name) = self.names.remove(&row.id) {
                say(update().title(name));
            }
            // One that is done already was at work before.
            if before.is_none() || (row.working && before == Some(false)) {
                say(update().state(StateUpdate::Running(RunningStateUpdate::new())));
            }
            result = result.and(self.read(&row.id, &row.parent, told));
            if !row.working && before != Some(false) {
                let why = if row.killed { IdleStopReason::Cancelled } else { IdleStopReason::EndTurn };
                let idle = StateUpdate::Idle(IdleStateUpdate::new().stop_reason(why));
                told.push((row.parent.clone(), SessionUpdate::SubagentUpdate(update().state(idle))));
            }
        }
        result
    }

    /// The transcript that keeps long texts whole.
    fn log(&self, session: &str) -> PathBuf {
        self.folder.join("brain").join(session).join(".system_generated/logs/transcript_full.jsonl")
    }

    /// Read what was added to a session's transcript.
    fn read(&mut self, session: &str, parent: &str, told: &mut Vec<Told>) -> Result<()> {
        let path = self.log(session);
        let log = self.logs.entry(session.to_owned()).or_default();
        let added = added(&path, &mut log.offset).context("can't read a transcript of agy's")?;
        for line in added.split(|b| *b == b'\n') {
            let Ok(line) = serde_json::from_slice::<Value>(line) else { continue };
            if let Some((id, name)) = log.launched(&line) {
                self.names.insert(id, name);
            }
            step(&line, session, parent, told);
        }
        Ok(())
    }
}

/// The whole lines after `offset`, which moves past them.
fn added(path: &Path, offset: &mut u64) -> std::io::Result<Vec<u8>> {
    let length = match path.metadata() {
        Ok(m) if m.is_file() => m.len(),
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => return Ok(Vec::new()),
    };
    if length <= *offset {
        return Ok(Vec::new());
    }
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(*offset))?;
    let mut bytes = Vec::new();
    file.take(CHUNK).read_to_end(&mut bytes)?;
    match bytes.iter().rposition(|b| *b == b'\n') {
        Some(end) => bytes.truncate(end + 1),
        // The last line may still be being written.
        None if (bytes.len() as u64) < CHUNK => bytes.clear(),
        None => {}
    }
    *offset += bytes.len() as u64;
    Ok(bytes)
}

fn id(session: &str) -> SessionId {
    SessionId::from(std::sync::Arc::<str>::from(session))
}

/// An argument of a call. agy writes some as JSON inside a string.
fn argument(call: &Value, name: &str) -> String {
    let text = call["args"][name].as_str().unwrap_or("");
    serde_json::from_str::<String>(text).unwrap_or_else(|_| text.to_owned())
}

/// The calls a step makes, each with the step that will hold its result.
fn calls(line: &Value) -> impl Iterator<Item = (u64, &Value)> {
    let first = line["step_index"].as_u64().unwrap_or(0).saturating_add(1);
    line["tool_calls"].as_array().into_iter().flatten().enumerate().map(move |(i, c)| (first + i as u64, c))
}

impl Log {
    /// The subagent this line says was started, and what it's called.
    fn launched(&mut self, line: &Value) -> Option<(String, String)> {
        let launches = calls(line).filter(|(_, c)| c["name"] == "invoke_subagent");
        self.launches.extend(launches.map(|(at, c)| (at, argument(c, "Role"))));
        if line["type"] != "GENERIC" {
            return None;
        }
        let name = self.launches.remove(&line["step_index"].as_u64()?).filter(|n| !n.trim().is_empty())?;
        let text = line["content"].as_str()?;
        let mut parts = serde_json::Deserializer::from_str(&text[text.find('{')?..]).into_iter::<Value>();
        Some((parts.next()?.ok()?["conversationId"].as_str()?.to_owned(), name))
    }
}

/// What a line of the transcript of `session`, started by `parent`, tells the user.
fn step(line: &Value, session: &str, parent: &str, told: &mut Vec<Told>) {
    let at = line["step_index"].as_u64().unwrap_or(0);
    let content = line["content"].as_str().unwrap_or("");
    let call = |at: u64| format!("step-{at}");
    let message = |at: u64, from: &str, text: &str| {
        let content = vec![ContentBlock::from(text.to_owned())];
        let message = SessionMessage::new(format!("{session}-{at}")).sender_session_id(id(from)).content(content);
        SessionUpdate::SessionMessage(message)
    };
    let mut say = |to: &str, update| told.push((to.to_owned(), update));
    match line["type"].as_str() {
        Some("SYSTEM_MESSAGE") => {
            let mail = content.split_once("[Message] ").and_then(|(_, m)| m.split_once(" content="));
            if let Some((head, text)) = mail
                && head.split(' ').any(|part| part.strip_prefix("sender=") == Some(parent))
            {
                let text = text.trim_end();
                say(session, message(at, parent, text.strip_suffix("</SYSTEM_MESSAGE>").unwrap_or(text).trim_end()));
            }
        }
        Some("PLANNER_RESPONSE") => {
            let chunk = |text: &str| ContentChunk::new(ContentBlock::from(text.to_owned()));
            if let Some(thought) = line["thinking"].as_str().filter(|t| !t.trim().is_empty()) {
                say(session, SessionUpdate::AgentThoughtChunk(chunk(thought)));
            }
            if !content.trim().is_empty() {
                say(session, SessionUpdate::AgentMessageChunk(chunk(content)));
            }
            for (at, c) in calls(line) {
                let title = tool_title(&c["name"], &c["args"]);
                let started = ToolCall::new(call(at), title).status(ToolCallStatus::InProgress);
                say(session, SessionUpdate::ToolCall(started));
                if c["name"] == "send_message" && argument(c, "Recipient") == parent {
                    let report = argument(c, "Message");
                    say(session, message(at, session, &report));
                    say(parent, message(at, session, &report));
                }
            }
        }
        Some("GENERIC") => {
            let status = match line["status"].as_str() {
                Some("DONE") => ToolCallStatus::Completed,
                Some("RUNNING") => ToolCallStatus::InProgress,
                _ => ToolCallStatus::Failed,
            };
            let mut text = content;
            while let Some((first, rest)) = text.split_once('\n')
                && ["Created At: ", "Completed At: "].iter().any(|p| first.starts_with(p))
            {
                text = rest;
            }
            let result = ToolCallUpdateFields::new().status(status).content(vec![text.to_owned().into()]);
            say(session, SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(call(at), result)));
        }
        Some("ERROR_MESSAGE") => {
            let why = line["error"].as_str().unwrap_or("It didn't say what went wrong").to_owned();
            say(session, SessionUpdate::Notice(Notice::new(NoticeSeverity::Error, why)));
        }
        _ => {}
    }
}
