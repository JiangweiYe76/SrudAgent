//! Writing a session's log: the append-only record behind every session.
//!
//! # The ordering rule
//!
//! A record is written and flushed **before** the event announcing it goes out.
//! The other order loses data: a crash in between leaves the consumer showing
//! something the log does not have, and rebuilding from the log drops it.
//!
//! That rule is not left to the caller. [`SessionLogWriter::record`] performs the
//! write, the flush, and only then returns so the caller may emit — and the turn
//! loop reaches the sink through exactly one call. Six write sites each remembering
//! the order would be six chances to get it backwards, and the mistake is
//! invisible until a crash, which no test reproduces by accident.
//!
//! # What is not here
//!
//! No index, no lookup, no recovery. This writes a log and reads it back; what a
//! consumer builds from that is its own business.

use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use srud_sandbox::SandboxLevel;

use crate::context;
use crate::session_event::{Logged, SessionEvent};
use crate::session_log::{describe, RecordError};
use crate::types::{ResponseItem, Role, SessionId, TurnEndReason, TurnId};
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
        let mut line =
            serde_json::to_string(&Logged::now(entry.clone())).map_err(io::Error::other)?;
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

/// The turn number a log's session has reached, one past its highest.
///
/// Every record that names a turn counts, including turns that were discarded:
/// a discarded number is not handed out again, or a new turn would inherit the
/// record that took the old one back.
fn next_turn_of(log: &ReadLog) -> TurnId {
    let highest = log
        .entries
        .iter()
        .filter_map(|entry| entry.event.turn_id())
        .map(|id| id.0)
        .max()
        .unwrap_or(0);
    TurnId(highest.saturating_add(1))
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

/// A session rebuilt from its log.
///
/// A log is a sequence of events; a session needs the history the model saw, and
/// a client being shown the session needs the conversation it was part of. Those
/// are not the same list — the env-context block is in one and not the other — so
/// both are built here rather than left to each caller to filter, and the repairs
/// that make them usable are decided once.
#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    /// The session the log names.
    pub session_id: SessionId,
    /// The directory the session works in.
    pub cwd: PathBuf,
    /// The format version the log was written at.
    ///
    /// Carried rather than checked: a newer log is read for what this build
    /// understands and the rest skipped, so the session is partially recovered
    /// instead of refused.
    pub version: u32,
    /// The title, as last set.
    pub title: Option<String>,
    /// The model the session runs on, as last chosen.
    ///
    /// Carried rather than resolved: the log says what the session ran on, and a
    /// provider that has since been deleted does not change what already
    /// happened. A caller offering the choice again is the one that decides how
    /// to present a reference that no longer resolves.
    pub model: Option<String>,
    /// The thinking level the session sends, as last chosen. `None` when the
    /// session never chose one, or when thinking stopped being controlled.
    pub thinking: Option<String>,
    /// The system instruction the log says was sent, as last recorded.
    ///
    /// A session started again from this log keeps this instruction rather than
    /// rendering a new one: it is the front of the request prefix, and the
    /// conversation it continues was cached on these bytes.
    pub instruction: Option<String>,
    /// The sandbox level the session runs under, as last chosen.
    pub sandbox: SandboxLevel,
    /// The history the model should see next, oldest first.
    pub history: Vec<ResponseItem>,
    /// What a client replaying the session should be shown, oldest first.
    pub conversation: Vec<SessionEvent>,
    /// The summary the history was compacted into, when a compaction happened.
    ///
    /// The records before the compaction are not part of the history, but they
    /// are still replayed: the model no longer reads those turns, and a reader
    /// may still want them.
    pub compaction: Option<String>,
    /// How many turns a replayed conversation has before the compaction.
    ///
    /// A client places the summary after them: everything before is kept for
    /// reading, and everything after is what the model still receives.
    pub compaction_after_turns: Option<u32>,
    /// How each turn ended, oldest first.
    ///
    /// A client being shown a session has no `session/prompt` response to close
    /// its turns, so the ends are read from here: a turn left without an end
    /// record is in [`repairs`], and its reason is the one written there.
    pub turn_ends: Vec<TurnEnd>,
    /// Records to append before the session runs again, closing what the log left
    /// open.
    pub repairs: Vec<SessionEvent>,
    /// The turn id the session hands out next.
    ///
    /// Read from the log rather than restarted at one: turn ids are the session's
    /// running turn number, so a resumed session has to continue after the last
    /// turn the log holds.
    pub next_turn: TurnId,
}

/// How one recorded turn ended.
///
/// The reason and the model client's words travel together because a reader is
/// told both at once: a client replaying a session shows the failure where the
/// answer would have been, and needs the sentence next to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnd {
    /// Which turn.
    pub turn_id: TurnId,
    /// Why it stopped.
    pub reason: TurnEndReason,
    /// The failure as the model client reported it, when it said anything.
    pub error: Option<String>,
}

/// Why a log could not be rebuilt into a session.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// The log could not be read.
    #[error("cannot read the session log: {0}")]
    Io(#[from] io::Error),

    /// The log holds no session record, so it names no session.
    #[error("the session log has no session record")]
    NoSession,
}

/// Reads a session's log and rebuilds the session it describes.
///
/// For a session that stopped. What its log is missing was lost, so it is
/// repaired; a session that is still open wants [`load_running`], where what is
/// missing has simply not happened yet.
///
/// # Errors
///
/// Fails if the log cannot be read, or if it holds no session record — without
/// one there is no id and no directory to work in.
pub async fn load(path: impl AsRef<Path>) -> Result<Loaded, LoadError> {
    rebuild(&read(path).await?, true)
}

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

