//! Full-text search over old conversations. The index is a copy, built from the
//! agents' own transcripts and booth's messages, and can be deleted at any time.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    fs::File,
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom},
    ops::Range,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    app::switch,
    text::{clean, one_line},
};

const VERSION: i64 = 1;
/// Read this much of a transcript before saving and letting another window write.
const BATCH: u64 = 8 << 20;
/// Longer lines are skipped.
const LINE_LIMIT: u64 = 64 << 20;
/// Long messages are indexed in pieces, which keeps making snippets fast.
const PIECE: usize = 4096;
const TITLE_LIMIT: usize = 200;
const HITS: usize = 200;
const WORDS: usize = 32;

/// A text's rowid is its session's id, then this many bits: 0 for the title,
/// then the transcript, then booth messages from `MAIL` up.
const BITS: i64 = 32;
const MAIL: i64 = 1 << 31;

/// `offset` is how far the transcript at `path` has been read, `tail` a hash of
/// the bytes before it, and `ino`, `size` and `mtime` the file when last read.
const SCHEMA: &str = "
CREATE TABLE sessions (
    id INTEGER PRIMARY KEY, agent TEXT NOT NULL, sid TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
    title_from INTEGER NOT NULL DEFAULT 0, folder TEXT NOT NULL DEFAULT '', updated INTEGER NOT NULL DEFAULT 0,
    path TEXT, ino INTEGER NOT NULL DEFAULT 0, size INTEGER NOT NULL DEFAULT -1, mtime INTEGER NOT NULL DEFAULT 0,
    offset INTEGER NOT NULL DEFAULT 0, tail INTEGER NOT NULL DEFAULT 0, next INTEGER NOT NULL DEFAULT 1,
    mail INTEGER NOT NULL DEFAULT 0, UNIQUE (agent, sid));
CREATE TABLE mail (ino INTEGER NOT NULL, last INTEGER NOT NULL);
INSERT INTO mail VALUES (0, 0);
CREATE VIRTUAL TABLE texts USING fts5(body, tokenize = 'unicode61 remove_diacritics 2', prefix = '1 2 3');
PRAGMA user_version = 1;";

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub agent: String,
    pub id: String,
    pub title: String,
    pub folder: PathBuf,
    /// Unix milliseconds.
    pub updated: i64,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub session: Session,
    pub snippet: String,
    /// Byte ranges in `snippet`.
    pub matches: Vec<Range<usize>>,
}

#[derive(Default)]
pub struct Filter {
    pub agent: Option<String>,
    /// This folder and those inside it.
    pub folder: Option<PathBuf>,
    pub since: Option<i64>,
}

pub struct History {
    db: Connection,
    home: PathBuf,
}

/// Where a title came from. A better source wins; the user's own name for a session always does.
#[derive(Clone, Copy)]
enum Title {
    Message = 1,
    Prompt,
    Agent,
    User,
}

#[derive(Clone, Copy, PartialEq)]
enum Agent {
    Claude,
    Gemini,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
        }
    }
}

struct Transcript {
    agent: Agent,
    id: String,
    path: PathBuf,
    stamp: Stamp,
}

#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    ino: i64,
    size: i64,
    mtime: i64,
}

/// A session's row, agent, id and transcript.
type Known = (i64, String, String, String, Stamp);

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Self {
        let mtime = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
        Self { ino: meta.ino() as i64, size: meta.len() as i64, mtime }
    }
}

/// The parts of a transcript line that are used, for either agent. Every part may be missing or odd.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Line {
    r#type: Value,
    timestamp: Value,
    cwd: Value,
    message: Value,
    is_meta: Value,
    is_sidechain: Value,
    is_compact_summary: Value,
    ai_title: Value,
    custom_title: Value,
    content: Value,
    #[serde(rename = "tool_calls")]
    tool_calls: Value,
    #[serde(rename = "created_at")]
    created_at: Value,
}

/// What a batch of lines adds to a session.
#[derive(Default)]
struct Found {
    texts: Vec<String>,
    titles: Vec<(Title, String)>,
    folders: Vec<String>,
    time: Option<String>,
}

pub fn default_path() -> Result<PathBuf> {
    Ok(crate::config::home()?.join(".local/share/booth/search.db"))
}

/// Bring the index up to date. Slow the first time.
pub fn update() -> Result<()> {
    History::open(&default_path()?, &crate::config::home()?)?.refresh()
}

/// `booth search`: what matches, as text. `bold` marks the matching words for a terminal.
pub fn report(words: &str, bold: bool) -> Result<String> {
    let mut history = History::open(&default_path()?, &crate::config::home()?)?;
    if let Err(e) = history.refresh() {
        eprintln!("Some conversations couldn't be read, so results may be incomplete: {}", one_line(&format!("{e:#}")));
    }
    let mut out = String::new();
    for Hit { session: s, mut snippet, matches } in history.search(words, &Filter::default())? {
        for m in matches.iter().rev().filter(|_| bold) {
            snippet.insert_str(m.end, "\x1b[22m");
            snippet.insert_str(m.start, "\x1b[1m");
        }
        let day: String = history.db.query_row(
            "SELECT coalesce(date(?1 / 1000, 'unixepoch', 'localtime'), '')",
            [s.updated],
            |r| r.get(0),
        )?;
        _ = writeln!(
            out,
            "{} · {} · {day} · {}\n  {snippet}\n  booth {} --resume {}\n",
            s.title,
            s.agent,
            s.folder.display(),
            s.agent,
            s.id
        );
    }
    Ok(if out.is_empty() { "Nothing found.\n".into() } else { out })
}

/// Session ids come from file names and end up in commands.
pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
}

/// `text` up to `limit` bytes, at a space if there is one.
fn piece(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let cut = &text[..text.floor_char_boundary(limit)];
    cut.rfind(' ').filter(|&at| at > 0).map_or(cut, |at| &cut[..at])
}

