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
//! work in the directory [`session/new`] named. [`usable_directory`] says when
//! the agent overrides that and why.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{stream, StreamExt};
use serde_json::Value;
use tokio::sync::watch;

use chrono::{Datelike, SecondsFormat};
use srud_core::jobs::{JobEnd, JobId, JobKind};
use srud_core::sandbox::SandboxLevel;
use srud_core::session::Session;
use srud_core::session_event::SessionEvent;
use srud_core::session_log::{RecordError, SessionLog};
use srud_core::session_store::{Loaded, SessionLogWriter};
use srud_core::tools::{Diagnostic, ToolPolicy, ToolRegistry};
use srud_core::types::{ResponseItem, Role};
use srud_protocol::acp::{SessionId, SessionInfo};
use srud_protocol::srud::methods::SessionMcpStatus;

use crate::config;

/// The directory per-session workspaces are created under, inside the
/// configuration directory.
const WORKSPACES_DIR: &str = "workspaces";

/// The directory session logs are written under, beside the workspaces.
///
/// Separate from the workspaces because one is a place to work and the other is a
/// record of what happened: a session's log outlives its workspace, and a
/// workspace is removed when the session is.
const SESSIONS_DIR: &str = "sessions";

/// How many stored logs are read at once while a listing is built.
///
/// Each log is a whole conversation, so one long file would otherwise hold
/// every later session behind it.
const MAX_SUMMARIZED_LOGS: usize = 8;

/// What a session's MCP servers contributed.
///
/// Kept as one value rather than two fields so the tools and the notes about
/// them cannot come from different connections: a reload replaces both or
/// neither.
pub struct McpSession {
    /// The tools the session runs with: the agent's own set plus what its
    /// servers declare.
    pub tools: Arc<ToolRegistry>,
    /// How each server asks to be used, in the order the client named them.
    pub instructions: Vec<McpInstructions>,
    /// Servers that could not be reached, in the order the client named them.
    pub failures: Vec<String>,
    /// Tools the policy left out when it assembled the set above.
    pub diagnostics: Vec<Diagnostic>,
}

/// One server's usage notes, as the handshake returned them.
pub struct McpInstructions {
    /// The name the client gave the server.
    pub server: String,
    /// The text the server sent in `initialize`.
    pub text: String,
}

/// How far a session's MCP servers have got.
///
/// A session answers before its servers do, so this is what the first prompt
/// reads: the tools a server contributes arrive when it is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpPhase {
    /// The session asked for no servers.
    Idle,
    /// At least one requested server has not settled yet.
    Connecting,
    /// Every reachable server has been attached.
    Ready,
    /// No requested server could be reached.
    Failed(String),
}

/// A tracked session: the runtime handle plus the wire-level context.
struct Tracked {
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
    /// The model this session runs on, as last chosen. Seeded from the provider
    /// configuration when the session is created, and changed only by the client
    /// that selects another one.
    model: Option<String>,
    /// The thinking level this session sends, as last chosen. Seeded from the
    /// model's default when it declares thinking, and re-projected when the
    /// model changes.
    thinking: Option<String>,
    /// What this session's MCP servers contributed, when they contributed
    /// anything.
    ///
    /// Held here rather than in the agent so a session's connections are dropped
    /// with it: closing or deleting the session closes what it opened.
    mcp: Option<Arc<McpSession>>,
    /// How far this session's servers have got.
    mcp_phase: McpPhase,
    /// What a client last heard about those servers.
    ///
    /// Kept beside the phase so a session opened again can be told the state it
    /// already had, rather than showing nothing until the next change.
    mcp_status: Option<SessionMcpStatus>,
    /// Wakes whoever is waiting for the servers to settle.
    ///
    /// Subscribed to before a wait, so the map lock is never held across one.
    mcp_changes: watch::Sender<McpPhase>,
    /// The task connecting this session's servers, aborted when it goes.
    mcp_task: Option<tokio::task::AbortHandle>,
    /// Whether a turn has already spent the bounded wait for this attempt.
    mcp_waited: bool,
    /// The tools this session runs with after its own policy narrowed the
    /// agent's set. `None` until the session is prepared.
    tools: Option<Arc<ToolRegistry>>,
    /// The policy this session was prepared with.
    tool_policy: Option<ToolPolicy>,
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
            session,
            log,
            title,
            model,
            thinking,
            mcp: None,
            mcp_phase: McpPhase::Idle,
            mcp_status: None,
            mcp_changes,
            mcp_task: None,
            mcp_waited: false,
            tools: None,
            tool_policy: None,
        }
    }

    /// Announces a phase to whoever is waiting on this session's servers.
    ///
    /// `send_replace` rather than `send`: a phase usually changes while nobody
    /// is waiting, and the value still has to be there for the first waiter.
    fn set_phase(&mut self, phase: McpPhase) {
        self.mcp_phase = phase.clone();
        self.mcp_task = None;
        self.mcp_changes.send_replace(phase);
    }
}

/// The workspace for a session that named no directory of its own.
fn workspace_for(id: srud_core::types::SessionId) -> Result<PathBuf, config::ConfigError> {
    config::home()
        .map(|home| home.join(WORKSPACES_DIR).join(id.to_string()))
        .ok_or(config::ConfigError::NoHome)
}

/// Whether `cwd` is one of the workspaces under this agent's configuration
/// directory.
///
/// The workspaces root is the agent's own registry: a directory directly in it
/// is one this agent made — for the session being removed, or for a source
/// whose fork stands there now — and is the agent's to remove when nothing
/// works in it anymore. Anything elsewhere is the user's.
fn is_our_workspace(cwd: &Path) -> bool {
    config::home()
        .map(|home| home.join(WORKSPACES_DIR))
        .is_some_and(|root| cwd.parent() == Some(root.as_path()))
}

/// The directory a client named, if it named one the session can work in.
///
/// ACP makes the working directory part of `session/new`, requires it to be an
/// absolute path, and requires the agent to use it for the session regardless
/// of where the agent itself was spawned:
/// <https://agentclientprotocol.com/protocol/session-setup#working-directory>
///
/// SrudAgent also keeps a session that works on its own, and this is where the
/// client's choice yields to it. A client that named nothing, a path that has
/// since been deleted, and a file where a directory belongs all mean the same
/// thing — the session has no working directory to work in — and each of them
/// gives the session a workspace of its own instead. That is a deliberate
/// departure from the rule above.
///
/// A relative path is refused rather than resolved. Resolving it against the
/// agent process's own directory would give an answer that holds only until the
/// agent is spawned somewhere else, which is the situation the same rule exists
/// to rule out.
fn usable_directory(cwd: Option<PathBuf>) -> Option<PathBuf> {
    cwd.filter(|dir| dir.is_absolute() && dir.is_dir())
}

/// Whether two directories are the one directory.
///
/// Canonicalised when both can be, so a client naming `/w/` or a symlink to it
/// means the same directory as the written path. Compared as written when they
/// cannot: a workspace can be gone by the time its session is loaded, and then
/// the only thing to compare is the text.
fn same_directory(recorded: &Path, requested: &Path) -> bool {
    match (recorded.canonicalize(), requested.canonicalize()) {
        (Ok(recorded), Ok(requested)) => recorded == requested,
        _ => recorded == requested,
    }
}

