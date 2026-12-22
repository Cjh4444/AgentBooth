//! Stand-in for the real index over past conversations: same interface, made-up
//! sessions. To be replaced whole when the index is merged.

use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::Result;

#[derive(Clone, Debug)]
pub struct Session {
    /// What acpx calls the agent, such as `claude`.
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
    /// This folder and any inside it.
    pub folder: Option<PathBuf>,
    pub since: Option<i64>,
}

pub struct History {
    sessions: Vec<Session>,
}

impl History {
    pub fn open(_path: &Path, home: &Path) -> Result<Self> {
        let session = |agent: &str, id: &str, title: &str, updated| Session {
            agent: agent.into(),
            id: id.into(),
            title: title.into(),
            folder: home.join("made-up-project"),
            updated,
        };
        let sessions = vec![
            session("claude", "made-up-1", "Made-up session one", 1_760_000_000_000),
            session("gemini", "made-up-2", "Made-up session two", 1_750_000_000_000),
        ];
        Ok(Self { sessions })
    }

    pub fn refresh(&mut self) -> Result<()> {
        Ok(())
    }

    pub fn sessions(&self, filter: &Filter) -> Result<Vec<Session>> {
        let wanted = |s: &&Session| {
            filter.agent.as_ref().is_none_or(|a| *a == s.agent)
                && filter.folder.as_ref().is_none_or(|f| s.folder.starts_with(f))
                && filter.since.is_none_or(|t| s.updated >= t)
        };
        Ok(self.sessions.iter().filter(wanted).cloned().collect())
    }

    pub fn search(&self, words: &str, filter: &Filter) -> Result<Vec<Hit>> {
        let hit = |session: Session| {
            let at = session.title.find(words)?;
            Some(Hit {
                snippet: session.title.clone(),
                matches: std::iter::once(at..at + words.len()).collect(),
                session,
            })
        };
        Ok(self.sessions(filter)?.into_iter().filter_map(hit).collect())
    }
}