fn clean_path(path: &str) -> String {
    clean(path).replace(['\n', '\t'], "")
}

/// The folder in a `file:///a%20b` address.
fn file_uri(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file://").filter(|p| p.starts_with('/'))?;
    let (mut out, mut bytes) = (Vec::new(), path.bytes());
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let digits = [bytes.next()?, bytes.next()?];
                let digit = |b: u8| (b as char).to_digit(16);
                (digit(digits[0])? * 16 + digit(digits[1])?) as u8
            }
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

/// What the user typed as a query for all of the words, the last one possibly unfinished.
/// Each is quoted, so nothing in it is query syntax.
fn query(words: &str) -> Option<String> {
    let words = one_line(words);
    let quoted: Vec<_> = words
        .split(' ')
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .take(WORDS)
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect();
    (!quoted.is_empty()).then(|| quoted.join(" ") + "*")
}

/// A hash of the bytes just before `offset`, to tell a file that grew from one that was rewritten.
fn tail(file: &File, offset: u64) -> std::io::Result<i64> {
    let mut bytes = vec![0; offset.min(256) as usize];
    let from = offset - bytes.len() as u64;
    file.read_exact_at(&mut bytes, from)?;
    #[expect(deprecated, reason = "the hash is stored, so it must not differ between Rust versions")]
    let mut hasher = std::hash::SipHasher::new();
    bytes.hash(&mut hasher);
    Ok(hasher.finish() as i64)
}

/// Text the user typed, without what the agent's program wrapped around it.
/// None if it's something the program wrote itself.
fn typed(text: &str) -> Option<String> {
    let inside = |tag: &str| {
        let from = text.find(&format!("<{tag}>"))? + tag.len() + 2;
        let to = text[from..].find(&format!("</{tag}>"))? + from;
        Some(text[from..to].trim())
    };
    let start = text.trim_start();
    if start.starts_with("<command-name>") || start.starts_with("<command-message>") {
        return Some(format!("{} {}", inside("command-name")?, inside("command-args").unwrap_or("")));
    }
    if start.starts_with("<bash-input>") {
        return inside("bash-input").map(Into::into);
    }
    let own = ["<task-notification", "<local-command-", "<bash-std", "<system-reminder", "[Request interrupted"];
    (!own.iter().any(|tag| start.starts_with(tag))).then(|| text.to_owned())
}

/// A tool call in a few words: its name and what it was for, never its whole input.
pub fn tool_title(name: &Value, input: &Value) -> String {
    const PARTS: [&str; 12] = [
        "description",
        "toolSummary",
        "command",
        "CommandLine",
        "file_path",
        "Path",
        "path",
        "pattern",
        "query",
        "url",
        "Url",
        "skill",
    ];
    let mut title = name.as_str().unwrap_or("").to_owned();
    for part in PARTS.iter().filter_map(|key| input[key].as_str()) {
        // agy writes each value as JSON inside a string.
        let part = serde_json::from_str::<String>(part).unwrap_or_else(|_| part.to_owned());
        title = title + " " + piece(&one_line(&part), 300);
    }
    title
}

impl Found {
    fn line(&mut self, agent: Agent, line: &Line) {
        if let Some(time) = line.timestamp.as_str().or(line.created_at.as_str()) {
            self.time = Some(time.to_owned());
        }
        match agent {
            Agent::Claude => self.claude(line),
            Agent::Gemini => self.gemini(line),
        }
    }

    fn prompt(&mut self, text: &str) {
        // One that came from another agent keeps the title it had there.
        let title =
            switch::end(text.trim_start()).and_then(|_| switch::first_prompt(text.trim_start())).unwrap_or(text);
        self.titles.push((Title::Prompt, title.to_owned()));
        self.texts.push(text.to_owned());
    }

    fn claude(&mut self, line: &Line) {
        if let Some(cwd) = line.cwd.as_str() {
            self.folders.push(cwd.to_owned());
        }
        let kind = line.r#type.as_str().unwrap_or("");
        match kind {
            "ai-title" => self.titles.extend(line.ai_title.as_str().map(|t| (Title::Agent, t.to_owned()))),
            "custom-title" => self.titles.extend(line.custom_title.as_str().map(|t| (Title::User, t.to_owned()))),
            _ => {}
        }
        let flagged = [&line.is_meta, &line.is_sidechain, &line.is_compact_summary].iter().any(|v| **v == true);
        if flagged || !["user", "assistant"].contains(&kind) {
            return;
        }
        let content = &line.message["content"];
        let blocks = content.as_array().map_or(&[][..], Vec::as_slice);
        let texts = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str());
        if kind == "user" {
            for text in content.as_str().into_iter().chain(texts).filter_map(typed) {
                self.prompt(&text);
            }
        } else {
            self.texts.extend(content.as_str().into_iter().chain(texts).map(Into::into));
            let tools = blocks.iter().filter(|b| b["type"] == "tool_use");
            self.texts.extend(tools.map(|b| tool_title(&b["name"], &b["input"])));
        }
    }

    fn gemini(&mut self, line: &Line) {
        let content = line.content.as_str().unwrap_or("");
        match line.r#type.as_str() {
            Some("USER_INPUT") => {
                let text = content.split_once("<USER_REQUEST>").map_or(content, |(_, text)| text);
                let text = text.split("<ADDITIONAL_METADATA>").next().unwrap_or("");
                self.prompt(text.rsplit_once("</USER_REQUEST>").map_or(text, |(text, _)| text));
            }
            Some("PLANNER_RESPONSE") => {
                self.texts.push(content.to_owned());
                let tools = line.tool_calls.as_array().into_iter().flatten();
                self.texts.extend(tools.map(|t| tool_title(&t["name"], &t["args"])));
            }
            _ => {}
        }
    }
}