/// Collapses a candidate title to a single line, or drops it when it holds no
/// visible characters.
///
/// Titles are rendered in a single-line sidebar row, so embedded newlines and
/// runs of whitespace would be truncated into something meaningless.
fn normalise_title(title: &str) -> Option<String> {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// The name a fork takes when its request named none.
fn fork_title(source: Option<&str>) -> String {
    match source {
        Some(title) => format!("Fork of {title}"),
        None => "Fork".to_owned(),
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

/// Every session log under the configuration directory.
///
/// Walked rather than indexed: a listing has to reach all of them and a single
/// load has to reach one, and both start by knowing where they are.
async fn log_files() -> Result<Vec<PathBuf>, RestoreError> {
    let home = config::home().ok_or(config::ConfigError::NoHome)?;
    let mut found = Vec::new();
    let mut dirs = vec![home.join(SESSIONS_DIR)];
    while let Some(dir) = dirs.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            // A date directory this build never wrote, or one being pruned.
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// Whether `path` is the log `id` is recorded under.
///
/// Both ends of this naming go through here, because they have to agree. A log
/// renamed or copied away is one no `session/load` can find, and a session nothing
/// can load must not be named by a listing either.
fn names_session(path: &Path, id: &impl Display) -> bool {
    let suffix = format!("-{id}.jsonl");
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(&suffix))
}

/// Finds the log a session was written to.
///
/// Searched rather than computed: the filename carries the moment the session was
/// created, which only the write path knew. [`log_files`] is what stands in for
/// an index.
async fn find_log(id: &SessionId) -> Result<PathBuf, RestoreError> {
    log_files()
        .await?
        .into_iter()
        .find(|path| names_session(path, id))
        .ok_or_else(|| RestoreError::NotFound(id.clone()))
}

/// Removes the date directories a deleted log leaves behind.
///
/// Logs are filed under `sessions/YYYY/MM/DD/`, so the last log of a day leaves
/// three levels that describe nothing. Each is removed only when empty:
/// `remove_dir` refuses a directory that still holds something, which keeps
/// another session's log, and a directory a concurrent write just made, in
/// place. The walk stops at `sessions/` — the store's root stays even when
/// it is empty.
async fn prune_empty_log_dirs(log: &Path) {
    let Some(home) = config::home() else {
        return;
    };
    let root = home.join(SESSIONS_DIR);
    let mut dir = match log.parent() {
        Some(dir) if dir.starts_with(&root) => dir,
        _ => return,
    };
    while dir != root {
        if tokio::fs::remove_dir(dir).await.is_err() {
            break;
        }
        match dir.parent() {
            Some(parent) if parent.starts_with(&root) => dir = parent,
            _ => break,
        }
    }
}

/// Opens the log for a session about to work in `cwd`.
///
/// Laid out by date: `sessions/YYYY/MM/DD/session-<ts>-<id>.jsonl`.
/// The date is the session's own creation date rather than the turn's, so every
/// turn of one session lands in one file and the path reads as when the
/// conversation began.
///
/// Local time, not UTC, for the same reason `context` uses it: a reader looking for
/// today's sessions means their own today. A user east of Greenwich would
/// otherwise find a session they started after midnight filed under the day
/// before.
async fn open_log(
    session_id: srud_core::types::SessionId,
) -> Result<srud_core::session_store::SessionLogWriter, CreateError> {
    let now = chrono::Local::now();
    let home = config::home().ok_or(config::ConfigError::NoHome)?;

    let path = home.join(SESSIONS_DIR).join(format!(
        "{:04}/{:02}/{:02}/session-{}-{session_id}.jsonl",
        now.year(),
        now.month(),
        now.day(),
        now.format("%Y%m%dT%H%M%S"),
    ));

    srud_core::session_store::SessionLogWriter::create(path)
        .await
        .map_err(|source| CreateError::Log {
            what: "the session's log".into(),
            source,
        })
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

    /// Registers a fresh session and returns its wire id.
    ///
    /// `cwd` is where the client wants the session to work. A directory that
    /// exists is used as it stands and nothing is created for it. Anything else
    /// — nothing at all, a path that is not there, a file, a relative path —
    /// leaves the session with a workspace of its own under the configuration
    /// directory; see [`usable_directory`] for why.
    ///
    /// # Errors
    ///
    /// Returns [`CreateError::Config`] when the session needs a workspace and
    /// there is no configuration directory to put it in, and
    /// [`CreateError::Workspace`] when that workspace cannot be created. A
    /// session with no working directory cannot call a tool, so neither failure
    /// leaves a session half-started.
    ///
    /// `model` is the model reference the session starts on, or `None` when the
    /// caller has none to offer. It is taken here rather than set afterwards so
    /// that it is recorded before the session is announced, like everything else
    /// a session starts with: a session that answered `session/new` and then
    /// turned out to have no model recorded would be one a reader could not
    /// reconstruct.
    pub async fn create(
        &self,
        cwd: Option<PathBuf>,
        model: Option<String>,
    ) -> Result<SessionId, CreateError> {
        self.create_with_thinking(cwd, model, None).await
    }

    /// Registers a fresh session with its initial thinking level.
    ///
    /// `thinking` is recorded before the session is announced, beside the model,
    /// so a resumed session reads the same pair it started with.
    pub async fn create_with_thinking(
        &self,
        cwd: Option<PathBuf>,
        model: Option<String>,
        thinking: Option<String>,
    ) -> Result<SessionId, CreateError> {
        let session_id = srud_core::types::SessionId::new();
        let cwd = match usable_directory(cwd) {
            Some(cwd) => cwd,
            None => {
                let path = workspace_for(session_id)?;
                std::fs::create_dir_all(&path).map_err(|source| CreateError::Workspace {
                    path: path.clone(),
                    source,
                })?;
                path
            }
        };

        // The log is opened before the session is registered, so a session that
        // cannot record is never announced as created. Registering first and
        // failing after would leave a session that answers `session/new` and then
        // refuses every turn.
        let log = open_log(session_id).await?;

        let session = Arc::new(Session::with_id(session_id, cwd.clone()));
        let id = SessionId::new(session.id().to_string());

        // The session's own record, written once here rather than per turn: a log
        // that reopened with a header on every turn would give a reader as many
        // candidates for "where this session started" as the session had turns.
        // The path above dates by the local day, which is the one a person looking
        // for today's sessions means. A line's time is UTC instead: it is ordered
        // as machine time, and converted where a person reads it.
        log.record(&srud_core::session_event::SessionEvent::session(
            session_id, cwd,
        ))
        .await
        .map_err(|source| CreateError::Log {
            what: "the session's first record".into(),
            source: std::io::Error::other(source),
        })?;

        // The level is recorded before the session is announced, beside the
        // model, so a resumed session reads the level it was created with.
        log.record(&SessionEvent::sandbox(session.sandbox()))
            .await
            .map_err(|source| CreateError::Log {
                what: "the session's sandbox level".into(),
                source: std::io::Error::other(source),
            })?;

        // Recorded only when there is one, so a session that was offered no model
        // carries no record at all rather than a `null` a reader would have to
        // tell apart from a cleared selection.
        if let Some(model) = &model {
            log.record(&SessionEvent::model(Some(model.clone())))
                .await
                .map_err(|source| CreateError::Log {
                    what: "the session's model".into(),
                    source: std::io::Error::other(source),
                })?;
        }
        if let Some(level) = &thinking {
            log.record(&SessionEvent::thinking(Some(level.clone())))
                .await
                .map_err(|source| CreateError::Log {
                    what: "the session's thinking level".into(),
                    source: std::io::Error::other(source),
                })?;
        }

        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .insert(
                id.to_string(),
                Tracked::new(session, Arc::new(log), None, model, thinking),
            );
        Ok(id)
    }

    /// Brings a session back from its log, returning what was rebuilt.
    ///
    /// The repairs the log needed are written before the session is registered, for
    /// the same reason a new session's first record is: what answers has to be a
    /// session whose log and history agree. A restore of a session that is already
    /// live rebuilds from the log and records nothing — the repairs are already
    /// there, and a second writer on one log would interleave with the first.
    ///
    /// # Errors
    ///
    /// [`RestoreError::NotFound`] when no log holds that session,
    /// [`RestoreError::Cwd`] when the caller names a different directory from the
    /// one recorded, and [`RestoreError::Load`] or [`RestoreError::Repair`] when
    /// the log cannot be read or written.
    pub async fn restore(&self, id: &SessionId, cwd: &Path) -> Result<Loaded, RestoreError> {
        let _restoring = self.restoring.lock().await;

        let live = self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .contains_key(id.0.as_ref());
        let path = find_log(id).await?;

        // A session that is still open has not stopped, so nothing is repaired
        // and nothing is written: its gaps have not happened yet. It is already
        // registered, and a second writer on one log would interleave with the
        // first.
        let loaded = if live {
            srud_core::session_store::load_running(&path).await?
        } else {
            srud_core::session_store::load(&path).await?
        };
        // ACP has the client confirm the directory, so a session is not loaded
        // into a different one. A client that named no directory is not
        // disagreeing with the recorded one — it has nothing to compare — and the
        // same word means "not chosen" on `session/new`, where the agent picks.
        // Refusing here would make every session the app did not create in this
        // run unloadable, which is the only kind it has after a restart.
        if usable_directory(Some(cwd.to_path_buf())).is_some() && !same_directory(&loaded.cwd, cwd)
        {
            return Err(RestoreError::Cwd {
                recorded: loaded.cwd.clone(),
                requested: cwd.to_path_buf(),
            });
        }
        if live {
            return Ok(loaded);
        }

        let log = SessionLogWriter::create(&path).await.map_err(|source| {
            RestoreError::Repair(srud_core::session_log::RecordError::Io {
                what: "the session's log".into(),
                source,
            })
        })?;
        for repair in &loaded.repairs {
            SessionLog::record(&log, repair).await?;
        }

        let session = Arc::new(Session::restored(
            loaded.session_id,
            loaded.cwd.clone(),
            loaded.history.clone(),
            loaded.instruction.clone(),
            loaded.next_turn,
        ));
        seed_lost_jobs(&session, &loaded.history);
        session.set_sandbox(loaded.sandbox);
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .insert(
                id.to_string(),
                Tracked::new(
                    session,
                    Arc::new(log),
                    loaded.title.clone(),
                    loaded.model.clone(),
                    loaded.thinking.clone(),
                ),
            );
        Ok(loaded)
    }

    /// Copies a session's history into a session of its own.
    ///
    /// The fork stands where the source stands: every record the source's log
    /// holds is recorded again under the new id, and the source is left as it
    /// was. The working directory is shared rather than copied — the same
    /// files under two conversations — and a source whose directory is gone
    /// gives the fork a workspace of its own. A turn in flight refuses the
    /// fork rather than copying one — "the current history point" is only a
    /// point between turns.
    ///
    /// `title` names the fork, and a fork of an unnamed session is named
    /// `Fork`; a fork of a named one is named after it. The model and the
    /// thinking level come along, so the fork continues on what the source ran.
    ///
    /// # Errors
    ///
    /// [`ForkError::Restore`] when no log holds the source, [`ForkError::Load`]
    /// when that log cannot be rebuilt, [`ForkError::Busy`] while the source has
    /// a turn in flight, and the rest when the fork's workspace or log cannot be
    /// created or written.
    pub async fn fork(
        &self,
        id: &SessionId,
        title: Option<String>,
    ) -> Result<SessionId, ForkError> {
        if self
            .with_log(id)
            .is_some_and(|(session, _)| session.is_busy())
        {
            return Err(ForkError::Busy);
        }
        let path = find_log(id).await?;
        let live = self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .contains_key(id.0.as_ref());
        let loaded = if live {
            srud_core::session_store::load_running(&path).await?
        } else {
            srud_core::session_store::load(&path).await?
        };

        let session_id = srud_core::types::SessionId::new();
        // The fork shares the source's directory; only a source whose directory
        // is no longer there leaves the fork with a workspace of its own.
        let cwd = match usable_directory(Some(loaded.cwd.clone())) {
            Some(cwd) => cwd,
            None => {
                let path = workspace_for(session_id)?;
                std::fs::create_dir_all(&path).map_err(|source| CreateError::Workspace {
                    path: path.clone(),
                    source,
                })?;
                path
            }
        };

        let log = open_log(session_id).await?;
        SessionLog::record(&log, &SessionEvent::session(session_id, cwd.clone())).await?;
        // The source's records, in order, carry the history and the conversation
        // together — one copy serves both. Its own header is left behind: the
        // header above names the fork. What the source left open is closed in the
        // fork, so its next turn starts from a settled point.
        let read = srud_core::session_store::read(&path)
            .await
            .map_err(|source| CreateError::Log {
                what: "the source's records".into(),
                source,
            })?;
        for entry in &read.entries {
            if matches!(entry.event, SessionEvent::Session { .. }) {
                continue;
            }
            SessionLog::record(&log, &entry.event).await?;
        }
        for repair in &loaded.repairs {
            SessionLog::record(&log, repair).await?;
        }

        // Recorded last so the fork answers to its own name rather than to the
        // one its records carried: a title a reader takes as last set.
        let title = normalise_title(title.as_deref().unwrap_or_default())
            .or_else(|| Some(fork_title(loaded.title.as_deref())));
        if let Some(title) = &title {
            SessionLog::record(&log, &SessionEvent::title(Some(title.clone()))).await?;
        }
        let sandbox = SandboxLevel::default();
        SessionLog::record(&log, &SessionEvent::sandbox(sandbox)).await?;

        let session = Arc::new(Session::restored(
            session_id,
            cwd.clone(),
            loaded.history.clone(),
            loaded.instruction.clone(),
            loaded.next_turn,
        ));
        session.set_sandbox(sandbox);
        let wire_id = SessionId::new(session_id.to_string());
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .insert(
                wire_id.to_string(),
                Tracked::new(
                    session,
                    Arc::new(log),
                    title,
                    loaded.model.clone(),
                    loaded.thinking.clone(),
                ),
            );
        Ok(wire_id)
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
            .map(|tracked| (Arc::clone(&tracked.session), Arc::clone(&tracked.log)))
    }

    /// Interrupts every live session's active turn.
    ///
    /// Returns how many turns were signalled. A session with no active turn is
    /// left alone, so this is safe to call repeatedly while draining.
    pub fn interrupt_all(&self) -> usize {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        sessions
            .values()
            .filter(|tracked| tracked.session.interrupt())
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
            running += tracked.session.jobs().running();
            tracked.session.jobs().cancel_all();
        }
        running
    }

    /// Returns how many background jobs are still running across live sessions.
    #[must_use]
    pub fn running_jobs(&self) -> usize {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        sessions
            .values()
            .map(|tracked| tracked.session.jobs().running())
            .sum()
    }

    /// Sets a session's display title, returning whether the session existed.
    ///
    /// An empty or whitespace-only title clears it, returning the session to its
    /// unnamed state.
    ///
    /// # Errors
    ///
    /// If the title could not be recorded. The change is not applied in that case:
    /// a title a reader cannot find later is one the session does not have.
    pub async fn set_title(&self, id: &SessionId, title: &str) -> Result<bool, RecordError> {
        let _changing = self.settings.lock().await;
        let title = normalise_title(title);
        let Some(log) = self.log_of(id) else {
            return Ok(false);
        };
        SessionLog::record(log.as_ref(), &SessionEvent::title(title.clone())).await?;

        let mut sessions = self.sessions.lock().expect("session map lock poisoned");
        let Some(tracked) = sessions.get_mut(id.0.as_ref()) else {
            // Gone between the record and here, so nothing was renamed. The title
            // record is already in a log that is going with it.
            return Ok(false);
        };
        tracked.title = title;
        Ok(true)
    }

    /// Names a session only while it is still unnamed, returning whether the
    /// session now has the given title.
    ///
    /// Returns `false` if the session is unknown, already named, or the title
    /// holds nothing visible. This is how the first prompt claims the title
    /// without a later prompt overwriting a name the user has since chosen.
    ///
    /// Reading the current title and writing the record are one step under the
    /// titles lock, so two prompts cannot both believe they won.
    ///
    /// # Errors
    ///
    /// As [`SessionManager::set_title`].
    pub async fn name_if_unnamed(&self, id: &SessionId, title: &str) -> Result<bool, RecordError> {
        let _changing = self.settings.lock().await;
        let Some(title) = normalise_title(title) else {
            return Ok(false);
        };
        let Some(log) = self.log_of(id) else {
            return Ok(false);
        };
        if self.title(id).is_some() {
            return Ok(false);
        }
        SessionLog::record(log.as_ref(), &SessionEvent::title(Some(title.clone()))).await?;

        let mut sessions = self.sessions.lock().expect("session map lock poisoned");
        let Some(tracked) = sessions.get_mut(id.0.as_ref()) else {
            return Ok(false);
        };
        tracked.title = Some(title);
        Ok(true)
    }

    /// The log a session writes to, if the session exists.
    fn log_of(&self, id: &SessionId) -> Option<Arc<SessionLogWriter>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| Arc::clone(&tracked.log))
    }

    /// Sets the model a session runs on, returning whether the session existed.
    ///
    /// The reference is not validated here: this layer records what the session
    /// runs on, and whether the reference names a configured provider is the
    /// caller's to have checked — it is the one that knows the provider file.
    ///
    /// # Errors
    ///
    /// If the change could not be recorded. It is not applied in that case: the
    /// log is what a resumed session is rebuilt from, so a model that only ever
    /// existed in memory would silently change back on the next load.
    pub async fn set_model(
        &self,
        id: &SessionId,
        model: Option<String>,
    ) -> Result<bool, RecordError> {
        let _changing = self.settings.lock().await;
        let Some(log) = self.log_of(id) else {
            return Ok(false);
        };
        SessionLog::record(log.as_ref(), &SessionEvent::model(model.clone())).await?;

        let mut sessions = self.sessions.lock().expect("session map lock poisoned");
        let Some(tracked) = sessions.get_mut(id.0.as_ref()) else {
            // Gone between the record and here, so nothing was changed. The
            // record is already in a log that is going with it.
            return Ok(false);
        };
        tracked.model = model;
        Ok(true)
    }

    /// Reads the model a session runs on, if one is chosen.
    #[must_use]
    pub fn model(&self, id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(|tracked| tracked.model.clone())
    }

    /// Sets the thinking level a session sends, returning whether it existed.
    ///
    /// Like [`set_model`](Self::set_model), the value is recorded before it is
    /// applied: a level that only ever lived in memory would change back on the
    /// next load. A session that switches to a model declaring no thinking keeps
    /// the level it had, so switching back restores it.
    ///
    /// # Errors
    ///
    /// If the change could not be recorded.
    pub async fn set_thinking(
        &self,
        id: &SessionId,
        level: Option<String>,
    ) -> Result<bool, RecordError> {
        let _changing = self.settings.lock().await;
        let Some(log) = self.log_of(id) else {
            return Ok(false);
        };
        SessionLog::record(log.as_ref(), &SessionEvent::thinking(level.clone())).await?;

        let mut sessions = self.sessions.lock().expect("session map lock poisoned");
        let Some(tracked) = sessions.get_mut(id.0.as_ref()) else {
            return Ok(false);
        };
        tracked.thinking = level;
        Ok(true)
    }

    /// Reads the thinking level a session sends, if one is chosen.
    #[must_use]
    pub fn thinking(&self, id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(|tracked| tracked.thinking.clone())
    }

    /// Reads the sandbox level a session runs under, if it exists.
    #[must_use]
    pub fn sandbox_level(&self, id: &SessionId) -> Option<SandboxLevel> {
        self.get(id).map(|session| session.sandbox())
    }

    /// Sets the sandbox level a session runs under, returning whether it existed.
    ///
    /// The level is recorded before it is applied: the log is what a resumed
    /// session is rebuilt from, so a level that only lived in memory would change
    /// back on the next load.
    ///
    /// # Errors
    ///
    /// If the change could not be recorded.
    pub async fn set_sandbox_level(
        &self,
        id: &SessionId,
        level: SandboxLevel,
    ) -> Result<bool, RecordError> {
        let _changing = self.settings.lock().await;
        let Some(log) = self.log_of(id) else {
            return Ok(false);
        };
        SessionLog::record(log.as_ref(), &SessionEvent::sandbox(level)).await?;

        let sessions = self.sessions.lock().expect("session map lock poisoned");
        let Some(tracked) = sessions.get(id.0.as_ref()) else {
            return Ok(false);
        };
        tracked.session.set_sandbox(level);
        Ok(true)
    }

    /// Reads a session's display title, if it has one.
    #[must_use]
    pub fn title(&self, id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(|tracked| tracked.title.clone())
    }

    /// Looks up a session's runtime handle by wire id.
    #[must_use]
    pub fn get(&self, id: &SessionId) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| Arc::clone(&tracked.session))
    }

    /// Sets what this session's MCP servers contribute, returning whether it
    /// exists.
    ///
    /// Called with the agent's own tools plus what the session's servers
    /// declared. Replacing the value drops the previous one, which closes the
    /// connections it was holding.
    pub fn set_mcp(&self, id: &SessionId, mcp: Arc<McpSession>) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.mcp = Some(mcp);
                tracked.set_phase(McpPhase::Ready);
                true
            }
            None => false,
        }
    }

    /// Marks a session's servers as being connected, returning whether it exists.
    pub fn set_mcp_connecting(&self, id: &SessionId) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.mcp_waited = false;
                tracked.set_phase(McpPhase::Connecting);
                true
            }
            None => false,
        }
    }

    /// Claims the one bounded wait this connection attempt gets.
    ///
    /// A later turn does not wait again: the window belongs to the attempt,
    /// not to every prompt that arrives while it is still running.
    pub fn take_mcp_wait(&self, id: &SessionId) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) if tracked.mcp_phase == McpPhase::Connecting && !tracked.mcp_waited => {
                tracked.mcp_waited = true;
                true
            }
            _ => false,
        }
    }

    /// Records that no requested server could be reached.
    pub fn set_mcp_failed(&self, id: &SessionId, reason: String) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.set_phase(McpPhase::Failed(reason));
                true
            }
            None => false,
        }
    }

    /// Remembers the task connecting a session's servers, so it can be aborted.
    pub fn set_mcp_task(&self, id: &SessionId, task: tokio::task::AbortHandle) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            // A task that already finished has left its phase behind; there is
            // nothing left to abort.
            Some(tracked) if tracked.mcp_phase == McpPhase::Connecting => {
                tracked.mcp_task = Some(task);
                true
            }
            Some(_) => false,
            None => false,
        }
    }

    /// Records what a client was last told about a session's servers.
    pub fn set_mcp_status(&self, id: &SessionId, status: SessionMcpStatus) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.mcp_status = Some(status);
                true
            }
            None => false,
        }
    }

    /// What a client was last told about a session's servers.
    #[must_use]
    pub fn mcp_status(&self, id: &SessionId) -> Option<SessionMcpStatus> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(|tracked| tracked.mcp_status.clone())
    }

    /// How far a session's servers have got, if the session exists.
    #[must_use]
    pub fn mcp_phase(&self, id: &SessionId) -> Option<McpPhase> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| tracked.mcp_phase.clone())
    }

    /// Waits until a session's servers settle, or `timeout` passes.
    ///
    /// A session with no servers, or whose servers have already settled,
    /// returns at once. The returned phase is what the caller acts on: a
    /// `Connecting` left after the timeout means the wait gave up, not that
    /// the servers failed.
    pub async fn wait_for_mcp(&self, id: &SessionId, timeout: Duration) -> McpPhase {
        let Some(mut changes) = self.mcp_changes(id) else {
            return McpPhase::Idle;
        };
        let mut phase = changes.borrow().clone();
        if phase != McpPhase::Connecting {
            return phase;
        }
        let _ = tokio::time::timeout(timeout, async {
            while changes.changed().await.is_ok() {
                phase = changes.borrow().clone();
                if phase != McpPhase::Connecting {
                    return;
                }
            }
        })
        .await;
        phase
    }

    /// A receiver for a session's phase changes, subscribed before a wait so
    /// nothing sent between the check and the wait is lost.
    fn mcp_changes(&self, id: &SessionId) -> Option<watch::Receiver<McpPhase>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| tracked.mcp_changes.subscribe())
    }

    /// What this session's MCP servers contributed, when they contributed
    /// anything.
    ///
    /// `None` is a session that attached no servers: it runs on the agent's own
    /// set, and has nothing extra to say about it.
    #[must_use]
    pub fn mcp(&self, id: &SessionId) -> Option<Arc<McpSession>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(|tracked| tracked.mcp.clone())
    }

    /// The tools this session runs with.
    ///
    /// An MCP set replaces the prepared base once it attaches. `None` is a
    /// session that was never prepared, which runs on the agent's own set.
    #[must_use]
    pub fn tools(&self, id: &SessionId) -> Option<Arc<ToolRegistry>> {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        let tracked = sessions.get(id.0.as_ref())?;
        tracked
            .mcp
            .as_ref()
            .map(|mcp| Arc::clone(&mcp.tools))
            .or_else(|| tracked.tools.clone())
    }

    /// Sets the tools this session was prepared with, returning whether it exists.
    pub fn set_tools(&self, id: &SessionId, tools: Arc<ToolRegistry>) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.tools = Some(tools);
                true
            }
            None => false,
        }
    }

    /// Sets the policy this session was prepared with, returning whether it exists.
    pub fn set_tool_policy(&self, id: &SessionId, policy: ToolPolicy) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.tool_policy = Some(policy);
                true
            }
            None => false,
        }
    }

    /// The policy this session was prepared with, when it has been.
    #[must_use]
    pub fn tool_policy(&self, id: &SessionId) -> Option<ToolPolicy> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(|tracked| tracked.tool_policy.clone())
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
                if let Some(task) = tracked.mcp_task {
                    task.abort();
                }
                true
            }
            None => false,
        }
    }

    /// Whether any session other than the one owning the log at `except` works
    /// in `cwd`.
    ///
    /// Read from the map and the logs at the moment it matters rather than
    /// kept as a tally beside them: the logs are the record of who works
    /// where, and a second record of it would drift from them across a
    /// restart. A stored session counts even though nothing has opened it —
    /// its log is what holds its claim on the directory. The caller has
    /// already taken the session being removed out of the map.
    async fn workspace_shared(&self, cwd: &Path, except: &Path) -> bool {
        let live = self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .values()
            .any(|tracked| same_directory(tracked.session.cwd(), cwd));
        if live {
            return true;
        }
        for path in log_files().await.unwrap_or_default() {
            if path.as_path() == except {
                continue;
            }
            if let Ok(origin) = srud_core::session_store::origin(&path).await {
                if same_directory(&origin.cwd, cwd) {
                    return true;
                }
            }
        }
        false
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
            .and_then(|tracked| tracked.mcp_task.as_ref())
        {
            task.abort();
        }

        let Ok(path) = find_log(id).await else {
            return removed.is_some();
        };

        // A session this agent is not holding is deleted from disk alone, so what
        // it worked in is in its log rather than in memory.
        let cwd = match &removed {
            Some(tracked) => tracked.session.cwd().to_path_buf(),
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
                    cwd.is_none_or(|dir| same_directory(tracked.session.cwd(), dir))
                })
                .map(|(id, tracked)| {
                    let mut info = SessionInfo::new(
                        SessionId::new(id.clone()),
                        tracked.session.cwd().to_path_buf(),
                    );
                    info.title = tracked.title.clone();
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

/// The tool whose results can name a background job.
const SHELL_TOOL: &str = "shell";

/// Reports the background jobs a rebuilt session can no longer run.
///
/// Jobs live in memory, so a session restored after a restart has none: its
/// history still says they were running, and a model trusting that would wait
/// on work that is gone. Each unresolved job is put back on the board already
/// finished, which queues the completion the model would have received had this
/// process seen it end. The next turn delivers it; loading a session wakes
/// nothing.
fn seed_lost_jobs(session: &Session, history: &[ResponseItem]) {
    for (label, id) in unresolved_jobs(history) {
        session.jobs().restore(
            JobKind::Shell,
            label,
            id,
            JobEnd::killed("no longer available after restart"),
        );
    }
}

/// Background jobs the history leaves running, as `(command, id)`.
///
/// The tool's own reply is what says a job was left behind: `status: running`
/// with an id. An id a later completion block names, or one a `job_output` /
/// `job_kill` reply already reported as terminal or stopped, has been
/// delivered; only the rest are returned.
fn unresolved_jobs(history: &[ResponseItem]) -> Vec<(String, JobId)> {
    let mut commands: HashMap<String, String> = HashMap::new();
    let mut running: Vec<(String, JobId)> = Vec::new();
    let mut delivered: HashSet<JobId> = HashSet::new();

    for item in history {
        match item {
            ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
            } if name == SHELL_TOOL => {
                let command = serde_json::from_str::<Value>(arguments)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("command")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                commands.insert(call_id.clone(), command);
            }
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } => {
                let Ok(reply) = serde_json::from_str::<Value>(output) else {
                    continue;
                };
                if reply.get("status").and_then(Value::as_str) == Some("running") {
                    let Some(id) = reply
                        .get("job_id")
                        .and_then(Value::as_str)
                        .and_then(|text| text.parse::<JobId>().ok())
                    else {
                        continue;
                    };
                    let label = commands
                        .get(call_id)
                        .filter(|command| !command.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("{SHELL_TOOL} {id}"));
                    running.push((label, id));
                    continue;
                }
                // A job the model already read to its end, or asked to stop,
                // carries its own delivery. Reporting it lost on the next turn
                // would tell the model something it already knows.
                if let Some((id, status)) = reply_job(&reply) {
                    if reply.get("outcome").is_some()
                        || status.is_some_and(|status| status != "running")
                    {
                        delivered.insert(id);
                    }
                }
            }
            ResponseItem::Message {
                role: Role::User,
                content,
            } => delivered.extend(job_ids_in(content)),
            _ => {}
        }
    }

    running.retain(|(_, id)| !delivered.contains(id));
    running
}

