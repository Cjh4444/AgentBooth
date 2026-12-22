//! How long the agent's prompt cache stays warm. Agents don't say, but Claude
//! Code's own transcript records when each response came and how long its cache lasts.

use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use ratatui::style::{Color, Style};
use serde_json::Value;

use crate::{
    bus::now,
    history::valid_id,
    text::{Spans, dim},
};

/// How much of the end of a transcript is searched.
const TAIL: u64 = 2 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept {
    /// Unix ms.
    until: i64,
    ttl: i64,
}

#[derive(Default)]
pub struct Cache {
    kept: Option<Kept>,
    /// A response may have come since the last look.
    pub due: bool,
    running: Option<Receiver<Option<Kept>>>,
}

impl Cache {
    /// Look again if there's reason to. Never waits.
    pub fn poll(&mut self, home: &Path, session: &str) {
        if let Some(running) = &self.running {
            match running.try_recv() {
                Err(TryRecvError::Empty) => return,
                done => self.kept = done.ok().flatten(),
            }
            self.running = None;
        }
        if std::mem::take(&mut self.due) && valid_id(session) {
            let (home, session) = (home.to_owned(), session.to_owned());
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || _ = tx.send(look(&home, &session)));
            self.running = Some(rx);
        }
    }

    pub fn text(&self) -> Option<Spans> {
        let (text, style) = shown(self.kept?, now());
        Some(crate::status::labelled("cache", text, style))
    }
}

fn shown(kept: Kept, now: i64) -> (String, Style) {
    // A clock that is off can't add time.
    let left = (kept.until - now).min(kept.ttl) / 1000;
    if left <= 0 {
        return ("expired".into(), dim());
    }
    let color = if left * 1000 <= kept.ttl / 10 { Color::Yellow } else { Color::Green };
    let text = if left >= 60 { format!("{}m", left / 60) } else { format!("{left}s") };
    (text, Style::new().fg(color))
}

fn look(home: &Path, session: &str) -> Option<Kept> {
    let folders = std::fs::read_dir(home.join(".claude/projects")).ok()?;
    let files = folders.flatten().map(|f| f.path().join(format!("{session}.jsonl")));
    let newest = files.filter_map(|p| Some((p.metadata().ok().filter(|m| m.is_file())?.modified().ok()?, p))).max()?;
    let mut file = std::fs::File::open(newest.1).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    last_response(&String::from_utf8_lossy(&tail))
}

/// When the cache the newest response used runs out. Reading a cache renews it,
/// but only writing one says how long it lasts.
fn last_response(tail: &str) -> Option<Kept> {
    let mut newest: Option<(Value, String)> = None;
    let mut ttl = None;
    // The first line may be cut in half, and so may the last; neither will parse.
    for line in tail.lines().rev().filter(|l| l.contains("\"usage\"")) {
        let Ok(line) = serde_json::from_str::<Value>(line) else { continue };
        let message = &line["message"];
        if line["type"] != "assistant" || line["isSidechain"] == true || message["model"] == "<synthetic>" {
            continue;
        }
        let count = |field: &str| message["usage"].pointer(field).and_then(Value::as_u64).unwrap_or(0);
        let Some(time) = line["timestamp"].as_str() else { continue };
        match &mut newest {
            None if count("/cache_read_input_tokens") + count("/cache_creation_input_tokens") == 0 => return None,
            None => newest = Some((message["id"].clone(), time.to_owned())),
            // One response takes several lines. The first is nearest to when the cache was used.
            Some((id, first)) if *id == message["id"] => *first = time.to_owned(),
            Some(_) if ttl.is_some() => break,
            Some(_) => {}
        }
        if ttl.is_none() {
            ttl = [("1h", 3_600_000), ("5m", 300_000)]
                .into_iter()
                .find(|(name, _)| count(&format!("/cache_creation/ephemeral_{name}_input_tokens")) > 0)
                .map(|(_, ms)| ms);
        }
    }
    let (_, time) = newest?;
    let ttl = ttl?;
    let at: i64 = rusqlite::Connection::open_in_memory()
        .ok()?
        .query_row("SELECT CAST(unixepoch(?1, 'subsec') * 1000 AS INTEGER)", [time], |r| r.get(0))
        .ok()?;
    Some(Kept { until: at.checked_add(ttl)?, ttl })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn line(id: &str, time: &str, read: u64, hour: u64, five: u64) -> String {
        json!({"type": "assistant", "isSidechain": false, "timestamp": time, "message": {"id": id, "model": "m",
            "usage": {"cache_read_input_tokens": read, "cache_creation_input_tokens": hour + five,
                "cache_creation": {"ephemeral_1h_input_tokens": hour, "ephemeral_5m_input_tokens": five}}}})
        .to_string()
    }

    #[test]
    fn the_newest_response_sets_the_time_and_the_last_write_the_length() {
        let lines = [
            line("a", "1970-01-01T00:00:01Z", 0, 5, 0),
            line("b", "1970-01-01T00:00:10.500Z", 5, 0, 0),
            line("b", "1970-01-01T00:00:20Z", 5, 0, 0),
            line("side", "1970-01-01T00:09:00Z", 5, 0, 9).replace("\"isSidechain\":false", "\"isSidechain\":true"),
            line("banner", "1970-01-01T00:09:00Z", 0, 0, 0).replace("\"m\"", "\"<synthetic>\""),
            "{\"type\":\"assistant\",\"usage\"".into(),
        ];
        assert_eq!(last_response(&lines.join("\n")), Some(Kept { until: 3_610_500, ttl: 3_600_000 }));
        let short = line("c", "1970-01-01T00:00:01Z", 0, 0, 7);
        assert_eq!(last_response(&short), Some(Kept { until: 301_000, ttl: 300_000 }));
        assert_eq!(last_response(&line("d", "1970-01-01T00:00:01Z", 0, 0, 0)), None, "nothing was cached");
        assert_eq!(last_response(&line("e", "\u{1b}[2J", 0, 1, 0)), None);
        assert_eq!(last_response(""), None);
    }

    #[test]
    fn counts_down_and_says_when_it_is_over() {
        let kept = Kept { until: 3_600_000, ttl: 3_600_000 };
        let at = |now| shown(kept, now);
        assert_eq!(at(0), ("60m".into(), Style::new().fg(Color::Green)));
        assert_eq!(at(-9_999_999).0, "60m", "the clock was wrong");
        assert_eq!(at(3_300_000), ("5m".into(), Style::new().fg(Color::Yellow)));
        assert_eq!(at(3_559_000).0, "41s");
        assert_eq!(at(3_600_000).0, "expired");
    }

    #[test]
    fn only_this_sessions_transcript_is_read() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".claude/projects/-p");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("s1.jsonl"), line("a", "2100-01-01T00:00:00Z", 0, 5, 0)).unwrap();
        std::fs::write(home.path().join("secret.jsonl"), line("a", "2100-01-01T00:00:00Z", 0, 5, 0)).unwrap();
        assert!(look(home.path(), "s1").is_some() && look(home.path(), "s2").is_none());
        let mut cache = Cache { due: true, ..Cache::default() };
        cache.poll(home.path(), "../../../secret");
        assert!(cache.running.is_none(), "an id can't lead out of the folder");
        cache.due = true;
        while cache.text().is_none() {
            cache.poll(home.path(), "s1");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
