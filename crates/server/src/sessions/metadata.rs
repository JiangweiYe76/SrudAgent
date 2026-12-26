//! Session metadata: title, model, thinking, sandbox, approval, and tools.

use srud_core::agent::AgentProfile;
use srud_core::sandbox::SandboxLevel;
use srud_core::session_event::SessionEvent;
use srud_core::session_log::{RecordError, SessionLog};
use srud_core::session_store::SessionLogWriter;
use srud_core::tools::{ToolPolicy, ToolRegistry};

use super::*;

/// Collapses a candidate title to a single line, or drops it when it holds no
/// visible characters.
///
/// Titles are rendered in a single-line sidebar row, so embedded newlines and
/// runs of whitespace would be truncated into something meaningless.
pub(super) fn normalise_title(title: &str) -> Option<String> {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

impl SessionManager {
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
        tracked.set_title(title);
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
        tracked.set_title(Some(title));
        Ok(true)
    }

    /// The log a session writes to, if the session exists.
    fn log_of(&self, id: &SessionId) -> Option<Arc<SessionLogWriter>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(Tracked::log)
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
        tracked.set_model(model);
        Ok(true)
    }

    /// Reads the model a session runs on, if one is chosen.
    #[must_use]
    pub fn model(&self, id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(Tracked::model)
    }

    /// The agent definition this session runs.
    ///
    /// The model is whatever the session last chose, and the tool policy is the
    /// one its tools were prepared under, falling back to `agent_policy` for a
    /// session that was never prepared. Instruction blocks are empty: a session
    /// has no static role instructions of its own.
    #[must_use]
    pub fn profile(&self, id: &SessionId, agent_policy: &ToolPolicy) -> Option<AgentProfile> {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        let tracked = sessions.get(id.0.as_ref())?;
        Some(tracked.profile(agent_policy))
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
        tracked.set_thinking(level);
        Ok(true)
    }

    /// Reads the thinking level a session sends, if one is chosen.
    #[must_use]
    pub fn thinking(&self, id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(Tracked::thinking)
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
        tracked.session().set_sandbox(level);
        Ok(true)
    }

    /// Reads whether a session asks before running a gated tool, if it exists.
    #[must_use]
    pub fn approval(&self, id: &SessionId) -> Option<bool> {
        self.get(id).map(|session| session.approval())
    }

    /// Sets whether a session asks before running a gated tool, returning
    /// whether it existed.
    ///
    /// The choice is recorded before it is applied: the log is what a resumed
    /// session is rebuilt from, so a choice that only lived in memory would
    /// change back on the next load.
    ///
    /// # Errors
    ///
    /// If the change could not be recorded.
    pub async fn set_approval(&self, id: &SessionId, ask: bool) -> Result<bool, RecordError> {
        let _changing = self.settings.lock().await;
        let Some(log) = self.log_of(id) else {
            return Ok(false);
        };
        SessionLog::record(log.as_ref(), &SessionEvent::approval(ask)).await?;

        let sessions = self.sessions.lock().expect("session map lock poisoned");
        let Some(tracked) = sessions.get(id.0.as_ref()) else {
            return Ok(false);
        };
        tracked.session().set_approval(ask);
        Ok(true)
    }

    /// Reads a session's display title, if it has one.
    #[must_use]
    pub fn title(&self, id: &SessionId) -> Option<String> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .and_then(Tracked::title)
    }

    /// Looks up a session's runtime handle by wire id.
    #[must_use]
    pub fn get(&self, id: &SessionId) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| Arc::clone(tracked.session()))
    }

    /// The tools this session runs with.
    ///
    /// An MCP set replaces the prepared base once it attaches. `None` is a
    /// session that was never prepared, which runs on the agent's own set.
    #[must_use]
    pub fn tools(&self, id: &SessionId) -> Option<Arc<ToolRegistry>> {
        let sessions = self.sessions.lock().expect("session map lock poisoned");
        sessions.get(id.0.as_ref())?.tools()
    }

    /// Sets the tools this session was prepared with and the policy they were
    /// assembled under, returning whether it exists.
    pub fn set_prepared_tools(
        &self,
        id: &SessionId,
        tools: Arc<ToolRegistry>,
        policy: ToolPolicy,
    ) -> bool {
        match self
            .sessions
            .lock()
            .expect("session map lock poisoned")
            .get_mut(id.0.as_ref())
        {
            Some(tracked) => {
                tracked.set_prepared_tools(tools, policy);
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
            .and_then(Tracked::tool_policy)
    }
}