/// The job id a completion block names.
fn job_ids_in(content: &str) -> impl Iterator<Item = JobId> + '_ {
    const OPEN: &str = "<job id=\"";
    content.match_indices(OPEN).filter_map(move |(at, _)| {
        let rest = &content[at + OPEN.len()..];
        let end = rest.find('"')?;
        rest[..end].parse::<JobId>().ok()
    })
}

/// The job a tool reply names, and the status it reported.
///
/// Both `job_output` and `job_kill` answer with the job they read or stopped,
/// which is how a terminal state the model already saw stays out of the lost
/// set.
fn reply_job(reply: &Value) -> Option<(JobId, Option<&str>)> {
    let job = reply.get("job")?;
    let id = job.get("id")?.as_str()?.parse::<JobId>().ok()?;
    Some((id, job.get("status").and_then(Value::as_str)))
}

#[cfg(test)]
mod tests {
    use std::env;

    use crate::config::HOME_VAR;
    use crate::test_env::{self, Guard};

    use super::*;

    /// A manager whose default workspaces land under a configuration directory
    /// of its own, so a test never writes into the developer's home.
    fn manager() -> (SessionManager, Guard) {
        let guard = Guard::take(&[HOME_VAR]);
        env::set_var(HOME_VAR, test_env::unique_dir("srud-sessions"));
        (SessionManager::new(), guard)
    }