/// Add `text` from rowid `at` on. Returns the next free one.
fn add(tx: &Transaction, mut at: i64, text: &str) -> rusqlite::Result<i64> {
    let mut insert = tx.prepare_cached("INSERT INTO texts (rowid, body) VALUES (?1, ?2)")?;
    let text = one_line(text);
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let part = piece(rest, PIECE);
        insert.execute(params![at, part])?;
        rest = rest[part.len()..].trim_start();
        at += 1;
    }
    Ok(at)
}

fn set_title(tx: &Transaction, session: i64, from: Title, title: &str) -> rusqlite::Result<()> {
    let title = one_line(title);
    let title = piece(&title, TITLE_LIMIT);
    let from = from as i64;
    // Agents and users rename sessions; the first prompt stays the first.
    let changed = !title.is_empty()
        && tx
            .prepare_cached(
                "UPDATE sessions SET title = ?2, title_from = ?3
             WHERE id = ?1 AND (title_from < ?3 OR (title_from = ?3 AND ?3 >= ?4 AND title != ?2))",
            )?
            .execute(params![session, title, from, Title::Agent as i64])?
            > 0;
    if changed {
        tx.prepare_cached("INSERT OR REPLACE INTO texts (rowid, body) VALUES (?1, ?2)")?
            .execute(params![session << BITS, title])?;
    }
    Ok(())
}

/// Drop what came from a session's transcript. Messages stay.
fn forget(tx: &Transaction, session: i64) -> rusqlite::Result<()> {
    let first = session << BITS;
    tx.execute("DELETE FROM texts WHERE rowid >= ?1 AND rowid < ?2", [first, first + MAIL])?;
    tx.execute(
        "UPDATE sessions SET title = '', title_from = 0, folder = '', updated = 0, path = NULL, ino = 0, size = -1,
             mtime = 0, offset = 0, tail = 0, next = 1 WHERE id = ?1",
        [session],
    )?;
    Ok(())
}

pub fn read_only(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

/// The folders in `path`, or none if it doesn't exist.
fn list(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.with_context(|| format!("can't read {}", path.display()))?,
    };
    Ok(entries.filter_map(|e| Some(e.ok()?.path())).collect())
}

struct GeminiInfo {
    title: String,
    folder: Option<String>,
    subagent: bool,
}

