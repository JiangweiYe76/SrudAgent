//! The session registry.
//!
//! Owns the mapping between the wire's opaque `sessionId` strings and the
//! core runtime's [`Session`] values, settles each session's working directory,
//! and holds the log that session's turns are recorded into.
//!
//! **The registry is in-memory, but the sessions are not**: a restart empties the
//! map, and `session/load` and `session/resume` rebuild an entry from the log the
//! session left behind. [`find_log`] locates one by the id in its filename, which
//! is what stands in for an index.
//!
//! A session works in a directory the client named, or in one of its own under
//! the configuration directory. A fork shares its source's directory rather
//! than taking one of its own — several conversations, one place to work — so
//! a workspace is removed only with the last session standing in it. A
//! directory the user pointed at is theirs and is left alone.
//!
//! The second half of that is a departure from ACP, which requires a session to
//! work in the directory [`session/new`] named. The workspace module says when
//! the agent overrides that and why.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::SecondsFormat;
use futures::{stream, StreamExt};
use tokio::sync::watch;

use srud_core::session::Session;
use srud_core::session_store::SessionLogWriter;
use srud_core::tools::{ToolPolicy, ToolRegistry};
use srud_protocol::acp::{SessionId, SessionInfo};
use srud_protocol::srud::methods::SessionMcpStatus;

use crate::config;

mod jobs;
mod lifecycle;
mod mcp;
mod metadata;
#[cfg(test)]
mod tests;
mod workspace;

pub use mcp::{McpInstructions, McpPhase, McpSession};

use lifecycle::{find_log, log_files, names_session, prune_empty_log_dirs};
use workspace::{is_our_workspace, same_directory};

/// How many stored logs are read at once while a listing is built.
///
/// Each log is a whole conversation, so one long file would otherwise hold
/// every later session behind it.
const MAX_SUMMARIZED_LOGS: usize = 8;

/// A tracked session: the runtime handle plus the wire-level context.
struct Tracked {
    /// The session and the log its turns are recorded into.
    entry: SessionEntry,
    /// The model and thinking level the session runs with.
    selection: ModelSelection,
    /// The MCP connections and how far they have got.
    mcp: McpState,
    /// The prepared tool set and the policy it was assembled under.
    toolset: ToolState,
}

/// The session and the log its turns are recorded into.
struct SessionEntry {
    session: Arc<Session>,
    /// Where this session's turns are recorded.
    ///
    /// Held beside the session rather than looked up per turn so that a turn and
    /// its log cannot come from different sessions: the two are registered
    /// together and are never separated.
    log: Arc<srud_core::session_store::SessionLogWriter>,
    /// The agent's display title. `None` until the first prompt names the
    /// session, or until a client renames it.
    title: Option<String>,
}

/// The model a session runs on and the thinking level it sends.
struct ModelSelection {
    /// The model this session runs on, as last chosen. Seeded from the provider
    /// configuration when the session is created, and changed only by the client
    /// that selects another one.
    model: Option<String>,
    /// The thinking level this session sends, as last chosen. Seeded from the
    /// model's default when it declares thinking, and re-projected when the
    /// model changes.
    thinking: Option<String>,
}

/// What this session's MCP servers contributed and how far they have got.
struct McpState {
    /// What this session's MCP servers contributed, when they contributed
    /// anything.
    ///
    /// Held here rather than in the agent so a session's connections are dropped
    /// with it: closing or deleting the session closes what it opened.
    session: Option<Arc<McpSession>>,
    /// How far this session's servers have got.
    phase: McpPhase,
    /// What a client last heard about those servers.
    ///
    /// Kept beside the phase so a session opened again can be told the state it
    /// already had, rather than showing nothing until the next change.
    status: Option<SessionMcpStatus>,
    /// Wakes whoever is waiting for the servers to settle.
    ///
    /// Subscribed to before a wait, so the map lock is never held across one.
    changes: watch::Sender<McpPhase>,
    /// The task connecting this session's servers, aborted when it goes.
    task: Option<tokio::task::AbortHandle>,
    /// Whether a turn has already spent the bounded wait for this attempt.
    waited: bool,
}