    /// Creates a session with no directory of its own asked for, failing the
    /// test rather than the caller when the workspace cannot be made.
    async fn create(manager: &SessionManager) -> SessionId {
        manager
            .create(None, None)
            .await
            .expect("the workspace is creatable")
    }

    #[tokio::test]
    async fn cancelling_jobs_signals_every_live_session() {
        let (manager, _guard) = manager();
        let id = create(&manager).await;
        let session = manager.get(&id).expect("the session");
        let job = session
            .jobs()
            .start(srud_core::jobs::JobKind::Shell, "sleep 60");

        assert_eq!(manager.running_jobs(), 1);
        assert_eq!(manager.cancel_jobs(), 1);
        assert!(job.cancel.is_cancelled());

        session
            .jobs()
            .finish(job.id, srud_core::jobs::JobEnd::killed("test"));
        assert_eq!(manager.running_jobs(), 0);
    }

    /// Waits for the workspace removal `remove` fires in the background.
    ///
    /// The reply stops short of the directory on purpose — holding it open for
    /// thousands of files would hold the delete open with it — so a test that
    /// read the directory the instant the reply landed would race a removal it
    /// cannot see.
    async fn wait_until_gone(path: &Path) -> bool {
        for _ in 0..200 {
            if !path.exists() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    /// The path of a session's log, found by the id in its filename.
    ///
    /// Searched rather than recomputed: the name carries the moment the session
    /// was created, which only the write path knows.
    fn session_log_path(id: &SessionId) -> PathBuf {
        let home = env::var(HOME_VAR).expect("the test home");
        let mut dirs = vec![PathBuf::from(home).join(SESSIONS_DIR)];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .ends_with(&format!("-{id}.jsonl"))
                {
                    return path;
                }
            }
        }
        panic!("no log for session {id}");
    }