/// Rebuilds a session that has not stopped.
///
/// Nothing is repaired: a turn with no end is one still running, and a call with
/// no result is one still out. This is what a client loading a session another
/// client already has open is shown.
///
/// # Errors
///
/// As [`load`].
pub async fn load_running(path: impl AsRef<Path>) -> Result<Loaded, LoadError> {
    rebuild(&read(path).await?, false)
}

/// Rebuilds the session a log describes.
///
/// `stopped` says whether a log that stops mid-turn is read as a session that
/// stopped, and so needs its gaps repaired, or as one that is still going.
fn rebuild(log: &ReadLog, stopped: bool) -> Result<Loaded, LoadError> {
    let Some((session_id, cwd, version)) =
        log.entries.iter().find_map(|entry| match &entry.event {
            SessionEvent::Session {
                session_id,
                cwd,
                version,
            } => Some((*session_id, cwd.clone(), *version)),
            _ => None,
        })
    else {
        return Err(LoadError::NoSession);
    };

    // The summary the last compaction stood in for the history, when one ran.
    // The last compaction, and where its record sits. The summary stands in for
    // the history before it, while the conversation before it is still replayed:
    // the model no longer reads those turns, but a reader may still want them.
    let compaction_at = log
        .entries
        .iter()
        .rposition(|entry| matches!(entry.event, SessionEvent::Compaction { .. }));
    let compaction = compaction_at.and_then(|index| match &log.entries[index].event {
        SessionEvent::Compaction { summary } => Some(summary.clone()),
        _ => None,
    });

    let mut title = None;
    // The model the session runs on, as last chosen. Read here for the same
    // reason the title is: it changes after the session exists, so the last
    // record is the only one that says what is true now.
    let mut model = None;
    // The thinking level the session sends, as last chosen. Same rule: the last
    // record is what is true now.
    let mut thinking = None;
    // The system instruction, as last recorded. The last one wins: the format
    // allows a later record to replace a changed instruction, and a reader
    // rebuilding a request takes the one that was sent last.
    let mut instruction = None;
    // The sandbox level the session runs under, as last chosen. An absent record
    // means the session never wrote one, and the default level applies.
    let mut sandbox = SandboxLevel::default();
    // Every recorded entry, with the turn it was written in and where it sits.
    let mut items: Vec<(usize, TurnId, &SessionEvent)> = Vec::new();
    let mut turn_ends: Vec<TurnEnd> = Vec::new();
    let mut discarded: Vec<TurnId> = Vec::new();

    for (index, entry) in log.entries.iter().enumerate() {
        match &entry.event {
            SessionEvent::Title { title: last } => title = last.clone(),
            SessionEvent::Model { model: last } => model = last.clone(),
            SessionEvent::Thinking { level } => thinking = level.clone(),
            SessionEvent::System { content } => instruction = Some(content.clone()),
            SessionEvent::Sandbox { mode } => sandbox = *mode,
            // What the record says travels in `compaction` above; the record
            // itself is only the boundary history stops at.
            SessionEvent::Compaction { .. } => {}
            SessionEvent::TurnEnded {
                turn_id,
                reason,
                error,
            } => {
                // A turn ends once. A log carrying a second end for one is
                // damaged, and the first is the one that says what happened, so
                // a client is never shown two reasons for the same turn.
                if !turn_ends.iter().any(|end| end.turn_id == *turn_id) {
                    turn_ends.push(TurnEnd {
                        turn_id: *turn_id,
                        reason: *reason,
                        error: error.clone(),
                    });
                }
            }
            SessionEvent::TurnDiscarded { turn_id } => discarded.push(*turn_id),
            // Usage and step boundaries are not history — `history_item` keeps
            // them out of what the model is re-sent — but they belong to the
            // conversation: a client replaying the session wants each step's
            // cost and boundaries where they happened.
            SessionEvent::Item { turn_id, .. }
            | SessionEvent::UsageRecorded { turn_id, .. }
            | SessionEvent::StepStarted { turn_id, .. }
            | SessionEvent::StepEnded { turn_id, .. } => {
                items.push((index, *turn_id, &entry.event));
            }
            SessionEvent::Session { .. } | SessionEvent::TurnStarted { .. } => {}
        }
    }

    let mut kept: Vec<(usize, &SessionEvent)> = Vec::new();
    // The turns an entry still in the history belongs to, in the order they
    // appear: the only turns a reader can still be missing the end of.
    let mut held: Vec<TurnId> = Vec::new();
    // Set once a discarded turn's answer begins: everything from there on is
    // output that turn produced, and stops being read. Later turns still written
    // are their own history, and keep it.
    let mut cutting = false;
    for (index, turn_id, event) in &items {
        // A discarded turn gives back the message it answered and every image
        // that came with it, and nothing else. Its first other entry is the one
        // point in the history where what it was asked ends and what it answered
        // begins, so the cut is taken there rather than counted. A turn that
        // answered nothing gives nothing back: what it was asked stays, and there
        // is nothing after it to cut.
        let mine = discarded.contains(turn_id);
        let asked = !matches!(
            event,
            SessionEvent::StepStarted { .. } | SessionEvent::StepEnded { .. }
        ) && matches!(
            event.history_item(),
            None | Some(ResponseItem::Message {
                role: Role::User,
                ..
            }) | Some(ResponseItem::Image { .. })
        );
        // Nothing of a discarded turn is held, whether or not it was asked:
        // keeping the question is what lets the turn that replaces it answer the
        // same words, and closing the turn it came from would close a turn the
        // conversation no longer has.
        if !mine {
            cutting = false;
            kept.push((*index, event));
        } else if asked && !cutting {
            kept.push((*index, event));
        } else {
            cutting = true;
            continue;
        }
        if !held.contains(turn_id) {
            held.push(*turn_id);
        }
    }
    held.retain(|id| !discarded.contains(id));

    // Turns the log opened and never closed. A turn's end record can fail to
    // write while the turn itself still ends, so more than one can be open. Only
    // turns that still have an entry in the history count: a turn that was
    // discarded wrote nothing a reader still holds, and closing it would put a
    // boundary in a conversation that no longer has the turn.
    let open: Vec<TurnId> = held
        .into_iter()
        .filter(|id| !turn_ends.iter().any(|end| end.turn_id == *id))
        .fold(Vec::new(), |mut open, id| {
            if !open.contains(&id) {
                open.push(id);
            }
            open
        });

    // A session that has not stopped has nothing to repair: what the log is
    // missing is what has not happened yet.
    let kept_events: Vec<&SessionEvent> = kept.iter().map(|(_, event)| *event).collect();
    let repairs = if stopped {
        repairs(&kept_events, &open)
    } else {
        Vec::new()
    };

    // A turn that only the repairs closed still ended, and a client replaying it
    // is told so: otherwise the last turn of an interrupted session would have no
    // reason and would look like it were still running.
    turn_ends.extend(repairs.iter().filter_map(|event| match event {
        SessionEvent::TurnEnded {
            turn_id,
            reason,
            error,
        } => Some(TurnEnd {
            turn_id: *turn_id,
            reason: *reason,
            error: error.clone(),
        }),
        _ => None,
    }));

    // The repairs that carry an item are part of both the history and the
    // conversation; the one that only closes a turn is in neither, since a turn
    // boundary is not something the model or the client is shown.
    let repair_items = repairs
        .iter()
        .filter(|event| event.history_item().is_some());

    // The model reads the summary in place of everything before the last
    // compaction; a client still sees that part of the conversation.
    let mut history: Vec<ResponseItem> = kept
        .iter()
        .filter(|(index, _)| compaction_at.is_none_or(|at| *index > at))
        .map(|(_, event)| *event)
        .chain(repair_items)
        .filter_map(|event| event.history_item().cloned())
        .collect();
    // The summary replaces everything the compaction took with it, and a fresh
    // env-context block opens the reduced history: the one the old history held
    // went in the summary, and the model still needs to know where it works.
    if let Some(summary) = &compaction {
        history.insert(0, context::summary_item(summary));
        history.insert(0, context::item(&cwd, None));
    }
    // Context blocks are part of what a client is shown: they describe the
    // session, and a transcript that dropped them would lose what the model was
    // told about where and when it was working.
    let conversation: Vec<SessionEvent> = kept
        .iter()
        .map(|(_, event)| (*event).clone())
        .chain(
            repairs
                .iter()
                .filter(|event| event.history_item().is_some())
                .cloned(),
        )
        .collect();

    // How many completed turns a client has before the compaction marker: the
    // turns whose entries sit before the record.
    let compaction_after_turns = compaction_at.map(|at| {
        let mut seen = std::collections::HashSet::new();
        for (index, event) in &kept {
            if *index >= at {
                continue;
            }
            if let Some(turn_id) = event.turn_id() {
                seen.insert(turn_id);
            }
        }
        seen.len() as u32
    });

    Ok(Loaded {
        session_id,
        cwd,
        version,
        title,
        model,
        thinking,
        instruction,
        sandbox,
        history,
        conversation,
        compaction,
        compaction_after_turns,
        turn_ends,
        repairs,
        next_turn: next_turn_of(log),
    })
}

