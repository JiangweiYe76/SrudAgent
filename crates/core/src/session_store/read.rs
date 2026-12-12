use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::session_event::{Logged, SessionEvent};

/// One record read back, with the line it came from.
///
/// The line number is what makes a skipped record reportable: a log that has
/// lost a record is worth pointing at.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadEntry {
    /// One-based, counting every line in the file.
    pub line: usize,
    /// When the line was written.
    pub time: DateTime<Utc>,
    /// What happened.
    pub event: SessionEvent,
}

/// A line that could not be read, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedLine {
    /// One-based, as [`ReadEntry::line`].
    pub line: usize,
    /// The text that did not parse.
    pub text: String,
    /// What was wrong with it.
    pub reason: SkipReason,
}

/// Why a line was not read as a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The line is not JSON, or not a record this build knows.
    ///
    /// Skipped rather than fatal because the format is versioned and a newer
    /// build may have written a variant this one does not have. A log with such
    /// a line is still a log with every other line readable.
    Unrecognised,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unrecognised => f.write_str("not a record this build knows"),
        }
    }
}

/// What reading a log produced.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadLog {
    /// The records that were read, in order.
    pub entries: Vec<ReadEntry>,
    /// The lines that were not, in order.
    pub skipped: Vec<SkippedLine>,
}

/// Reads a log back.
///
/// # Errors
///
/// Fails only if the file cannot be opened. A line that does not parse is
/// reported in [`ReadLog::skipped`] and does not fail the read: one unreadable
/// line must not cost the reader every other line, which is the difference
/// between a partially-read session and no session at all.
pub async fn read(path: impl AsRef<Path>) -> Result<ReadLog, io::Error> {
    let path = path.as_ref();
    let attachments = super::attachments::directory_for(path);
    let file = tokio::fs::File::open(path).await?;
    let mut lines = BufReader::new(file).lines();

    let mut log = ReadLog::default();
    let mut number = 0;
    while let Some(line) = lines.next_line().await? {
        number += 1;
        // A trailing newline leaves one empty line, which is not a record.
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Logged>(&line) {
            Ok(logged) => {
                let mut event = logged.event;
                super::attachments::resolve(&mut event, &attachments).await;
                log.entries.push(ReadEntry {
                    line: number,
                    time: logged.time,
                    event,
                });
            }
            Err(_) => log.skipped.push(SkippedLine {
                line: number,
                text: line,
                reason: SkipReason::Unrecognised,
            }),
        }
    }

    Ok(log)
}