/// The tools this session runs with after its own policy narrowed the agent's set.
struct ToolState {
    /// The tools this session runs with. `None` until the session is prepared.
    set: Option<Arc<ToolRegistry>>,
    /// The policy this session was prepared with.
    policy: Option<ToolPolicy>,
}

impl Tracked {
    fn new(
        session: Arc<Session>,
        log: Arc<srud_core::session_store::SessionLogWriter>,
        title: Option<String>,
        model: Option<String>,
        thinking: Option<String>,
    ) -> Self {
        let (mcp_changes, _) = watch::channel(McpPhase::Idle);
        Self {
            entry: SessionEntry {
                session,
                log,
                title,
            },
            selection: ModelSelection { model, thinking },
            mcp: McpState {
                session: None,
                phase: McpPhase::Idle,
                status: None,
                changes: mcp_changes,
                task: None,
                waited: false,
            },
            toolset: ToolState {
                set: None,
                policy: None,
            },
        }
    }

    /// Announces a phase to whoever is waiting on this session's servers.
    ///
    /// `send_replace` rather than `send`: a phase usually changes while nobody
    /// is waiting, and the value still has to be there for the first waiter.
    fn set_phase(&mut self, phase: McpPhase) {
        self.mcp.phase = phase.clone();
        self.mcp.task = None;
        self.mcp.changes.send_replace(phase);
    }
}

/// Why a session could not be started.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    /// There is no configuration directory to put the session's workspace in.
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    /// The workspace could not be created.
    #[error("cannot create {path}: {source}")]
    Workspace {
        /// The directory that could not be created.
        path: PathBuf,
        /// What the filesystem said.
        source: std::io::Error,
    },

    /// The session's log could not be opened or written.
    ///
    /// A session that cannot record is a session that cannot be recovered, and one
    /// that is announced before this fails would refuse every turn afterwards —
    /// so this is reported at creation instead, where the client can start
    /// another.
    #[error("cannot record {what}: {source}")]
    Log {
        /// What was being written.
        what: String,
        /// What the filesystem said.
        source: std::io::Error,
    },
}