/// The records that close what the log left open.
///
/// A log stops where the process did, so what is missing is what was never
/// written: a turn with no end, which a reader cannot tell from a turn still
/// running, and a tool call with no result, which most model APIs refuse. A call
/// that was answered is left alone, since a result is recorded immediately after
/// its call and anything later belongs to a turn that got that far.
fn repairs(items: &[&SessionEvent], open: &[TurnId]) -> Vec<SessionEvent> {
    let answered: std::collections::HashSet<&str> = items
        .iter()
        .filter_map(|event| match event.history_item() {
            Some(ResponseItem::FunctionCallOutput { call_id, .. }) => Some(call_id.as_str()),
            _ => None,
        })
        .collect();

    let mut repairs: Vec<SessionEvent> = items
        .iter()
        .filter_map(|event| match event.history_item() {
            Some(ResponseItem::FunctionCall { call_id, name, .. })
                if !answered.contains(call_id.as_str()) =>
            {
                Some(SessionEvent::item(
                    // The call's turn, which the call itself was recorded inside.
                    event.turn_id().expect("a call is recorded inside a turn"),
                    None,
                    ResponseItem::FunctionCallOutput {
                        call_id: call_id.clone(),
                        output: unanswered_text(name),
                        is_error: true,
                    },
                ))
            }
            _ => None,
        })
        .collect();

    // Last, so the log ends with the turns closed rather than with a record
    // inside one.
    repairs.extend(open.iter().map(|turn_id| SessionEvent::TurnEnded {
        turn_id: *turn_id,
        reason: TurnEndReason::Interrupted,
        // Nothing was reported: the turn was cut short, not refused.
        error: None,
    }));
    repairs
}