    /// The title records a session's log holds, oldest first.
    async fn recorded_titles(id: &SessionId) -> Vec<Option<String>> {
        let path = session_log_path(id);
        srud_core::session_store::read(&path)
            .await
            .expect("a log to read")
            .entries
            .into_iter()
            .filter_map(|entry| match entry.event {
                SessionEvent::Title { title } => Some(title),
                _ => None,
            })
            .collect()
    }

    /// The model records a session's log holds, oldest first.
    async fn recorded_models(id: &SessionId) -> Vec<Option<String>> {
        let path = session_log_path(id);
        srud_core::session_store::read(&path)
            .await
            .expect("a log to read")
            .entries
            .into_iter()
            .filter_map(|entry| match entry.event {
                SessionEvent::Model { model } => Some(model),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn every_title_change_reaches_the_log() {
        // The title is not derivable — a model wrote it, or a client chose it — so
        // a session that cannot find it in its log comes back unnamed. Clearing
        // has to be recorded too, or the cleared name comes back.
        let (manager, _env) = manager();
        let id = create(&manager).await;

        manager.name_if_unnamed(&id, "derived").await.unwrap();
        manager.set_title(&id, "chosen by the user").await.unwrap();
        manager.set_title(&id, "   ").await.unwrap();

        assert_eq!(
            recorded_titles(&id).await,
            vec![
                Some("derived".to_string()),
                Some("chosen by the user".to_string()),
                // `None` is a cleared title, written rather than omitted.
                None,
            ]
        );
    }

    #[tokio::test]
    async fn a_second_prompt_does_not_record_the_name_it_lost() {
        // Latest-wins, so an extra record would be the title a reader took even
        // though the session never adopted it.
        let (manager, _env) = manager();
        let id = create(&manager).await;

        manager.name_if_unnamed(&id, "first").await.unwrap();
        assert!(!manager.name_if_unnamed(&id, "second").await.unwrap());

        assert_eq!(recorded_titles(&id).await, vec![Some("first".to_string())]);
    }

    #[test]
    fn a_directory_named_another_way_is_the_same_directory() {
        // ACP has the client name the session's cwd again on load, and a trailing
        // separator is not a different directory.
        let dir = std::env::temp_dir();
        let with_slash = dir.join("");

        assert!(same_directory(&dir, &with_slash));
        assert!(!same_directory(&dir, Path::new("/definitely/not/this")));
    }

    #[tokio::test]
    async fn create_then_get_round_trips_the_id() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        let session = manager.get(&id).expect("the session is registered");
        assert_eq!(session.id().to_string(), id.0.as_ref());
    }

    #[tokio::test]
    async fn create_makes_a_working_directory_for_the_session() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        let session = manager.get(&id).expect("the session is registered");
        let cwd = session.cwd();
        assert!(cwd.is_dir(), "the working directory exists: {cwd:?}");

        let root = config::home()
            .expect("a configuration directory")
            .join(WORKSPACES_DIR);
        assert!(cwd.starts_with(&root), "{cwd:?} lives under {root:?}");
        assert_eq!(
            cwd.file_name().map(|name| name.to_string_lossy()),
            Some(id.0.as_ref().into()),
            "the directory is named by the session id"
        );
    }

    #[tokio::test]
    async fn sessions_get_their_own_working_directory() {
        let (manager, _env) = manager();
        let a = manager.get(&create(&manager).await).expect("registered");
        let b = manager.get(&create(&manager).await).expect("registered");
        assert_ne!(a.cwd(), b.cwd());
    }

    #[tokio::test]
    async fn a_directory_the_client_named_is_used_as_it_stands() {
        let (manager, _env) = manager();
        let chosen = test_env::unique_dir("srud-chosen");

        let id = manager
            .create(Some(chosen.clone()), None)
            .await
            .expect("no workspace is needed");

        assert_eq!(manager.get(&id).expect("registered").cwd(), chosen);
        let workspaces = config::home()
            .expect("a configuration directory")
            .join(WORKSPACES_DIR);
        assert!(
            !workspaces.exists(),
            "a named directory is used, not one made for the session: {}",
            workspaces.display()
        );
    }

    /// The workspace the session would have been given, whether or not it has
    /// been created yet.
    fn workspaces_root() -> PathBuf {
        config::home()
            .expect("a configuration directory")
            .join(WORKSPACES_DIR)
    }

    /// Asserts a session was given a workspace of its own rather than working
    /// where it was pointed.
    fn assert_given_a_workspace(manager: &SessionManager, id: &SessionId, why: &str) {
        let cwd = manager.get(id).expect("registered").cwd().to_path_buf();
        assert!(cwd.is_dir(), "{why}, and it exists: {cwd:?}");
        assert!(
            cwd.starts_with(workspaces_root()),
            "{why}: {cwd:?} is not under {}",
            workspaces_root().display()
        );
    }

    #[tokio::test]
    async fn nothing_named_for_the_client_means_a_workspace() {
        let (manager, _env) = manager();
        let id = manager
            .create(Some(PathBuf::new()), None)
            .await
            .expect("created");

        assert_given_a_workspace(&manager, &id, "an empty path names no directory");
    }

    #[tokio::test]
    async fn a_path_that_does_not_exist_means_a_workspace() {
        let (manager, _env) = manager();
        let gone = test_env::unique_dir("srud-gone").join("never-created");

        let id = manager.create(Some(gone), None).await.expect("created");

        assert_given_a_workspace(&manager, &id, "a directory that is not there");
    }

    #[tokio::test]
    async fn a_file_where_a_directory_belongs_means_a_workspace() {
        let (manager, _env) = manager();
        let file = test_env::unique_dir("srud-file").join("a-file");
        std::fs::write(&file, "not a directory").expect("a file");

        let id = manager.create(Some(file), None).await.expect("created");

        assert_given_a_workspace(&manager, &id, "a file is not a working directory");
    }

    #[tokio::test]
    async fn a_relative_path_means_a_workspace() {
        let (manager, _env) = manager();

        let id = manager
            .create(Some(PathBuf::from("relative/path")), None)
            .await
            .expect("created");

        assert_given_a_workspace(
            &manager,
            &id,
            "a relative path would resolve against the agent's own directory",
        );
    }

    #[tokio::test]
    async fn removing_a_session_removes_the_workspace_it_created() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        let cwd = manager.get(&id).expect("registered").cwd().to_path_buf();

        assert!(manager.remove(&id).await);

        assert!(wait_until_gone(&cwd).await, "{cwd:?} went with the session");
    }

