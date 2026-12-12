use std::io;
use std::path::{Path, PathBuf};

use tokio::io::AsyncWriteExt;

use crate::session_event::{Logged, SessionEvent};
use crate::session_log::{describe, RecordError};
use crate::types::{ResponseItem, TurnEndReason, TurnId};

use super::read::{read, ReadLog};

/// Where one session's log lives, and what to write in it.
///
/// Holds the open file rather than a path it reopens per record: the log is
/// written once per history entry, and reopening to append would put a syscall
/// on a path the turn loop takes between a model call and the next one.
///
/// One writer at a time is the only requirement — the log is append-only and a
/// turn runs one step at a time. `&self` throughout rather than `&mut self` so a
/// turn loop can hold one by reference for its whole run, the way it already
/// holds a sink, instead of threading a mutable borrow through five functions.
///
/// The lock is tokio's, not std's, and the reason is not a preference: a write is
/// a syscall, so the guard is held across an `.await`, and a `std::sync::MutexGuard`
/// is not `Send`. Holding one would make every future that touched this type
/// unsendable and `tokio::spawn` would reject the turn outright.
#[derive(Debug)]
pub struct SessionLogWriter {
    file: tokio::sync::Mutex<tokio::fs::File>,
    path: PathBuf,
    attachments: PathBuf,
}

impl SessionLogWriter {
    /// Opens a session's log, creating it and its directories if needed.
    ///
    /// # Errors
    ///
    /// Fails if the directory cannot be created or the file cannot be opened. A
    /// session that cannot record is a session that cannot be recovered, so this
    /// is reported rather than papered over — the caller decides whether to
    /// refuse the session or to run without a log.
    pub async fn create(path: impl Into<PathBuf>) -> Result<Self, io::Error> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await?;

        Ok(Self {
            file: tokio::sync::Mutex::new(file),
            attachments: super::attachments::directory_for(&path),
            path,
        })
    }

    /// The file being written.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes one record and flushes it.
    ///
    /// The line is stamped here, with the moment of the write: a reader places a
    /// record by when it reached the log.
    ///
    /// Returns only once the record is on disk. A caller that emits after this
    /// returns is therefore emitting something already durable.
    ///
    /// # Errors
    ///
    /// Fails if the record cannot be written or flushed. The error is returned
    /// rather than swallowed: a log that silently stopped accepting records
    /// would produce a session that looks fine and cannot be recovered.
    pub async fn record(&self, entry: &SessionEvent) -> Result<(), io::Error> {
        // A recorded image is moved into an attachment file first, so the line
        // written here carries a reference rather than megabytes of base64.
        let mut entry = entry.clone();
        super::attachments::offload(&mut entry, &self.attachments).await;
        let mut line = serde_json::to_string(&Logged::now(entry)).map_err(io::Error::other)?;
        line.push('\n');

        // Serialising before taking the lock: nothing here needs the file, and
        // the lock is held across two awaits below.
        let mut file = self.file.lock().await;
        file.write_all(line.as_bytes()).await?;
        file.flush().await
    }

    /// Records a turn's end.
    ///
    /// # Errors
    ///
    /// As [`SessionLogWriter::record`].
    pub async fn end_turn(&self, turn_id: TurnId, reason: TurnEndReason) -> Result<(), io::Error> {
        self.record(&SessionEvent::TurnEnded {
            turn_id,
            reason,
            error: None,
        })
        .await
    }

    /// Records one history entry, already stamped with its turn and message.
    ///
    /// # Errors
    ///
    /// As [`SessionLogWriter::record`].
    pub async fn record_item(
        &self,
        turn_id: TurnId,
        message_id: Option<crate::session_event::MessageId>,
        item: &ResponseItem,
    ) -> Result<(), io::Error> {
        self.record(&SessionEvent::item(turn_id, message_id, item.clone()))
            .await
    }

    /// The last turn the log opened, and never discarded.
    ///
    /// Read back from the file rather than remembered, so a session resumed in
    /// this process and one written by another agree on which turn is its last.
    /// A turn that has opened but not ended counts: it is the latest, and a
    /// client replacing it will be interrupting it.
    ///
    /// # Errors
    ///
    /// As [`read`]. `None` when the log opened no turn, or discarded all of them.
    pub async fn last_turn(&self) -> Result<Option<TurnId>, io::Error> {
        let log = read(&self.path).await?;
        Ok(last_turn_of(&log))
    }

    /// The last turn the log opened and never discarded, for a caller that
    /// already knows one exists.
    ///
    /// # Errors
    ///
    /// As [`SessionLogWriter::last_turn`].
    pub async fn last_turn_id(&self) -> Result<TurnId, io::Error> {
        self.last_turn()
            .await?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the log opened no turn"))
    }
}

/// The last turn a log holds, ignoring the ones it discarded.
fn last_turn_of(log: &ReadLog) -> Option<TurnId> {
    let mut last = None;
    let mut discarded: Vec<TurnId> = Vec::new();
    for entry in &log.entries {
        match &entry.event {
            SessionEvent::TurnStarted { turn_id } => last = Some(*turn_id),
            SessionEvent::TurnDiscarded { turn_id } => discarded.push(*turn_id),
            _ => {}
        }
    }
    last.filter(|turn_id| !discarded.contains(turn_id))
}

/// Something outside a turn that records to a session's log.
///
/// The turn loop records through [`SessionLog`] and does so on the event sink's
/// timeline. A discard is not part of a turn — it takes one back — so it is
/// reported to the client by its caller instead, and the client has no log to
/// write to.
#[async_trait::async_trait]
pub trait SessionWriter: Send + Sync {
    /// Writes one record, returning only once it is durable.
    ///
    /// # Errors
    ///
    /// Fails if the record could not be written. Reported rather than swallowed
    /// for the reason [`SessionLog`] gives: a log that quietly stopped accepting
    /// records describes a session that cannot be recovered.
    async fn record(&self, entry: &SessionEvent) -> Result<(), RecordError>;
}

#[async_trait::async_trait]
impl SessionWriter for SessionLogWriter {
    async fn record(&self, entry: &SessionEvent) -> Result<(), RecordError> {
        SessionLogWriter::record(self, entry)
            .await
            .map_err(|source| RecordError::Io {
                what: describe(entry),
                source,
            })
    }
}