/// What the model is told about a call whose result never arrived.
///
/// Different from a tool that ran and failed: nothing ran, and saying which is
/// what keeps the model from retrying something that was already attempted.
///
/// Shared with the turn loop instead of duplicated: a call left open by a stop
/// and one left open by a crash are the same gap in the log, so they get the
/// same answer.
pub(crate) fn unanswered_text(name: &str) -> String {
    crate::tools::failure_text(
        format!("The `{name}` call did not finish. The session stopped before it returned."),
        Some("The tool may or may not have run. Check before calling it again."),
    )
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
            Ok(logged) => log.entries.push(ReadEntry {
                line: number,
                time: logged.time,
                event: logged.event,
            }),
            Err(_) => log.skipped.push(SkippedLine {
                line: number,
                text: line,
                reason: SkipReason::Unrecognised,
            }),
        }
    }

    Ok(log)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_event::MessageId;
    use crate::types::SessionId;

    /// A path under the system temp directory, unique to this test.
    fn temp_log(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "srud-session-log-{}-{name}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// An empty log at a fresh path, and the path to read it back from.
    async fn fresh(name: &str) -> (SessionLogWriter, PathBuf) {
        let path = temp_log(name);
        let writer = SessionLogWriter::create(&path)
            .await
            .expect("a log to open");
        (writer, path)
    }

    /// A turn id for a test to record against.
    fn turn() -> TurnId {
        TurnId(1)
    }

    #[tokio::test]
    async fn writes_one_json_object_per_line() {
        let (writer, path) = fresh("lines").await;
        let turn_id = turn();

        writer
            .record(&SessionEvent::session(
                SessionId::new(),
                PathBuf::from("/w"),
            ))
            .await
            .expect("the first record");
        writer
            .record_item(turn_id, None, &ResponseItem::assistant("hi"))
            .await
            .expect("a record");
        writer
            .end_turn(turn_id, TurnEndReason::Completed)
            .await
            .expect("the end");

        let text = std::fs::read_to_string(&path).expect("the log on disk");
        let lines: Vec<_> = text.lines().collect();

        assert_eq!(lines.len(), 3, "one line per record: {text}");
        for line in &lines {
            serde_json::from_str::<Logged>(line)
                .unwrap_or_else(|e| panic!("not a record: {line}: {e}"));
        }
        assert!(text.ends_with('\n'), "every record ends its line");
    }

    #[tokio::test]
    async fn reads_back_what_was_written() {
        let (writer, path) = fresh("roundtrip").await;
        let turn_id = turn();
        let message_id = MessageId::new();

        writer
            .record(&SessionEvent::session(
                SessionId::new(),
                PathBuf::from("/w"),
            ))
            .await
            .expect("the first record");
        writer
            .record_item(
                turn_id,
                Some(message_id.clone()),
                &ResponseItem::assistant("hi"),
            )
            .await
            .expect("a record");
        writer
            .end_turn(turn_id, TurnEndReason::Completed)
            .await
            .expect("the end");

        let log = read(&path).await.expect("a log to read");

        assert!(log.skipped.is_empty(), "nothing skipped: {:?}", log.skipped);
        assert_eq!(log.entries.len(), 3);
        assert_eq!(log.entries[1].line, 2, "lines are numbered from one");
        let item = log.entries[1].event.history_item().unwrap();
        assert_eq!(item, &ResponseItem::assistant("hi"));
    }

    #[tokio::test]
    async fn a_restarted_session_keeps_the_instruction_the_log_recorded() {
        // The instruction is the front of the request prefix, so a session
        // started again from its log must send the bytes it was cached on
        // rather than render a new one.
        let (writer, path) = fresh("instruction").await;
        writer
            .record(&SessionEvent::session(
                SessionId::new(),
                PathBuf::from("/w"),
            ))
            .await
            .expect("the first record");
        writer
            .record(&SessionEvent::system("# Role\n\nfirst"))
            .await
            .expect("an instruction");
        writer
            .record(&SessionEvent::system("# Role\n\nsecond"))
            .await
            .expect("a later instruction");

        let loaded = load(&path).await.expect("a log to read");

        assert_eq!(
            loaded.instruction.as_deref(),
            Some("# Role\n\nsecond"),
            "the reader takes the last instruction, as the format says"
        );
    }

    #[tokio::test]
    async fn origin_reads_the_session_record_from_the_head() {
        let (writer, path) = fresh("origin").await;
        let id = SessionId::new();

        writer
            .record(&SessionEvent::session(id, PathBuf::from("/w")))
            .await
            .expect("the first record");
        writer
            .record_item(turn(), None, &ResponseItem::assistant("hi"))
            .await
            .expect("a record");

        let origin = origin(&path).await.expect("an origin");

        assert_eq!(origin.session_id, id);
        assert_eq!(origin.cwd, PathBuf::from("/w"));
    }

    #[tokio::test]
    async fn origin_of_a_log_that_names_no_session_says_so() {
        // Only the session record can name the session, and this log never
        // wrote one: skipping what does not parse must not invent an answer.
        let (writer, path) = fresh("origin-missing").await;
        writer
            .record_item(turn(), None, &ResponseItem::assistant("hi"))
            .await
            .expect("a record");

        let error = origin(&path).await.expect_err("no session record");

        assert!(matches!(error, LoadError::NoSession), "{error:?}");
    }

    #[tokio::test]
    async fn the_time_is_kept_to_the_millisecond() {
        // Truncated as it is taken, so the instant a reader gets back is the one
        // written. Compared against a captured `Logged::now`, this would race the
        // clock the writer reads.
        let (writer, path) = fresh("time-roundtrip").await;

        writer
            .record(&SessionEvent::system("# Role"))
            .await
            .expect("a record");

        let log = read(&path).await.expect("a log to read");
        let time = log.entries[0].time;
        assert_eq!(
            time.timestamp_subsec_nanos() % 1_000_000,
            0,
            "nothing below a millisecond survives: {time:?}"
        );
    }

    #[tokio::test]
    async fn a_record_is_on_disk_before_the_write_returns() {
        // The ordering rule rests on this: whatever the caller does next, the
        // record is already readable by a fresh reader.
        let (writer, path) = fresh("durable").await;
        let turn_id = turn();

        writer
            .end_turn(turn_id, TurnEndReason::Completed)
            .await
            .expect("the end");

        // Read through a separate handle — not the writer — so this sees what
        // is on disk rather than what the writer still holds.
        let log = read(&path).await.expect("a log to read");
        assert_eq!(log.entries.len(), 1);
        assert!(matches!(
            log.entries[0].event,
            SessionEvent::TurnEnded {
                reason: TurnEndReason::Completed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn an_unreadable_line_does_not_cost_the_others() {
        // The format is versioned. A newer build may write a record this one has
        // never heard of, and losing the whole session over it would make the
        // format un-extendable.
        let path = temp_log("skip");
        {
            let writer = SessionLogWriter::create(&path)
                .await
                .expect("a log to open");
            writer
                .end_turn(turn(), TurnEndReason::Completed)
                .await
                .expect("before");
        }

        // Appended rather than written over: the point is that a line this build
        // cannot read sits *between* records it can.
        let mut text = std::fs::read_to_string(&path).unwrap();
        // A line this build understands the envelope of, wrapping an event type it
        // has never heard of: the format is versioned, so this is what a newer
        // build's record looks like, not corruption.
        text.push_str(
            "{\"time\":\"2026-10-03T21:28:14.123Z\",\"event\":{\"type\":\"from_the_future\",\"payload\":{\"x\":1}}}\n",
        );
        text.push_str(&format!(
            "{{\"time\":\"2026-10-03T21:28:14.124Z\",\"event\":{{\"type\":\"turn_ended\",\"turn_id\":{},\"reason\":\"interrupted\"}}}}\n",
            turn()
        ));
        std::fs::write(&path, text).unwrap();

        let log = read(&path).await.expect("a log to read");

        assert_eq!(log.entries.len(), 2, "the two known records survive");
        assert_eq!(log.skipped.len(), 1);
        assert_eq!(log.skipped[0].line, 2, "reported by position");
        assert_eq!(log.skipped[0].reason, SkipReason::Unrecognised);
        // The record after the unreadable line is still read, so one bad line
        // costs that line and not the rest of the session.
        assert!(matches!(
            log.entries[1].event,
            SessionEvent::TurnEnded {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn a_truncated_line_does_not_cost_the_others() {
        // A process that died mid-write leaves a partial last line. It is the
        // common case of the one above, and it must not read as corruption.
        let (writer, path) = fresh("truncated").await;
        writer
            .record(&SessionEvent::session(
                SessionId::new(),
                PathBuf::from("/w"),
            ))
            .await
            .expect("the first record");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"item\",\"turn_id\":\"not-fini");
        std::fs::write(&path, text).unwrap();

        let log = read(&path).await.expect("a log to read");

        assert_eq!(log.entries.len(), 1, "the complete record survives");
        assert_eq!(log.skipped.len(), 1);
        assert!(
            log.skipped[0].text.ends_with("not-fini"),
            "the raw text is kept"
        );
    }

    #[tokio::test]
    async fn appends_rather_than_replacing() {
        // A second writer on the same log must extend it. Overwriting would
        // lose the session it was asked to record.
        let path = temp_log("append");
        let first = SessionLogWriter::create(&path)
            .await
            .expect("a log to open");
        first
            .end_turn(turn(), TurnEndReason::Completed)
            .await
            .expect("the first end");

        let second = SessionLogWriter::create(&path)
            .await
            .expect("the same log again");
        second
            .end_turn(turn(), TurnEndReason::Interrupted)
            .await
            .expect("the second end");

        let log = read(&path).await.expect("a log to read");
        assert_eq!(log.entries.len(), 2, "both records are present");
        assert!(matches!(
            log.entries[1].event,
            SessionEvent::TurnEnded {
                reason: TurnEndReason::Interrupted,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn the_trailing_newline_is_not_a_record() {
        let (writer, path) = fresh("trailing").await;
        writer
            .end_turn(turn(), TurnEndReason::Completed)
            .await
            .expect("the end");

        let log = read(&path).await.expect("a log to read");

        assert_eq!(log.entries.len(), 1, "one record, no phantom second line");
        assert!(
            log.skipped.is_empty(),
            "the empty line is not a skipped one: {:?}",
            log.skipped
        );
    }

    #[tokio::test]
    async fn creates_the_directories_it_needs() {
        // The log lives under a dated directory, so the caller should not have to
        // build that path itself.
        let path = temp_log("nested")
            .join("2026")
            .join("10")
            .join("03")
            .join("session.jsonl");
        let writer = SessionLogWriter::create(&path)
            .await
            .expect("a log to open");
        writer
            .end_turn(turn(), TurnEndReason::Completed)
            .await
            .expect("the end");

        assert_eq!(writer.path(), path.as_path());
        assert!(path.is_file(), "the log is where it was asked for");
        if let Some(root) = path.ancestors().nth(3) {
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// A log built from events, as a reader would have found them.
    fn log_of(events: Vec<SessionEvent>) -> ReadLog {
        ReadLog {
            entries: events
                .into_iter()
                .enumerate()
                .map(|(index, event)| ReadEntry {
                    line: index + 1,
                    time: chrono::Utc::now(),
                    event,
                })
                .collect(),
            skipped: Vec::new(),
        }
    }

    /// A session record naming a session that works in `/w`.
    fn opening() -> SessionEvent {
        SessionEvent::session(SessionId::new(), PathBuf::from("/w"))
    }

    /// A user message, as the loop records one.
    fn said(turn_id: TurnId, text: &str) -> SessionEvent {
        SessionEvent::item(turn_id, None, ResponseItem::user(text))
    }

    /// An assistant message, as the loop records one.
    fn answered(turn_id: TurnId, text: &str) -> SessionEvent {
        SessionEvent::item(
            turn_id,
            Some(MessageId::new()),
            ResponseItem::assistant(text),
        )
    }

    /// How a turn ended, with nothing said about why.
    fn ended(turn_id: TurnId, reason: TurnEndReason) -> TurnEnd {
        TurnEnd {
            turn_id,
            reason,
            error: None,
        }
    }

    #[test]
    fn a_compaction_replaces_the_history_recorded_before_it() {
        let (first, second) = (TurnId(1), TurnId(2));
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "hello"),
            answered(first, "first answer"),
            SessionEvent::TurnEnded {
                turn_id: first,
                reason: TurnEndReason::Completed,
                error: None,
            },
            SessionEvent::compaction("## Goal\nfix"),
            SessionEvent::TurnStarted { turn_id: second },
            said(second, "again"),
            answered(second, "second answer"),
            SessionEvent::TurnEnded {
                turn_id: second,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.compaction.as_deref(), Some("## Goal\nfix"));
        assert_eq!(
            loaded.history.len(),
            4,
            "an env block and the summary, then what came after: {:?}",
            loaded.history
        );
        assert!(
            crate::context::is_item(&loaded.history[0]),
            "the env block opens the reduced history"
        );
        assert!(
            crate::context::is_item(&loaded.history[1]),
            "the summary is context rather than something the user said"
        );
        assert_eq!(loaded.history[2], ResponseItem::user("again"));
        assert_eq!(loaded.history[3], ResponseItem::assistant("second answer"));
        assert_eq!(loaded.compaction_after_turns, Some(1));
        assert!(
            loaded.conversation.iter().any(|event| matches!(
                event,
                SessionEvent::Item {
                    item: ResponseItem::Message { content, .. },
                    ..
                } if content == "hello"
            )),
            "a client still sees the turns the compaction replaced"
        );
        assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
        assert_eq!(loaded.next_turn, TurnId(3), "turn numbering continues");
    }

    #[test]
    fn the_last_compaction_is_the_one_the_history_starts_from() {
        let (first, second) = (TurnId(1), TurnId(2));
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "first"),
            answered(first, "first answer"),
            SessionEvent::compaction("first summary"),
            SessionEvent::TurnStarted { turn_id: second },
            said(second, "second"),
            answered(second, "second answer"),
            SessionEvent::compaction("second summary"),
        ]);

        let loaded = rebuild(&log, false).expect("a session");

        assert_eq!(loaded.compaction.as_deref(), Some("second summary"));
        assert_eq!(
            loaded.history.len(),
            2,
            "only the later summary stands: {:?}",
            loaded.history
        );
        assert_eq!(
            loaded.compaction_after_turns,
            Some(2),
            "both turns came before the later compaction"
        );
    }

    #[test]
    fn a_discarded_turn_gives_back_its_message_and_keeps_the_answer_out() {
        // What regenerate needs from a reload: the question the second turn
        // answered is there once, and neither version of the answer is.
        let (first, second) = (TurnId(1), TurnId(2));
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "hello"),
            answered(first, "a discarded answer"),
            SessionEvent::TurnEnded {
                turn_id: first,
                reason: TurnEndReason::Completed,
                error: None,
            },
            SessionEvent::turn_discarded(first),
            SessionEvent::TurnStarted { turn_id: second },
            answered(second, "the answer"),
            SessionEvent::TurnEnded {
                turn_id: second,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.history,
            vec![
                ResponseItem::user("hello"),
                ResponseItem::assistant("the answer")
            ],
            "the question is kept and the discarded answer is not"
        );
        assert_eq!(
            loaded
                .conversation
                .iter()
                .filter(|event| matches!(event, SessionEvent::Item { .. }))
                .count(),
            2,
            "and a client replaying the session is shown the same two messages"
        );
        assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
        assert_eq!(
            loaded.turn_ends,
            vec![
                ended(first, TurnEndReason::Completed),
                ended(second, TurnEndReason::Completed)
            ],
            "both turns ended, whether or not one of them still counts"
        );
    }

    #[test]
    fn a_discarded_turn_takes_the_images_it_was_sent_with() {
        // The images are content the user attached rather than something the
        // turn produced, and they belong to the message the new turn answers.
        let (first, second) = (TurnId(1), TurnId(2));
        let image = ResponseItem::Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
        };
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "look"),
            SessionEvent::item(first, None, image.clone()),
            answered(first, "a discarded answer"),
            SessionEvent::turn_discarded(first),
            SessionEvent::TurnStarted { turn_id: second },
            answered(second, "the answer"),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.history,
            vec![
                ResponseItem::user("look"),
                image,
                ResponseItem::assistant("the answer")
            ]
        );
    }

    #[test]
    fn a_discard_with_nothing_to_take_back_keeps_the_message() {
        // A turn that answered nothing — cut off before its first chunk, or
        // refused before it asked — leaves the user's message and the images
        // beside it as the only entries it wrote. Those are not its output.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
            SessionEvent::turn_discarded(turn_id),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.history, vec![ResponseItem::user("hello")]);
        assert_eq!(
            loaded.conversation.len(),
            1,
            "the message is the conversation: {:?}",
            loaded.conversation
        );
    }

    #[test]
    fn a_discarded_turn_is_not_left_open() {
        // Its end record failed to write while the turn still ended. A reader
        // that closed it would put a boundary in a conversation the turn is no
        // longer part of.
        let (first, second) = (TurnId(1), TurnId(2));
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "hello"),
            answered(first, "an answer"),
            SessionEvent::turn_discarded(first),
            SessionEvent::TurnStarted { turn_id: second },
            answered(second, "the answer"),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.repairs,
            vec![SessionEvent::TurnEnded {
                turn_id: second,
                reason: TurnEndReason::Interrupted,
                error: None,
            }],
            "only the turn that is still in the conversation is closed"
        );
        assert_eq!(
            loaded.history,
            vec![
                ResponseItem::user("hello"),
                ResponseItem::assistant("the answer")
            ]
        );
    }

    #[test]
    fn the_env_context_block_survives_a_discard() {
        // Written ahead of the first message and never repeated, so a discard
        // that cut back past it would leave the model without where it is working.
        let (first, second) = (TurnId(1), TurnId(2));
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            SessionEvent::item(
                first,
                None,
                crate::context::item(std::path::Path::new("/w"), None),
            ),
            said(first, "hello"),
            answered(first, "a discarded answer"),
            SessionEvent::turn_discarded(first),
            SessionEvent::TurnStarted { turn_id: second },
            answered(second, "the answer"),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert!(
            crate::context::is_item(&loaded.history[0]),
            "the block is still there: {:?}",
            loaded.history[0]
        );
        assert_eq!(loaded.history.len(), 3, "{:?}", loaded.history);
        assert_eq!(
            loaded.conversation.len(),
            3,
            "and a client is shown it too: {:?}",
            loaded.conversation
        );
    }

    #[test]
    fn a_finished_turn_rebuilds_without_repairs() {
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.cwd, PathBuf::from("/w"));
        assert_eq!(loaded.version, crate::session_event::FORMAT_VERSION);
        assert_eq!(loaded.history, vec![ResponseItem::user("hello")]);
        assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
    }

    #[test]
    fn a_log_that_stopped_mid_turn_is_closed_as_interrupted() {
        // Without the synthetic end, a reader cannot tell a turn that was
        // interrupted from one still running.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.repairs,
            vec![SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Interrupted,
                error: None,
            }]
        );
    }

    #[test]
    fn every_turn_left_open_is_closed() {
        // A turn's end record can fail to write while the turn itself still ends,
        // so a log can carry more than one turn that never closed.
        let first = TurnId(1);
        let second = TurnId(2);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "one"),
            SessionEvent::TurnStarted { turn_id: second },
            said(second, "two"),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.repairs,
            vec![
                SessionEvent::TurnEnded {
                    turn_id: first,
                    reason: TurnEndReason::Interrupted,
                    error: None,
                },
                SessionEvent::TurnEnded {
                    turn_id: second,
                    reason: TurnEndReason::Interrupted,
                    error: None,
                },
            ]
        );
    }

    #[test]
    fn a_call_with_no_result_is_answered() {
        // A model API refuses a call nothing answered, so a resumed session could
        // not send a request at all without this.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            SessionEvent::item(
                turn_id,
                None,
                ResponseItem::FunctionCall {
                    call_id: "call_1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        let repaired = loaded
            .repairs
            .iter()
            .find_map(|event| event.history_item())
            .expect("an answer was supplied");
        match repaired {
            ResponseItem::FunctionCallOutput {
                call_id, is_error, ..
            } => {
                assert_eq!(call_id, "call_1");
                assert!(is_error, "nothing ran, so the answer says so");
            }
            other => panic!("expected a tool result: {other:?}"),
        }
        // And the answer is part of the history the model will read.
        assert!(
            loaded.history.iter().any(|item| matches!(
                item,
                ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "call_1"
            )),
            "{:?}",
            loaded.history
        );
    }

    #[test]
    fn an_answered_call_is_left_alone() {
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            SessionEvent::item(
                turn_id,
                None,
                ResponseItem::FunctionCall {
                    call_id: "call_1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                },
            ),
            SessionEvent::item(
                turn_id,
                None,
                ResponseItem::FunctionCallOutput {
                    call_id: "call_1".into(),
                    output: "contents".into(),
                    is_error: false,
                },
            ),
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
        assert_eq!(loaded.history.len(), 2);
    }

    #[test]
    fn the_conversation_carries_the_context_block_and_the_reasoning() {
        // A client folds the context block into its own card, so a replay has to
        // carry it; reasoning is model-invisible but rendered by the client, so
        // the two projections are not each other's complement.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            SessionEvent::item(
                turn_id,
                None,
                crate::context::item(std::path::Path::new("/w"), None),
            ),
            said(turn_id, "hello"),
            SessionEvent::item(
                turn_id,
                Some(MessageId::new()),
                ResponseItem::Reasoning {
                    content: "thinking".into(),
                },
            ),
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        // The model sees the context; the client is shown it as well.
        assert_eq!(loaded.history.len(), 3, "{:?}", loaded.history);
        let shown: Vec<&ResponseItem> = loaded
            .conversation
            .iter()
            .filter_map(SessionEvent::history_item)
            .collect();
        assert_eq!(
            shown.len(),
            3,
            "the context block is replayed first: {shown:?}"
        );
        assert!(
            crate::context::is_item(shown[0]),
            "the block a client folds into its own card: {shown:?}"
        );
        assert_eq!(shown[1], &ResponseItem::user("hello"));
        assert_eq!(
            shown[2],
            &ResponseItem::Reasoning {
                content: "thinking".into()
            },
            "reasoning is model-invisible but the client renders it"
        );
    }

    #[test]
    fn usage_records_replay_to_the_client_but_never_to_the_model() {
        // A restart must not blank the session's costs: the records ride into
        // the replayed conversation. They stay out of the model's history,
        // which is what `history_item` decides.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
            SessionEvent::UsageRecorded {
                turn_id,
                step: None,
                usage: crate::client::TokenUsage {
                    input_tokens: 10,
                    output_tokens: 4,
                    ..Default::default()
                },
            },
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert!(
            loaded
                .conversation
                .iter()
                .any(|event| matches!(event, SessionEvent::UsageRecorded { .. })),
            "the client must be shown the step's cost"
        );
        assert_eq!(loaded.history.len(), 1, "{:?}", loaded.history);
    }

    #[test]
    fn the_last_title_wins() {
        let log = log_of(vec![
            opening(),
            SessionEvent::title(Some("first".into())),
            SessionEvent::title(Some("second".into())),
            SessionEvent::title(None),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.title, None, "a cleared title clears it");
    }

    #[test]
    fn the_last_model_wins() {
        // A session can be switched mid-conversation, so a rebuild that took the
        // first record would run the session on a model it stopped using.
        let log = log_of(vec![
            opening(),
            SessionEvent::model(Some("openai/gpt-4o".into())),
            SessionEvent::model(Some("deepseek/deepseek-chat".into())),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.model.as_deref(), Some("deepseek/deepseek-chat"));
    }

    #[test]
    fn a_session_without_a_model_record_has_none() {
        // Not every log has one: a session that never had a model chosen, or one
        // written before this record existed, reads as "no model recorded" rather
        // than as some default.
        let log = log_of(vec![opening(), said(TurnId(1), "hello")]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.model, None);
    }

    #[test]
    fn a_cleared_model_clears_it() {
        let log = log_of(vec![
            opening(),
            SessionEvent::model(Some("openai/gpt-4o".into())),
            SessionEvent::model(None),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.model, None);
    }

    #[test]
    fn a_model_reference_is_not_resolved_on_the_way_out() {
        // The log says what the session ran on. A provider the user has since
        // deleted does not change what already happened, so the record is
        // returned as written rather than dropped or rewritten.
        let log = log_of(vec![
            opening(),
            SessionEvent::model(Some("deleted-provider/gone".into())),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.model.as_deref(), Some("deleted-provider/gone"));
    }

    #[test]
    fn the_last_thinking_level_wins() {
        // The level can change independently of the model, so a rebuild takes the
        // last record rather than the first.
        let log = log_of(vec![
            opening(),
            SessionEvent::thinking(Some("high".into())),
            SessionEvent::thinking(Some("low".into())),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.thinking.as_deref(), Some("low"));
    }

    #[test]
    fn a_cleared_thinking_level_clears_it() {
        let log = log_of(vec![
            opening(),
            SessionEvent::thinking(Some("high".into())),
            SessionEvent::thinking(None),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.thinking, None);
    }

    #[test]
    fn a_session_without_a_thinking_record_has_none() {
        let log = log_of(vec![opening(), said(TurnId(1), "hello")]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.thinking, None);
    }

    #[test]
    fn the_next_turn_continues_after_a_discarded_one() {
        // A discarded number is spent: the turn that replaces the answer must not
        // wear the id its predecessor's discard record names.
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: TurnId(1) },
            said(TurnId(1), "hello"),
            SessionEvent::turn_discarded(TurnId(1)),
            SessionEvent::TurnStarted { turn_id: TurnId(2) },
            said(TurnId(2), "again"),
            SessionEvent::TurnEnded {
                turn_id: TurnId(2),
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(loaded.next_turn, TurnId(3));
    }

    #[test]
    fn a_log_with_no_turns_starts_at_the_first() {
        let loaded = rebuild(&log_of(vec![opening()]), true).expect("a session");

        assert_eq!(loaded.next_turn, TurnId(1));
    }

    #[test]
    fn a_running_session_is_not_repaired() {
        // Loading a session another client already has open: the turn with no end
        // is one still running, not one that stopped, so nothing is invented for
        // it.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
        ]);

        let loaded = rebuild(&log, false).expect("a session");

        assert!(loaded.repairs.is_empty(), "{:?}", loaded.repairs);
        assert_eq!(loaded.history.len(), 1, "and nothing was added to it");
    }

    #[test]
    fn a_log_with_no_session_record_names_no_session() {
        let log = log_of(vec![SessionEvent::system("# Role")]);

        assert!(matches!(rebuild(&log, true), Err(LoadError::NoSession)));
    }

    #[test]
    fn every_turn_says_how_it_ended() {
        // A client being shown the session has no prompt response to close its
        // turns with, so each reason has to be readable from here.
        let first = TurnId(1);
        let second = TurnId(2);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id: first },
            said(first, "one"),
            SessionEvent::TurnEnded {
                turn_id: first,
                reason: TurnEndReason::Completed,
                error: None,
            },
            SessionEvent::TurnStarted { turn_id: second },
            said(second, "two"),
            SessionEvent::TurnEnded {
                turn_id: second,
                reason: TurnEndReason::Interrupted,
                error: None,
            },
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.turn_ends,
            vec![
                ended(first, TurnEndReason::Completed),
                ended(second, TurnEndReason::Interrupted),
            ],
            "in the order the turns ran"
        );
    }

    #[test]
    fn a_turn_only_the_repairs_closed_still_says_it_ended() {
        // Without this the last turn of a session that stopped mid-turn would be
        // shown with no reason at all, and would look like it were still running.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
        ]);

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.turn_ends,
            vec![ended(turn_id, TurnEndReason::Interrupted)],
            "the reason the repair gives it"
        );
    }

    #[test]
    fn a_running_turn_says_nothing_about_how_it_will_end() {
        // Its end has not happened yet, so inventing one would report a turn as
        // over that is not.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
        ]);

        let loaded = rebuild(&log, false).expect("a session");

        assert!(loaded.turn_ends.is_empty(), "{:?}", loaded.turn_ends);
    }

    #[test]
    fn a_turn_that_ended_twice_is_counted_once() {
        // Nothing writes a second end, so a log carrying one is damaged. The first
        // is kept, so a client is shown one reason per turn however many the log
        // claims.
        let turn_id = TurnId(1);
        let log = log_of(vec![
            opening(),
            SessionEvent::TurnStarted { turn_id },
            said(turn_id, "hello"),
            SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Completed,
                error: None,
            },
        ]);
        let mut log = log;
        log.entries.push(ReadEntry {
            line: 4,
            time: chrono::Utc::now(),
            event: SessionEvent::TurnEnded {
                turn_id,
                reason: TurnEndReason::Interrupted,
                error: None,
            },
        });

        let loaded = rebuild(&log, true).expect("a session");

        assert_eq!(
            loaded.turn_ends,
            vec![ended(turn_id, TurnEndReason::Completed)]
        );
    }
}