    #[tokio::test]
    async fn removing_a_session_leaves_a_directory_the_client_named() {
        let (manager, _env) = manager();
        let chosen = test_env::unique_dir("srud-chosen");
        let id = manager
            .create(Some(chosen.clone()), None)
            .await
            .expect("created");

        assert!(manager.remove(&id).await);

        assert!(
            chosen.exists(),
            "the user's files are not the agent's to delete"
        );
    }

    #[tokio::test]
    async fn removing_a_fork_first_leaves_the_source_its_workspace() {
        // A fork stands in its source's directory, so the directory is not the
        // fork's to take with it.
        let (manager, _env) = manager();
        let source = create(&manager).await;
        let cwd = manager
            .get(&source)
            .expect("registered")
            .cwd()
            .to_path_buf();
        let fork = manager.fork(&source, None).await.expect("forked");

        assert!(manager.remove(&fork).await);

        assert!(cwd.exists(), "the source still works in {cwd:?}");
        assert!(manager.remove(&source).await);
        assert!(wait_until_gone(&cwd).await, "{cwd:?} went with the source");
    }

    #[tokio::test]
    async fn a_shared_workspace_goes_with_its_last_session() {
        // Deleted in any order: the directory survives until the last session
        // standing in it goes, whoever that is — here a fork of a fork outlives
        // its source.
        let (manager, _env) = manager();
        let source = create(&manager).await;
        let cwd = manager
            .get(&source)
            .expect("registered")
            .cwd()
            .to_path_buf();
        let fork = manager.fork(&source, None).await.expect("forked");
        let fork_of_fork = manager.fork(&fork, None).await.expect("forked again");

        assert!(manager.remove(&source).await);
        assert!(cwd.exists(), "two forks still work in {cwd:?}");

        assert!(manager.remove(&fork).await);
        assert!(cwd.exists(), "one fork still works in {cwd:?}");

        assert!(manager.remove(&fork_of_fork).await);
        assert!(
            wait_until_gone(&cwd).await,
            "{cwd:?} went with its last session"
        );
    }