impl History {
    /// `path` is the index, `home` the folder holding the agents' own files.
    pub fn open(path: &Path, home: &Path) -> Result<Self> {
        crate::bus::create_private(path)?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(30))?;
        let version = |db: &Connection| db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0));
        // Only a new index needs the write lock, so opening doesn't wait for another window's refresh.
        if version(&db)? == 0 {
            crate::bus::use_wal(&db)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if version(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            tx.commit()?;
        }
        ensure!(
            version(&db)? == VERSION,
            "the search index was made by another version of booth; delete {} to rebuild it",
            path.display()
        );
        db.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Self { db, home: home.to_owned() })
    }

    /// Read what's new since last time. Slow; call off the UI thread.
    /// One unreadable source doesn't keep the others out; the first problem is returned at the end.
    pub fn refresh(&mut self) -> Result<()> {
        let mut problem = None;
        let mut note = |e: anyhow::Error| _ = problem.get_or_insert(e);
        let info = self.gemini_info().unwrap_or_else(|e| {
            note(e.context("can't read agy's conversation titles"));
            HashMap::new()
        });
        let mut files = self.claude_files().unwrap_or_else(|e| {
            note(e);
            Vec::new()
        });
        match self.gemini_files() {
            Ok(found) => files.extend(found.into_iter().filter(|f| !info.get(&f.id).is_some_and(|i| i.subagent))),
            Err(e) => note(e),
        }
        // Newest first, so that what's likely wanted is there soonest. A moved
        // session can leave a file with the same id behind; the newest counts.
        files.sort_by_key(|f| std::cmp::Reverse(f.stamp.mtime));
        let mut seen = HashSet::new();
        files.retain(|f| seen.insert((f.agent.name(), f.id.clone())));

        let mut known = HashMap::new();
        for (id, agent, sid, path, stamp) in self.known()? {
            let hidden = agent == Agent::Gemini.name() && info.get(&sid).is_some_and(|i| i.subagent);
            if hidden || matches!(Path::new(&path).try_exists(), Ok(false)) {
                let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                forget(&tx, id)?;
                tx.commit()?;
            } else {
                known.insert((agent, sid), (path, stamp));
            }
        }
        for file in &files {
            let now = (file.path.to_string_lossy().into_owned(), file.stamp);
            if known.get(&(file.agent.name().to_owned(), file.id.clone())) == Some(&now) {
                continue;
            }
            loop {
                match self.read_some(file) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        note(e.context(format!("can't read {}", file.path.display())));
                        break;
                    }
                }
            }
        }
        self.apply_gemini(&info)?;
        if let Err(e) = self.read_mail() {
            note(e.context("can't read the message store"));
        }
        problem.map_or(Ok(()), Err)
    }

    /// Every session with a transcript in the index.
    fn known(&self) -> Result<Vec<Known>> {
        let mut rows =
            self.db.prepare("SELECT id, agent, sid, path, ino, size, mtime FROM sessions WHERE path IS NOT NULL")?;
        let rows = rows.query_map([], |r| {
            let stamp = Stamp { ino: r.get(4)?, size: r.get(5)?, mtime: r.get(6)? };
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, stamp))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn claude_files(&self) -> Result<Vec<Transcript>> {
        let mut files = Vec::new();
        for folder in list(&self.home.join(".claude/projects"))?.iter().filter(|p| p.is_dir()) {
            for path in list(folder)? {
                let id = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".jsonl"));
                // Claude keeps damaged copies next to the original as `<id>.<something>.jsonl`.
                if let Some(id) = id.filter(|id| valid_id(id) && !id.contains('.')) {
                    files.extend(transcript(Agent::Claude, id.to_owned(), path));
                }
            }
        }
        Ok(files)
    }

    fn gemini_files(&self) -> Result<Vec<Transcript>> {
        let folders = list(&self.home.join(".gemini/antigravity-cli/brain"))?;
        let file = |folder: PathBuf| {
            let id = folder.file_name()?.to_str().filter(|id| valid_id(id))?.to_owned();
            transcript(Agent::Gemini, id, folder.join(".system_generated/logs/transcript.jsonl"))
        };
        Ok(folders.into_iter().filter_map(file).collect())
    }

    fn gemini_info(&self) -> Result<HashMap<String, GeminiInfo>> {
        let path = self.home.join(".gemini/antigravity-cli/conversation_summaries.db");
        if !path.try_exists()? {
            return Ok(HashMap::new());
        }
        let db = read_only(&path)?;
        let mut rows = db.prepare(
            "SELECT conversation_id, coalesce(title, ''), coalesce(workspace_uris, ''),
                 coalesce(parent_conversation_id, '') != '' FROM conversation_summaries
             WHERE conversation_id IS NOT NULL",
        )?;
        let rows = rows.query_map([], |r| {
            let folders: Vec<String> = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
            let folder = folders.first().and_then(|uri| file_uri(uri)).map(|f| clean_path(&f));
            Ok((r.get(0)?, GeminiInfo { title: r.get(1)?, folder, subagent: r.get(3)? }))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn apply_gemini(&mut self, info: &HashMap<String, GeminiInfo>) -> Result<()> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut find = tx.prepare("SELECT id FROM sessions WHERE agent = 'gemini' AND sid = ?1")?;
            let mut place = tx.prepare("UPDATE sessions SET folder = ?2 WHERE id = ?1 AND folder != ?2")?;
            for (sid, info) in info {
                let Some(id) = find.query_row([sid], |r| r.get::<_, i64>(0)).optional()? else { continue };
                set_title(&tx, id, Title::Agent, &info.title)?;
                if let Some(folder) = &info.folder {
                    place.execute(params![id, folder])?;
                }
            }
        }
        Ok(tx.commit()?)
    }

    /// Index the next part of a transcript. Returns whether there may be more.
    /// Where to go on is read in the same transaction, so two windows can share the work.
    fn read_some(&mut self, source: &Transcript) -> Result<bool> {
        let agent = source.agent;
        let path = source.path.to_string_lossy();
        let file = match File::open(&source.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            other => other?,
        };
        let stamp = Stamp::of(&file.metadata()?);
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO sessions (agent, sid) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            [agent.name(), &source.id],
        )?;
        let (id, same, mut offset, hash, mut next) = tx.query_row(
            "SELECT id, path IS ?3 AND ino = ?4, offset, tail, next FROM sessions WHERE agent = ?1 AND sid = ?2",
            params![agent.name(), source.id, path, stamp.ino],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, bool>(1)?,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )?;
        if !same || offset > stamp.size as u64 || tail(&file, offset)? != hash {
            forget(&tx, id)?;
            (offset, next) = (0, 1);
        }

        let mut found = Found::default();
        let mut reader = BufReader::with_capacity(1 << 18, &file);
        reader.seek(SeekFrom::Start(offset))?;
        let (start, mut line) = (offset, Vec::new());
        let more = loop {
            line.clear();
            let read = reader.by_ref().take(LINE_LIMIT).read_until(b'\n', &mut line)? as u64;
            let parsed = serde_json::from_slice::<Line>(&line);
            // The last line may still be being written.
            if read == 0 || (read < LINE_LIMIT && !line.ends_with(b"\n") && parsed.is_err()) {
                break false;
            }
            offset += read;
            if let Ok(line) = parsed {
                found.line(agent, &line);
            }
            if offset - start >= BATCH {
                break true;
            }
        };

        for text in &found.texts {
            next = add(&tx, (id << BITS) + next, text)? - (id << BITS);
        }
        ensure!(next < MAIL, "the conversation is too long");
        for (from, title) in &found.titles {
            set_title(&tx, id, *from, title)?;
        }
        // Claude finds a session by the folder it was started in, and names the transcript's folder after it.
        let project = source.path.parent().and_then(|p| p.file_name()?.to_str()).unwrap_or("");
        let named =
            |f: &&String| f.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).eq(project.chars());
        let folder = found.folders.iter().find(named);
        tx.execute(
            "UPDATE sessions SET folder = CASE WHEN ?2 IS NOT NULL THEN ?2 WHEN folder = '' THEN ?3 ELSE folder END
             WHERE id = ?1",
            params![
                id,
                folder.map(|f| clean_path(f)),
                found.folders.first().map(|f| clean_path(f)).unwrap_or_default()
            ],
        )?;
        // Until the end is reached, a size of -1 marks the file as unfinished.
        tx.execute(
            "UPDATE sessions SET path = ?2, ino = ?3, size = ?4, mtime = ?5, offset = ?6, tail = ?7, next = ?8,
                 updated = coalesce(CAST(round(unixepoch(?9, 'subsec') * 1000) AS INTEGER), nullif(updated, 0), ?5 / 1000000)
             WHERE id = ?1",
            params![
                id,
                path,
                stamp.ino,
                if more { -1 } else { stamp.size },
                stamp.mtime,
                offset as i64,
                tail(&file, offset)?,
                next,
                found.time
            ],
        )?;
        tx.commit()?;
        Ok(more)
    }

    /// Add new messages between agents to the sessions of both.
    fn read_mail(&mut self) -> Result<()> {
        let path = self.home.join(".local/share/booth/booth.db");
        let ino = match std::fs::metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            other => other?.ino() as i64,
        };
        let store = read_only(&path)?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (known, mut last): (i64, i64) =
            tx.query_row("SELECT ino, last FROM mail", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        if known != ino {
            // A new store numbers its messages from 1 again.
            tx.execute("DELETE FROM texts WHERE rowid & ?1", [MAIL])?;
            tx.execute("UPDATE sessions SET mail = 0", [])?;
            last = 0;
        }
        // risk: a message to a window that has no session id yet is only found under its
        // sender, fine because that lasts seconds; revisit if messages can wait for a new window.
        let mut messages = store.prepare(
            "SELECT m.id, m.sender_name, m.recipient_name, m.body, m.created, s.agent, s.acp, s.project
             FROM messages m JOIN sessions s ON s.id IN (m.sender, m.recipient) WHERE m.id > ?1 ORDER BY m.id",
        )?;
        let mut rows = messages.query([last])?;
        while let Some(r) = rows.next()? {
            last = r.get(0)?;
            let (from, to, body): (String, String, String) = (r.get(1)?, r.get(2)?, r.get(3)?);
            let (created, agent): (i64, String) = (r.get(4)?, r.get(5)?);
            let Some(sid) = r.get::<_, Option<String>>(6)?.filter(|id| valid_id(id)) else { continue };
            tx.execute(
                "INSERT INTO sessions (agent, sid) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                [&one_line(&agent), &sid],
            )?;
            let (id, count): (i64, i64) = tx.query_row(
                "SELECT id, mail FROM sessions WHERE agent = ?1 AND sid = ?2",
                [&one_line(&agent), &sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let first = (id << BITS) + MAIL;
            let end = add(&tx, first + count, &format!("{from} → {to}: {body}"))?;
            tx.execute(
                "UPDATE sessions SET mail = ?2, updated = max(updated, ?3),
                     folder = CASE folder WHEN '' THEN ?4 ELSE folder END WHERE id = ?1",
                params![id, end - first, created, clean_path(&r.get::<_, String>(7)?)],
            )?;
            set_title(&tx, id, Title::Message, &body)?;
        }
        tx.execute("UPDATE mail SET ino = ?1, last = ?2", [ino, last])?;
        Ok(tx.commit()?)
    }

    /// The sessions that went on in another agent, as (agent, id). Only the message store knows
    /// them, as this index can be deleted. If that can't be read, they are listed too.
    fn replaced(&self) -> HashSet<(String, String)> {
        let read = || {
            let store = read_only(&self.home.join(".local/share/booth/booth.db"))?;
            let mut rows =
                store.prepare("SELECT agent, acp FROM sessions WHERE state = 'replaced' AND acp IS NOT NULL")?;
            rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()
        };
        read().unwrap_or_default()
    }

    fn wanted(&self, filter: &Filter) -> Result<Vec<(i64, Session)>> {
        let mut rows = self.db.prepare_cached(
            "SELECT id, agent, sid, title, folder, updated FROM sessions
             WHERE (next > 1 OR mail > 0) AND (?1 IS NULL OR agent = ?1) AND (?2 IS NULL OR updated >= ?2)
             ORDER BY updated DESC, id DESC",
        )?;
        let rows = rows.query_map(params![filter.agent, filter.since], |r| {
            let title: String = r.get(3)?;
            let session = Session {
                agent: r.get(1)?,
                id: r.get(2)?,
                title: if title.is_empty() { "Untitled".into() } else { title },
                folder: r.get::<_, String>(4)?.into(),
                updated: r.get(5)?,
            };
            Ok((r.get(0)?, session))
        })?;
        let mut sessions = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let replaced = self.replaced();
        sessions.retain(|(_, s)| !replaced.contains(&(s.agent.clone(), s.id.clone())));
        if let Some(folder) = &filter.folder {
            sessions.retain(|(_, s)| s.folder.starts_with(folder));
        }
        Ok(sessions)
    }

    /// Newest first.
    pub fn sessions(&self, filter: &Filter) -> Result<Vec<Session>> {
        Ok(self.wanted(filter)?.into_iter().map(|(_, s)| s).collect())
    }

    /// The conversations with a message or title containing all the words, best first.
    /// The last word may be unfinished.
    pub fn search(&self, words: &str, filter: &Filter) -> Result<Vec<Hit>> {
        let Some(query) = query(words) else { return Ok(Vec::new()) };
        let mut sessions: HashMap<i64, Session> = self.wanted(filter)?.into_iter().collect();
        let mut best = self.db.prepare_cached(
            "SELECT rowid, min(rank) AS best FROM texts WHERE texts MATCH ?1 GROUP BY rowid >> ?2 ORDER BY best",
        )?;
        let mut found = Vec::new();
        let mut rows = best.query(params![query, BITS])?;
        while let Some(row) = rows.next()?
            && found.len() < HITS
        {
            let at: i64 = row.get(0)?;
            found.extend(sessions.remove(&(at >> BITS)).map(|session| (at, session)));
        }
        // The + makes this one pass over the matches; looking each row up on its own is slower.
        let mut snippets = self.db.prepare_cached(
            "SELECT rowid, snippet(texts, 0, char(1), char(2), '…', 24) FROM texts
             WHERE texts MATCH ?1 AND +rowid IN (SELECT value FROM json_each(?2))",
        )?;
        let ids = serde_json::to_string(&found.iter().map(|(at, _)| at).collect::<Vec<_>>())?;
        let mut snippets: HashMap<i64, String> = snippets
            .query_map(params![query, ids], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        // Another window may have replaced a text since; then its session is left out.
        let hits = found.into_iter().filter_map(|(at, session)| {
            let (snippet, matches) = unmark(&snippets.remove(&at)?);
            Some(Hit { session, snippet, matches })
        });
        Ok(hits.collect())
    }
}

fn transcript(agent: Agent, id: String, path: PathBuf) -> Option<Transcript> {
    // Anything but a file, such as a pipe, could block forever.
    let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
    Some(Transcript { agent, id, path, stamp: Stamp::of(&meta) })
}

/// Turn the marks around matches into ranges. Indexed text is clean, so it can't contain any itself.
fn unmark(marked: &str) -> (String, Vec<Range<usize>>) {
    let (mut text, mut matches, mut start) = (String::with_capacity(marked.len()), Vec::new(), 0);
    for c in marked.chars() {
        match c {
            '\u{1}' => start = text.len(),
            '\u{2}' => matches.push(start..text.len()),
            c => text.push(c),
        }
    }
    (text, matches)
}

#[cfg(test)]
mod tests {
    use std::{io::Write, time::Instant};

    use serde_json::json;

    use super::*;
    use crate::bus::Bus;

    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }
        fn index(&self) -> PathBuf {
            self.0.path().join("data/search.db")
        }
        fn open(&self) -> History {
            History::open(&self.index(), self.0.path()).unwrap()
        }
        fn fresh(&self) -> History {
            let mut h = self.open();
            h.refresh().unwrap();
            h
        }
        fn claude(&self, id: &str) -> PathBuf {
            self.0.path().join(format!(".claude/projects/-work-app/{id}.jsonl"))
        }
        fn agy(&self, id: &str) -> PathBuf {
            self.0.path().join(format!(".gemini/antigravity-cli/brain/{id}/.system_generated/logs/transcript.jsonl"))
        }
        fn agy_titles(&self, rows: &[(&str, &str, &str, &str)]) {
            let path = self.0.path().join(".gemini/antigravity-cli/conversation_summaries.db");
            let db = Connection::open(path).unwrap();
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS conversation_summaries (conversation_id text PRIMARY KEY, title text,
                 workspace_uris text, parent_conversation_id text)",
            )
            .unwrap();
            for (a, b, c, d) in rows {
                db.execute("INSERT OR REPLACE INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)", [a, b, c, d])
                    .unwrap();
            }
        }
    }

    fn append(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    fn user(text: &str) -> String {
        json!({"type": "user", "cwd": "/work/app", "timestamp": "2026-01-02T03:04:05.678Z", "message": {"content": text}})
            .to_string()
            + "\n"
    }

    fn found(h: &History, words: &str) -> Vec<String> {
        h.search(words, &Filter::default()).unwrap().into_iter().map(|h| h.session.id).collect()
    }

    #[test]
    fn claude_prompts_replies_and_tool_titles_but_not_output() {
        let home = Home::new();
        let path = home.claude("one");
        append(&path, "{\"type\":\"mystery\",\"message\":7}\n[1]\nnot json\n");
        append(&path, &user("fix the walrus parser"));
        append(
            &path,
            &user(
                "<command-message>deploy</command-message><command-name>/deploy</command-name><command-args>penguin</command-args>",
            ),
        );
        append(&path, &user("<local-command-stdout>noisyoutput</local-command-stdout>"));
        for line in [
            json!({"type": "assistant", "cwd": "/work/app/sub", "message": {"content": [
                {"type": "thinking", "thinking": "secretthought"}, {"type": "text", "text": "Patched the lexer"},
                {"type": "tool_use", "name": "Bash", "input": {"command": "cargo nextest", "content": "hugefile"}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "rawresult"}]}}),
            json!({"type": "user", "isMeta": true, "message": {"content": "metanote"}}),
            json!({"type": "ai-title", "aiTitle": "Parser\u{1b}[2J repair"}),
        ] {
            append(&path, &format!("{line}\n"));
        }
        append(&path.with_file_name("one/subagents/agent-x.jsonl"), &user("nestedagent"));
        append(&path.with_file_name("one.orphan-1.jsonl"), &user("orphancopy"));
        let h = home.fresh();
        for words in ["walrus", "parser fix", "/deploy penguin", "lexer", "cargo next", "repair"] {
            assert_eq!(found(&h, words), ["one"], "{words}");
        }
        for words in
            ["noisyoutput", "secretthought", "hugefile", "rawresult", "metanote", "nestedagent", "orphancopy", "2J"]
        {
            assert!(found(&h, words).is_empty(), "{words}");
        }
        let session = Session {
            agent: "claude".into(),
            id: "one".into(),
            title: "Parser repair".into(),
            folder: "/work/app".into(),
            updated: 1_767_323_045_678,
        };
        assert_eq!(h.sessions(&Filter::default()).unwrap(), [session]);
    }

    #[test]
    fn agy_titles_folders_and_subagents() {
        let home = Home::new();
        let lines = [
            json!({"type": "USER_INPUT", "created_at": "2026-01-02T03:04:05Z",
                "content": "<USER_REQUEST>\ncount </USER_REQUEST> otters\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocaltime\n</ADDITIONAL_METADATA>"}),
            json!({"type": "PLANNER_RESPONSE", "content": "Seven", "tool_calls": [
                {"name": "run_command", "args": {"CommandLine": "\"ls \\\"river\\\"\"", "WaitMsBeforeAsync": "5"}}]}),
            json!({"type": "GENERIC", "content": "rawresult"}),
        ];
        for id in ["g1", "g2"] {
            lines.iter().for_each(|l| append(&home.agy(id), &format!("{l}\n")));
        }
        let mut h = home.fresh();
        assert_eq!(found(&h, "otters").len(), 2);
        home.agy_titles(&[
            ("g1", "River\u{202e} census", "[\"file:///work/my%20app\"]", ""),
            ("g2", "Helper", "[]", "g1"),
        ]);
        h.refresh().unwrap();
        for words in ["otters", "seven", "ls river", "census"] {
            assert_eq!(found(&h, words), ["g1"], "{words}");
        }
        assert!(found(&h, "localtime").is_empty() && found(&h, "rawresult").is_empty());
        let s = h.sessions(&Filter::default()).unwrap().remove(0);
        assert_eq!((s.agent.as_str(), s.title.as_str(), s.folder), ("gemini", "River census", "/work/my app".into()));
    }

    #[test]
    fn empty_agy_columns_cost_only_what_they_would_say() {
        let home = Home::new();
        let line = json!({"type": "USER_INPUT", "content": "<USER_REQUEST>otters</USER_REQUEST>"});
        for id in ["g1", "g2", "g3"] {
            append(&home.agy(id), &format!("{line}\n"));
        }
        home.agy_titles(&[("g1", "River census", "[\"file:///work/app\"]", ""), ("g2", "Helper", "[]", "g1")]);
        let path = home.0.path().join(".gemini/antigravity-cli/conversation_summaries.db");
        let db = Connection::open(path).unwrap();
        db.execute("INSERT INTO conversation_summaries (conversation_id) VALUES ('g3')", []).unwrap();
        let h = home.fresh();
        assert_eq!(found(&h, "census"), ["g1"]);
        let mut ids = found(&h, "otters");
        ids.sort();
        assert_eq!(ids, ["g1", "g3"], "g2 is a subagent");
    }

    #[test]
    fn messages_are_found_under_both_sessions() {
        let home = Home::new();
        append(&home.claude("one"), &user("hello"));
        let store = home.0.path().join(".local/share/booth/booth.db");
        let mut a = Bus::join(&store, "/work/app".into(), "claude", None, None).unwrap();
        let b = Bus::join(&store, "/work/app".into(), "qwen", None, None).unwrap();
        a.ready("one").unwrap();
        b.ready("--evil; id").unwrap();
        a.send("qwen", "task", "review the heron branch", None).unwrap();
        let mut h = home.fresh();
        assert_eq!(found(&h, "heron"), ["one"], "an id that isn't safe in a command is left out");
        b.ready("q1").unwrap();
        a.send("qwen", "task", "then the stork branch", None).unwrap();
        h.refresh().unwrap();
        h.refresh().unwrap();
        let mut ids = found(&h, "stork");
        ids.sort();
        assert_eq!(ids, ["one", "q1"]);
        // The transcript going away takes its text along, but not the messages.
        std::fs::remove_file(home.claude("one")).unwrap();
        h.refresh().unwrap();
        assert!(found(&h, "hello").is_empty());
        assert_eq!(found(&h, "heron"), ["one"]);
        // A new store starts over.
        drop((a, b));
        std::fs::rename(&store, store.with_extension("old")).unwrap();
        Bus::join(&store, "/work/app".into(), "claude", None, None).unwrap();
        h.refresh().unwrap();
        assert!(found(&h, "heron").is_empty());
    }

    #[test]
    fn a_session_that_went_on_in_another_agent_leaves_the_list_for_good() {
        let home = Home::new();
        let moved = "Switched from A to B\n\nabout it\n\n=== 0123456789abcdef user\ncount herons\n\n\
            === 0123456789abcdef end";
        append(&home.claude("one"), &user("count herons"));
        let input = format!("<USER_REQUEST>\n{moved}\nand storks\n</USER_REQUEST>");
        append(&home.agy("g1"), &format!("{}\n", json!({"type": "USER_INPUT", "content": input})));
        let store = home.0.path().join(".local/share/booth/booth.db");
        let old = Bus::join(&store, "/work/app".into(), "claude", None, None).unwrap();
        old.ready("one").unwrap();
        let mut new = Bus::join(&store, "/work/app".into(), "gemini", None, None).unwrap();
        new.ready("g1").unwrap();
        let all = |h: &History| h.sessions(&Filter::default()).unwrap();
        assert_eq!(all(&home.fresh()).len(), 2);
        new.replaced(&[("claude".into(), "one".into())]).unwrap();
        old.leave().unwrap();
        for _ in 0..2 {
            let h = home.fresh();
            let [only] = &all(&h)[..] else { panic!("one entry") };
            assert_eq!((only.id.as_str(), only.title.as_str()), ("g1", "count herons"));
            assert_eq!(found(&h, "herons"), ["g1"]);
            // The index can go at any time.
            drop(h);
            std::fs::remove_dir_all(home.index().parent().unwrap()).unwrap();
        }
        assert!(home.claude("one").exists(), "the agent's own file stays");
        Bus::join(&store, "/work/app".into(), "claude", None, Some("one")).unwrap();
        assert_eq!(all(&home.fresh()).len(), 2, "opened again on purpose");
    }

    #[test]
    fn only_new_lines_are_read_and_replaced_files_start_over() {
        let home = Home::new();
        let path = home.claude("one");
        append(&path, &user("alpha"));
        let half = user("bravo");
        append(&path, &half[..half.len() / 2]);
        let mut h = home.fresh();
        let count = |h: &History| h.db.query_row("SELECT count(*) FROM texts", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!((found(&h, "alpha").len(), found(&h, "bravo").len(), count(&h)), (1, 0, 2));
        append(&path, &half[half.len() / 2..]);
        h.refresh().unwrap();
        assert_eq!((found(&h, "bravo").len(), count(&h)), (1, 3));
        // A whole last line counts even without its newline, once.
        append(&path, user("charlie").trim_end());
        h.refresh().unwrap();
        append(&path, "\n");
        h.refresh().unwrap();
        assert_eq!((found(&h, "charlie").len(), count(&h)), (1, 4));
        // Rewritten in place, longer than before.
        std::fs::write(&path, user(&"delta ".repeat(500))).unwrap();
        h.refresh().unwrap();
        assert_eq!((found(&h, "alpha").len(), found(&h, "delta").len(), count(&h)), (0, 1, 2));
        // Swapped for another file of the same size.
        let other = path.with_extension("tmp");
        std::fs::write(&other, user(&"hotel ".repeat(500))).unwrap();
        std::fs::rename(&other, &path).unwrap();
        h.refresh().unwrap();
        assert_eq!((found(&h, "delta").len(), found(&h, "hotel").len()), (0, 1));
        std::fs::remove_file(&path).unwrap();
        h.refresh().unwrap();
        assert!(h.sessions(&Filter::default()).unwrap().is_empty() && count(&h) == 0);
    }

    #[test]
    fn typed_words_are_never_query_syntax() {
        let home = Home::new();
        append(&home.claude("one"), &user("say \"hi\" to body:x AND foo-bar café"));
        append(&home.claude("two"), &user("unrelated"));
        let h = home.fresh();
        for words in ["\"hi", "body:x", "x AND", "foo-bar", "cafe", "CAF", "-- hi", "body:x ^foo", "(foo) *"] {
            assert_eq!(found(&h, words), ["one"], "{words}");
        }
        for words in
            ["", " ", "\"", "* - ^", "NOT zebra", "say OR unrelated", "NEAR(say hi)", "\0", "say\" OR \"unrelated"]
        {
            assert!(found(&h, words).is_empty(), "{words}");
        }
        found(&h, &"many words ".repeat(100_000));
    }

    #[test]
    fn hostile_text_comes_out_clean_with_matches_in_place() {
        let home = Home::new();
        let hostile = "é\u{1}x\u{2} \u{1b}]0;title\u{7}né\u{202e}edle\n\tin \u{1b}[31mhay";
        append(&home.claude("one"), &user(hostile).replace("/work/app", "/work\\u001b[2J/app\\n"));
        append(&home.claude("$(touch x)"), &user("needle"));
        append(&home.claude("-rf"), &user("needle"));
        let h = home.fresh();
        assert_eq!(found(&h, "needle"), ["one"], "ids that aren't safe in a command are left out");
        let hits = h.search("needle hay", &Filter::default()).unwrap();
        assert_eq!(hits.len(), 1);
        let hit = &hits[0];
        assert_eq!(hit.snippet, "éx néedle in hay");
        assert_eq!(hit.matches.iter().map(|m| &hit.snippet[m.clone()]).collect::<Vec<_>>(), ["néedle", "hay"]);
        assert_eq!((hit.session.title.as_str(), hit.session.folder.to_str()), ("éx néedle in hay", Some("/work/app")));
    }

    #[test]
    fn filters_and_order() {
        let home = Home::new();
        for (id, folder, year) in [("a", "/work/app", 2024), ("b", "/work/app/sub", 2026), ("c", "/work/apple", 2025)] {
            let line = user("same words").replace("/work/app", folder).replace("2026", &year.to_string());
            append(&home.claude(id), &line);
        }
        let h = home.fresh();
        let ids = |f: Filter| h.sessions(&f).unwrap().into_iter().map(|s| s.id).collect::<Vec<_>>();
        assert_eq!(ids(Filter::default()), ["b", "c", "a"]);
        assert_eq!(ids(Filter { folder: Some("/work/app".into()), ..Filter::default() }), ["b", "a"]);
        assert_eq!(ids(Filter { since: Some(1_736_000_000_000), ..Filter::default() }), ["b"]);
        assert!(ids(Filter { agent: Some("gemini".into()), ..Filter::default() }).is_empty());
        let filter = Filter { folder: Some("/work/apple".into()), ..Filter::default() };
        assert_eq!(h.search("same", &filter).unwrap().len(), 1);
    }

    #[test]
    fn the_index_is_private_and_two_windows_can_build_it() {
        let home = Home::new();
        for i in 0..40 {
            append(&home.claude(&format!("s{i}")), &user("shared words").repeat(20));
        }
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| home.fresh());
            }
        });
        let h = home.open();
        assert_eq!(found(&h, "shared").len(), 40);
        let texts: i64 = h.db.query_row("SELECT count(*) FROM texts", [], |r| r.get(0)).unwrap();
        assert_eq!(texts, 40 * 21, "nothing is indexed twice");
        for file in std::fs::read_dir(home.index().parent().unwrap()).unwrap() {
            assert_eq!(file.unwrap().metadata().unwrap().mode() & 0o077, 0);
        }
        assert_eq!(home.index().parent().unwrap().metadata().unwrap().mode() & 0o077, 0);
    }

    #[test]
    fn a_pipe_in_place_of_a_transcript_is_skipped() {
        let home = Home::new();
        append(&home.claude("one"), &user("hello"));
        assert!(std::process::Command::new("mkfifo").arg(home.claude("pipe")).status().unwrap().success());
        assert_eq!(found(&home.fresh(), "hello"), ["one"]);
    }

    /// 400 conversations and 300 MB, mostly tool output, as real ones are.
    #[test]
    #[ignore = "slow; run with: cargo test --release -- --ignored --nocapture load"]
    fn load() {
        let home = Home::new();
        let mut seed = 1u64;
        let mut words = |n: usize| {
            let mut out = String::new();
            for _ in 0..n {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                // Squaring makes some words much more common than others, as in real text.
                let r = (seed >> 33) % 1000;
                _ = write!(out, "{}{} ", ["the", "co", "in", "re", "s"][(r % 5) as usize], r * r / 100);
            }
            out
        };
        for i in 0..400 {
            let mut text = String::new();
            for _ in 0..60 {
                text += &user(&words(60));
                text += &format!(
                    "{}\n",
                    json!({"type": "assistant", "message": {"content": [{"type": "text", "text": words(120)}]}})
                );
                text += &format!(
                    "{}\n",
                    json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "x ".repeat(5500)}]}})
                );
            }
            append(&home.claude(&format!("s{i}")), &text);
        }
        let start = Instant::now();
        let mut h = home.fresh();
        println!("first refresh {:?}, index {} MB", start.elapsed(), home.index().metadata().unwrap().len() >> 20);
        let start = Instant::now();
        h.refresh().unwrap();
        println!("nothing new {:?}", start.elapsed());
        for words in ["the0", "t", "th", "the", "the0 co0", "re81 in", "s9801", "the0 co0 in0 re0 s", "nothing"] {
            let start = Instant::now();
            let hits = h.search(words, &Filter::default()).unwrap().len();
            let took = start.elapsed();
            println!("{words:20} {hits} hits {took:?}");
            assert!(took < Duration::from_millis(100), "{words} took {took:?}");
        }
    }
}
