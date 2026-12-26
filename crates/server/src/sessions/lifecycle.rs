//! Session creation, restore, fork, and log discovery.

use std::fmt::Display;

use chrono::Datelike;
use srud_core::sandbox::SandboxLevel;
use srud_core::session_event::SessionEvent;
use srud_core::session_log::SessionLog;
use srud_core::session_store::{Loaded, SessionLogWriter};

use super::jobs::seed_lost_jobs;
use super::metadata::normalise_title;
use super::workspace::{usable_directory, workspace_for};
use super::*;

/// The directory session logs are written under, beside the workspaces.
///
/// Separate from the workspaces because one is a place to work and the other is a
/// record of what happened: a session's log outlives its workspace, and a
/// workspace is removed when the session is.
pub(super) const SESSIONS_DIR: &str = "sessions";

/// The name a fork takes when its request named none.
fn fork_title(source: Option<&str>) -> String {
    match source {
        Some(title) => format!("Fork of {title}"),
        None => "Fork".to_owned(),
    }
}

/// Every session log under the configuration directory.
///
/// Walked rather than indexed: a listing has to reach all of them and a single
/// load has to reach one, and both start by knowing where they are.
pub(super) async fn log_files() -> Result<Vec<PathBuf>, RestoreError> {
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
                // A log's images live in `<log name>.attachments` beside it;
                // walking into them would visit every image on every listing.
                if path.extension().is_none_or(|ext| ext != "attachments") {
                    dirs.push(path);
                }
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
pub(super) fn names_session(path: &Path, id: &impl Display) -> bool {
    let suffix = format!("-{id}.jsonl");
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(&suffix))
}

/// Finds the log a session was written to.
///
/// Searched rather than computed: the filename carries the moment the session was
/// created, which only the write path knew. [`log_files`] is what stands in for
/// an index.
pub(super) async fn find_log(id: &SessionId) -> Result<PathBuf, RestoreError> {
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
pub(super) async fn prune_empty_log_dirs(log: &Path) {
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

impl SessionManager {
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
        log.record(&SessionEvent::approval(session.approval()))
            .await
            .map_err(|source| CreateError::Log {
                what: "the session's approval choice".into(),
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
        session.set_approval(loaded.approval);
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
        let approval = true;
        SessionLog::record(&log, &SessionEvent::approval(approval)).await?;

        let session = Arc::new(Session::restored(
            session_id,
            cwd.clone(),
            loaded.history.clone(),
            loaded.instruction.clone(),
            loaded.next_turn,
        ));
        session.set_sandbox(sandbox);
        session.set_approval(approval);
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
}