    #[test]
    fn unknown_id_resolves_to_none() {
        let (manager, _env) = manager();
        assert!(manager.get(&SessionId::new("nope")).is_none());
    }

    #[tokio::test]
    async fn remove_drops_the_session() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        assert!(manager.remove(&id).await);
        assert!(!manager.remove(&id).await, "a second removal finds nothing");
        assert!(manager.is_empty());
    }

    #[tokio::test]
    async fn a_new_session_has_no_title() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        assert_eq!(manager.title(&id), None);
        assert!(manager.list(None).await[0].title.is_none());
    }

    #[tokio::test]
    async fn name_if_unnamed_only_the_first_caller_wins() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        assert!(manager.name_if_unnamed(&id, "first message").await.unwrap());
        // A later prompt must not clobber the name the session already has.
        assert!(!manager
            .name_if_unnamed(&id, "second message")
            .await
            .unwrap());
        assert_eq!(manager.title(&id).as_deref(), Some("first message"));
    }

    #[tokio::test]
    async fn set_title_overwrites_and_reports_unknown_ids() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        assert!(manager.name_if_unnamed(&id, "derived").await.unwrap());
        assert!(manager.set_title(&id, "chosen by the user").await.unwrap());
        assert_eq!(manager.title(&id).as_deref(), Some("chosen by the user"));
        assert!(!manager
            .set_title(&SessionId::new("nope"), "x")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn a_blank_title_clears_the_name() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        manager.name_if_unnamed(&id, "named").await.unwrap();
        assert!(manager.set_title(&id, "   \n  ").await.unwrap());
        assert_eq!(manager.title(&id), None);
        // Cleared means unnamed, so the next prompt may name it again.
        assert!(manager.name_if_unnamed(&id, "named again").await.unwrap());
    }

    #[tokio::test]
    async fn a_session_records_the_model_it_starts_on() {
        // Written at creation rather than set afterwards, so a session is never
        // announced with no model recorded.
        let (manager, _env) = manager();
        let id = manager
            .create(None, Some("openai/gpt-4o".to_string()))
            .await
            .expect("created");

        assert_eq!(manager.model(&id).as_deref(), Some("openai/gpt-4o"));
        assert_eq!(
            recorded_models(&id).await,
            vec![Some("openai/gpt-4o".to_string())]
        );
    }

    #[tokio::test]
    async fn a_session_created_with_no_model_records_none() {
        // No record at all, rather than a `null` a reader would have to tell
        // apart from a cleared selection.
        let (manager, _env) = manager();
        let id = create(&manager).await;

        assert_eq!(manager.model(&id), None);
        assert!(recorded_models(&id).await.is_empty());
    }

    #[tokio::test]
    async fn every_model_change_reaches_the_log() {
        // The model is not derivable and not constant: a session resumed without
        // this would run on whatever the default is that day, over a conversation
        // another model wrote.
        let (manager, _env) = manager();
        let id = manager
            .create(None, Some("openai/gpt-4o".to_string()))
            .await
            .expect("created");

        manager
            .set_model(&id, Some("deepseek/deepseek-chat".to_string()))
            .await
            .unwrap();

        assert_eq!(
            recorded_models(&id).await,
            vec![
                Some("openai/gpt-4o".to_string()),
                Some("deepseek/deepseek-chat".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn setting_a_model_on_an_unknown_session_reports_it() {
        let (manager, _env) = manager();

        assert!(!manager
            .set_model(&SessionId::new("nope"), Some("openai/gpt-4o".to_string()))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn a_restored_session_remembers_the_model_it_ran_on() {
        // The point of recording it: a restart rebuilds the session, and the
        // model it was using has to come back with it.
        let (manager, _env) = manager();
        let chosen = test_env::unique_dir("srud-model-restore");
        let id = manager
            .create(Some(chosen.clone()), Some("openai/gpt-4o".to_string()))
            .await
            .expect("created");
        manager.forget(&id);

        let loaded = manager
            .restore(&id, &chosen)
            .await
            .expect("the session comes back");

        assert_eq!(loaded.model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(manager.model(&id).as_deref(), Some("openai/gpt-4o"));
    }

    #[tokio::test]
    async fn titles_collapse_to_a_single_line() {
        let (manager, _env) = manager();
        let id = create(&manager).await;
        manager
            .set_title(&id, "  fix   the\n\n  timestamp  ")
            .await
            .unwrap();
        assert_eq!(manager.title(&id).as_deref(), Some("fix the timestamp"));
    }

    #[tokio::test]
    async fn list_reports_the_title() {
        let (manager, _env) = manager();
        let named = create(&manager).await;
        manager.set_title(&named, "Named session").await.unwrap();
        let listed = manager.list(None).await;
        let titled = listed
            .iter()
            .find(|info| info.session_id == named)
            .expect("the named session is listed");
        assert_eq!(titled.title.as_deref(), Some("Named session"));
    }

    #[tokio::test]
    async fn list_keeps_only_the_sessions_of_the_named_directory() {
        let (manager, _env) = manager();
        let here = test_env::unique_dir("srud-listed-here");
        let elsewhere = test_env::unique_dir("srud-listed-elsewhere");
        let kept = manager
            .create(Some(here.clone()), None)
            .await
            .expect("the directory is usable");
        let dropped = manager
            .create(Some(elsewhere), None)
            .await
            .expect("the directory is usable");

        let listed: Vec<SessionId> = manager
            .list(Some(&here))
            .await
            .into_iter()
            .map(|info| info.session_id)
            .collect();
        assert_eq!(listed, vec![kept.clone()]);

        // A session outliving this run is filtered by the directory its log
        // records, not only the ones still in memory.
        manager.forget(&kept);
        manager.forget(&dropped);
        let stored: Vec<SessionId> = manager
            .list(Some(&here))
            .await
            .into_iter()
            .map(|info| info.session_id)
            .collect();
        assert_eq!(stored, vec![kept]);
    }

    #[tokio::test]
    async fn list_reports_a_session_that_only_exists_on_disk() {
        // The case a restart produces: nothing in memory, every session on disk.
        // A client can only be shown a session it was told about, so a session the
        // agent will not name cannot be loaded.
        let (manager, _env) = manager();
        let named = create(&manager).await;
        manager
            .set_title(&named, "From an earlier run")
            .await
            .unwrap();
        manager.remove(&named).await;

        let listed = manager.list(None).await;

        assert!(
            listed.is_empty(),
            "the log went with the session: {:?}",
            listed.iter().map(|i| i.title.clone()).collect::<Vec<_>>()
        );

        // Written the way an earlier run would have left it: a log, and no entry.
        let second = create(&manager).await;
        manager.set_title(&second, "Still there").await.unwrap();
        manager.forget(&second);
        let on_disk = manager.list(None).await;
        let found = on_disk
            .iter()
            .find(|info| info.session_id == second)
            .expect("a session only on disk is still listed");
        assert_eq!(found.title.as_deref(), Some("Still there"));
        assert!(
            found.updated_at.is_some(),
            "and it says when it was last active, or the sidebar cannot order it"
        );
    }

    #[tokio::test]
    async fn list_skips_a_log_named_for_no_session() {
        // A log renamed or copied away still describes the session inside it, but
        // `session/load` finds a log by the id in its filename. Listing it would
        // offer a client a session it can select and never open.
        let (manager, _env) = manager();
        let id = create(&manager).await;
        manager.set_title(&id, "Renamed away").await.unwrap();
        manager.forget(&id);

        let path = session_log_path(&id);
        std::fs::rename(
            &path,
            path.with_file_name("session-20000101T000000_renamed.jsonl"),
        )
        .expect("the log can be renamed");

        assert!(
            manager.list(None).await.is_empty(),
            "a log no filename carries the id for describes no session a client could open"
        );
        assert!(
            matches!(
                manager.restore(&id, Path::new("")).await,
                Err(RestoreError::NotFound(_))
            ),
            "which is because `session/load` cannot find it either"
        );
    }

    #[tokio::test]
    async fn list_reports_a_stored_session_newest_first() {
        // A sidebar reads as a conversation list, so the one just used is the one
        // at the top. The order comes from each log's own last line, which is the
        // only thing that says when a session was last active.
        let (manager, _env) = manager();
        let older = create(&manager).await;
        // A log records time to the millisecond, so two sessions made in the same
        // one would be in whatever order the walk found them.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let newer = create(&manager).await;
        manager.forget(&older);
        manager.forget(&newer);

        let listed: Vec<String> = manager
            .list(None)
            .await
            .iter()
            .map(|info| info.session_id.to_string())
            .collect();

        assert_eq!(listed, vec![newer.0.to_string(), older.0.to_string()]);
    }

    #[tokio::test]
    async fn a_live_session_is_listed_from_memory_not_from_its_log() {
        // Its title in memory is the one just accepted; the log only learns of it
        // when the next record is written.
        let (manager, _env) = manager();
        let id = create(&manager).await;
        manager.set_title(&id, "Accepted").await.unwrap();

        let listed = manager.list(None).await;

        assert_eq!(listed.len(), 1, "listed once, not once per source");
        assert_eq!(listed[0].title.as_deref(), Some("Accepted"));
    }

    #[tokio::test]
    async fn closing_a_session_keeps_its_log() {
        // Closing is not deleting: the session is over, and the next listing is how
        // a client learns it can be loaded again.
        let (manager, _env) = manager();
        let id = create(&manager).await;
        manager.set_title(&id, "Finished").await.unwrap();

        assert!(manager.forget(&id));
        assert!(manager.is_empty(), "it takes no more turns");
        assert!(!manager.forget(&id), "and is not held a second time");

        let listed = manager.list(None).await;
        assert_eq!(listed.len(), 1, "but it is still there to load");
        assert_eq!(listed[0].title.as_deref(), Some("Finished"));
    }

    #[tokio::test]
    async fn removing_a_stored_session_takes_its_workspace() {
        // Deleting from the sidebar without ever opening it: the workspace is the
        // agent's to remove, and it only knows the directory from the log.
        let (manager, _env) = manager();
        let id = create(&manager).await;
        let cwd = manager.get(&id).expect("registered").cwd().to_path_buf();
        manager.forget(&id);

        assert!(manager.remove(&id).await);

        assert!(wait_until_gone(&cwd).await, "{cwd:?} went with the session");
        assert!(manager.list(None).await.is_empty(), "and so does its log");
    }

    #[tokio::test]
    async fn removing_a_stored_session_leaves_a_directory_the_client_named() {
        let (manager, _env) = manager();
        let chosen = test_env::unique_dir("srud-chosen-stored");
        let id = manager
            .create(Some(chosen.clone()), None)
            .await
            .expect("created");
        manager.forget(&id);

        assert!(manager.remove(&id).await);

        assert!(
            chosen.exists(),
            "the user's files are not the agent's to delete, loaded or not"
        );
    }

    #[tokio::test]
    async fn removing_a_session_takes_its_log() {
        // Otherwise the next listing brings a deleted session back.
        let (manager, _env) = manager();
        let id = create(&manager).await;

        assert!(manager.remove(&id).await);

        assert!(manager.list(None).await.is_empty(), "the log went too");
    }

    #[tokio::test]
    async fn removing_the_last_log_takes_its_date_directories() {
        // The log's own directory says nothing once empty. The store root stays:
        // it is where the next session's log goes.
        let (manager, _env) = manager();
        let id = create(&manager).await;
        let log = session_log_path(&id);
        let day = log.parent().expect("the day directory").to_path_buf();
        let month = day.parent().expect("the month directory").to_path_buf();
        let year = month.parent().expect("the year directory").to_path_buf();
        let root = year.parent().expect("the store root").to_path_buf();

        assert!(manager.remove(&id).await);

        assert!(!day.exists(), "{day:?} went with its last log");
        assert!(!month.exists(), "{month:?} went with its last day");
        assert!(!year.exists(), "{year:?} went with its last month");
        assert!(root.exists(), "{root:?} is the store and stays");
    }

    #[tokio::test]
    async fn removing_one_of_two_logs_keeps_their_date_directories() {
        let (manager, _env) = manager();
        let first = create(&manager).await;
        let second = create(&manager).await;
        let first_log = session_log_path(&first);
        let day = first_log.parent().expect("the day directory").to_path_buf();
        assert_eq!(session_log_path(&second).parent(), Some(day.as_path()));

        assert!(manager.remove(&first).await);

        assert!(day.exists(), "{day:?} still holds the other log");
    }

    #[tokio::test]
    async fn list_reports_the_working_directory_for_every_session() {
        let (manager, _env) = manager();
        let mut expected = [create(&manager).await, create(&manager).await];
        expected.sort_by_key(ToString::to_string);

        let mut listed = manager.list(None).await;
        listed.sort_by_key(|info| info.session_id.to_string());

        let ids: Vec<String> = listed
            .iter()
            .map(|info| info.session_id.to_string())
            .collect();
        assert_eq!(
            ids,
            expected.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        assert!(
            listed.iter().all(|info| info.cwd.is_dir()),
            "every listed session reports the directory it works in"
        );
    }

    #[test]
    fn a_lost_background_job_is_reported_from_history() {
        let history = vec![
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: SHELL_TOOL.into(),
                arguments: r#"{"command":"npm test","run_in_background":true}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: r#"{"status":"running","job_id":"job-3","output":"","lossy":false}"#.into(),
                is_error: false,
            },
            ResponseItem::user("still there?"),
        ];

        assert_eq!(
            unresolved_jobs(&history),
            vec![("npm test".to_string(), "job-3".parse().expect("a job id"))]
        );
    }

    #[test]
    fn a_job_whose_completion_was_delivered_is_not_reported_lost() {
        let history = vec![
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: SHELL_TOOL.into(),
                arguments: r#"{"command":"npm test","run_in_background":true}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: r#"{"status":"running","job_id":"job-3","output":"","lossy":false}"#.into(),
                is_error: false,
            },
            ResponseItem::user(
                "<job-result>\n  <job id=\"job-3\" kind=\"shell\" status=\"completed\">\
                 npm test — exit code: 0</job>\n</job-result>",
            ),
        ];

        assert!(unresolved_jobs(&history).is_empty());
    }

    #[test]
    fn a_job_the_model_already_handled_is_not_reported_lost() {
        let history = vec![
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: SHELL_TOOL.into(),
                arguments: r#"{"command":"npm test","run_in_background":true}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: r#"{"status":"running","job_id":"job-3","output":"","lossy":false}"#
                    .into(),
                is_error: false,
            },
            // The model read job-3's terminal state through `job_output`.
            ResponseItem::FunctionCallOutput {
                call_id: "c2".into(),
                output: r#"{"job":{"id":"job-3","kind":"shell","label":"npm test","status":"completed","detail":"exit code: 0"},"output":"","truncated":false,"lossy":false}"#
                    .into(),
                is_error: false,
            },
            ResponseItem::FunctionCall {
                call_id: "c3".into(),
                name: SHELL_TOOL.into(),
                arguments: r#"{"command":"sleep 500","run_in_background":true}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c3".into(),
                output: r#"{"status":"running","job_id":"job-4","output":"","lossy":false}"#
                    .into(),
                is_error: false,
            },
            // The model stopped job-4 itself, so its notice was suppressed.
            ResponseItem::FunctionCallOutput {
                call_id: "c4".into(),
                output: r#"{"outcome":"cancellation-requested","job":{"id":"job-4","kind":"shell","label":"sleep 500","status":"running","detail":null}}"#
                    .into(),
                is_error: false,
            },
        ];

        assert!(unresolved_jobs(&history).is_empty());
    }

    #[test]
    fn a_finished_shell_result_names_no_job() {
        let history = vec![
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: SHELL_TOOL.into(),
                arguments: r#"{"command":"ls"}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: r#"{"stdout":"a\n","stderr":"","truncated":false}"#.into(),
                is_error: false,
            },
        ];

        assert!(unresolved_jobs(&history).is_empty());
    }
}
