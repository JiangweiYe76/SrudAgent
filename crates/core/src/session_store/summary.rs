use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::session_event::{Logged, SessionEvent};
use crate::types::SessionId;

use super::loader::LoadError;
use super::read::{read, ReadLog};

/// What a log says about the session it holds.
///
/// Enough to list a session without opening it: [`load`] also reads every entry
/// to rebuild a history and to close what the log left open, and a client
/// listing every session pays that once per session.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    /// The session the log belongs to.
    pub session_id: SessionId,
    /// The directory the session works in.
    pub cwd: PathBuf,
    /// The last title the log recorded, if it recorded one.
    pub title: Option<String>,
    /// When the log was last written to, which is when the session last did
    /// anything.
    pub updated_at: DateTime<Utc>,
}

/// Reads just enough of a session's log to describe it.
///
/// # Errors
///
/// As [`load`]. A log that cannot be read describes no session, and a caller
/// listing every log skips it rather than failing over one.
pub async fn summarize(path: impl AsRef<Path>) -> Result<Summary, LoadError> {
    summarize_log(&read(path).await?)
}

fn summarize_log(log: &ReadLog) -> Result<Summary, LoadError> {
    let mut title = None;
    let mut updated_at = None;
    let mut session = None;
    for entry in &log.entries {
        match &entry.event {
            SessionEvent::Session {
                session_id, cwd, ..
            } => {
                session = Some((*session_id, cwd.clone()));
            }
            SessionEvent::Title { title: last } => title = last.clone(),
            // Everything else is the session doing its work, which a description
            // of the session has no use for. The model is not part of a
            // description either: it is what the *conversation* runs on, and a
            // listing only names sessions.
            SessionEvent::Model { .. }
            | SessionEvent::Thinking { .. }
            | SessionEvent::Sandbox { .. }
            | SessionEvent::Approval { .. }
            | SessionEvent::System { .. }
            | SessionEvent::TurnStarted { .. }
            | SessionEvent::StepStarted { .. }
            | SessionEvent::StepEnded { .. }
            | SessionEvent::Item { .. }
            | SessionEvent::TurnEnded { .. }
            | SessionEvent::UsageRecorded { .. }
            | SessionEvent::TurnDiscarded { .. }
            | SessionEvent::Compaction { .. } => {}
        }
        updated_at = Some(entry.time);
    }

    let (session_id, cwd) = session.ok_or(LoadError::NoSession)?;
    // Unreachable alongside the line above, which a log can only pass by holding a
    // record, and that record is an entry the loop took the time of. Reported as
    // the same absence rather than unwrapped, so a log that somehow got here is a
    // log describing no session rather than a panic.
    let updated_at = updated_at.ok_or(LoadError::NoSession)?;
    Ok(Summary {
        session_id,
        cwd,
        title,
        updated_at,
    })
}

/// What a log's session record says about where its session began.
#[derive(Debug, Clone, PartialEq)]
pub struct Origin {
    /// The session the log belongs to.
    pub session_id: SessionId,
    /// The directory the session works in.
    pub cwd: PathBuf,
}

/// Reads just the session record of a session's log.
///
/// Enough to say where a session lived — a delete deciding whose files it may
/// remove — without paying for the conversation that makes up the rest of the
/// file: the record is written once, at the head, so the read stops there
/// rather than parsing every line the way [`summarize`] does.
///
/// # Errors
///
/// As [`read`], or when the log holds no session record. A line that does not
/// parse is skipped rather than failing the read, for the same reason
/// [`read`] skips one.
pub async fn origin(path: impl AsRef<Path>) -> Result<Origin, LoadError> {
    let file = tokio::fs::File::open(path).await?;
    let mut lines = BufReader::new(file).lines();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(logged) = serde_json::from_str::<Logged>(&line) else {
            continue;
        };
        if let SessionEvent::Session {
            session_id, cwd, ..
        } = logged.event
        {
            return Ok(Origin { session_id, cwd });
        }
    }

    Err(LoadError::NoSession)
}