/// Why a session could not be brought back from its log.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// There is no configuration directory to look in.
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    /// No log holds that session.
    #[error("no log for session {0}")]
    NotFound(SessionId),

    /// The log could not be read, or names no session.
    #[error(transparent)]
    Load(#[from] srud_core::session_store::LoadError),

    /// The caller named a different working directory from the one recorded.
    ///
    /// ACP requires the two to match, and they have to: the tools resolve relative
    /// paths against it, and the recorded history was produced somewhere.
    #[error("the session works in {recorded}, not {requested}")]
    Cwd {
        /// The directory the log records.
        recorded: PathBuf,
        /// The directory the caller asked for.
        requested: PathBuf,
    },

    /// A repair the log needed could not be written back.
    #[error(transparent)]
    Repair(#[from] srud_core::session_log::RecordError),
}

/// Why a session could not be forked.
#[derive(Debug, thiserror::Error)]
pub enum ForkError {
    /// There is no configuration directory to look in.
    #[error(transparent)]
    Config(#[from] config::ConfigError),

    /// The source's log could not be found.
    #[error(transparent)]
    Restore(#[from] RestoreError),

    /// The source's log could not be rebuilt.
    #[error(transparent)]
    Load(#[from] srud_core::session_store::LoadError),

    /// The source has a turn in flight.
    #[error("the session has a turn in flight")]
    Busy,

    /// The fork's workspace or log could not be created.
    #[error(transparent)]
    Create(#[from] CreateError),

    /// A record could not be written to the fork's log.
    #[error(transparent)]
    Record(#[from] srud_core::session_log::RecordError),
}

/// A registry of live sessions, keyed by their wire id.
#[derive(Default)]
pub struct SessionManager {
    sessions: Mutex<HashMap<String, Tracked>>,
    /// Serialises changes to the settings that get a log record of their own:
    /// the title and the model.
    ///
    /// Async, and taken for the whole change, because deciding the new value and
    /// recording it straddle an await: the sessions map is behind a std lock, and
    /// holding one across the write is not `Send`. Without this, two changes could
    /// record in one order and apply in another.
    settings: tokio::sync::Mutex<()>,
    /// Serialises restores.
    ///
    /// The repairs a log needs are derived from what it holds, so two restores
    /// running at once would both derive them and both write them — leaving a
    /// tool call answered twice, which a model API will not take.
    restoring: tokio::sync::Mutex<()>,
}

impl SessionManager {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A session and its log, if the session exists.
    ///
    /// Both or neither: a turn needs the two together, and handing them out
    /// separately would let a caller pair one session's history with another's log.
    /// The log is registered beside the session and never replaced, so one lookup
    /// can return both.
    pub fn with_log(
        &self,
        id: &SessionId,
    ) -> Option<(
        Arc<Session>,
        Arc<srud_core::session_store::SessionLogWriter>,
    )> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| {
                (
                    Arc::clone(&tracked.entry.session),
                    Arc::clone(&tracked.entry.log),
                )
            })
    }

    /// Interrupts every live session's active turn.
    ///
    /// Returns how many turns were signalled. A session with no active turn is
    /// left alone, so this is safe to call repeatedly while draining.
    pub fn interrupt_all(&self) -> usize {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        sessions
            .values()
            .filter(|tracked| tracked.entry.session.interrupt())
            .count()
    }

    /// Asks every live session's background jobs to stop.
    ///
    /// Returns how many were running before the request. Safe to call
    /// repeatedly while draining: a turn can start a new job after the first
    /// pass.
    pub fn cancel_jobs(&self) -> usize {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        let mut running = 0;
        for tracked in sessions.values() {
            running += tracked.entry.session.jobs().running();
            tracked.entry.session.jobs().cancel_all();
        }
        running
    }

    /// Returns how many background jobs are still running across live sessions.
    #[must_use]
    pub fn running_jobs(&self) -> usize {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        sessions
            .values()
            .map(|tracked| tracked.entry.session.jobs().running())
            .sum()
    }

    /// Drops a session from memory, keeping its log, and returns whether it was held.
    ///
    /// What closing a session means: it will take no more turns, but it is not
    /// deleted and is still there to be loaded — which is why this is not
    /// [`remove`](Self::remove).
    pub fn forget(&self, id: &SessionId) -> bool {
        let removed = self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .remove(id.0.as_ref());
        match removed {
            Some(tracked) => {
                if let Some(task) = tracked.mcp.task {
                    task.abort();
                }
                true
            }
            None => false,
        }
    }

    /// Removes a session, returning whether it existed.
    ///
    /// The log always goes: a client listing sessions reads what is on disk,
    /// so a log left behind would bring the session back on the next start.
    /// The workspace goes only when it is the agent's and this was the last
    /// session standing in it — a fork shares its source's directory, and
    /// either may be removed first. A directory the client named does not go:
    /// the session record is the agent's, the files in there are the user's.
    /// Failing to delete leaves files behind rather than failing the call,
    /// because the session is gone either way and the caller has nothing
    /// useful to do about files that would not go.
    ///
    /// A session this agent is not holding is removed from disk alone. A client can
    /// only be shown a session it was told about, and every one of those came from
    /// here.
    pub async fn remove(&self, id: &SessionId) -> bool {
        let removed = self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .remove(id.0.as_ref());
        if let Some(task) = removed
            .as_ref()
            .and_then(|tracked| tracked.mcp.task.as_ref())
        {
            task.abort();
        }

        let Ok(path) = find_log(id).await else {
            return removed.is_some();
        };

        // A session this agent is not holding is deleted from disk alone, so what
        // it worked in is in its log rather than in memory.
        let cwd = match &removed {
            Some(tracked) => tracked.entry.session.cwd().to_path_buf(),
            // The session came from a listing and is deleted without ever being
            // opened, so what it worked in is in its log and nowhere else.
            None => {
                // Only the session record is read: it says where the session
                // lived, and the conversation around it is what makes a long
                // log slow to describe.
                let Ok(origin) = srud_core::session_store::origin(&path).await else {
                    return false;
                };
                origin.cwd
            }
        };

        // Counted while everything still stands, skipping this session's own
        // log: the question is whether anyone else works here, and only the
        // directory the last one leaves is the agent's to take.
        let shared = self.workspace_shared(&cwd, &path).await;

        // The log goes before the reply: a log left behind would bring the
        // session back on the next listing, and that is a race this call can
        // lose. The workspace is different — nothing lists it, and the caller
        // cannot act on whether it went — so its removal is detached rather
        // than held open: a workspace of thousands of files would otherwise
        // hold the delete, and its row, open for as long as it took.
        let _ = tokio::fs::remove_file(&path).await;
        // The session's images are its own: no other log references this
        // directory, so it goes with the log rather than being left behind.
        let _ = tokio::fs::remove_dir_all(srud_core::session_store::attachments_dir(&path)).await;
        prune_empty_log_dirs(&path).await;
        if is_our_workspace(&cwd) && !shared {
            tokio::spawn(async move {
                let _ = tokio::fs::remove_dir_all(cwd).await;
            });
        }
        true
    }

    /// Every session this agent knows about, the live ones first and then the
    /// stored ones newest first.
    ///
    /// A `cwd` keeps only the sessions working in that directory, which is how
    /// a client lists the sessions of one workspace.
    ///
    /// Read from disk as well as from memory, because a session outlives the run
    /// that created it: a client can only be shown a session it was told about,
    /// and a session nobody has opened since the last restart is on disk only. A
    /// live session is described from memory, where its title is the one just
    /// accepted rather than the one last written.
    pub async fn list(&self, cwd: Option<&Path>) -> Vec<SessionInfo> {
        let (mut all, live_ids) = {
            let sessions = self.sessions.lock().expect("session map lock poisoned");
            let live: Vec<SessionInfo> = sessions
                .iter()
                .filter(|(_, tracked)| {
                    cwd.is_none_or(|dir| same_directory(tracked.entry.session.cwd(), dir))
                })
                .map(|(id, tracked)| {
                    let mut info = SessionInfo::new(
                        SessionId::new(id.clone()),
                        tracked.entry.session.cwd().to_path_buf(),
                    );
                    info.title = tracked.entry.title.clone();
                    info
                })
                .collect();
            (live, sessions.keys().cloned().collect::<HashSet<String>>())
        };

        // A log that cannot be read describes no session, and one session being
        // unreadable is not a reason to fail the listing of all the others.
        let summaries = stream::iter(log_files().await.unwrap_or_default())
            .map(|path| async move {
                srud_core::session_store::summarize(&path)
                    .await
                    .ok()
                    .map(|summary| (path, summary))
            })
            .buffer_unordered(MAX_SUMMARIZED_LOGS)
            .collect::<Vec<_>>()
            .await;

        let mut stored = Vec::new();
        for (path, summary) in summaries.into_iter().flatten() {
            // A log named for some other session describes one `session/load`
            // cannot find, so listing it would offer a client a session that
            // cannot be opened.
            if !names_session(&path, &summary.session_id) {
                continue;
            }
            if cwd.is_some_and(|dir| !same_directory(&summary.cwd, dir)) {
                continue;
            }
            if live_ids.contains(&*summary.session_id.0.to_string()) {
                continue;
            }
            let mut info =
                SessionInfo::new(SessionId::new(summary.session_id.to_string()), summary.cwd);
            info.title = summary.title;
            info.updated_at = Some(
                summary
                    .updated_at
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            );
            stored.push((summary.updated_at, info));
        }
        stored.sort_by_key(|(when, _)| std::cmp::Reverse(*when));

        all.extend(stored.into_iter().map(|(_, info)| info));
        all
    }

    /// Returns how many sessions are live.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .len()
    }

    /// Returns whether no session is live.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
