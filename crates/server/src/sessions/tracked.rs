//! The registry's record of one live session.

use std::sync::Arc;

use tokio::sync::watch;

use srud_core::agent::AgentProfile;
use srud_core::session::Session;
use srud_core::session_store::SessionLogWriter;
use srud_core::tools::{ToolPolicy, ToolRegistry};
use srud_protocol::srud::methods::SessionMcpStatus;

use super::mcp::{McpPhase, McpSession};

/// A tracked session: the runtime handle plus the wire-level context.
pub(super) struct Tracked {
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
    pub(super) fn new(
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

    /// The session's runtime handle.
    pub(super) fn session(&self) -> &Arc<Session> {
        &self.entry.session
    }

    /// The session and its log, cloned together.
    pub(super) fn handles(&self) -> (Arc<Session>, Arc<SessionLogWriter>) {
        (Arc::clone(&self.entry.session), Arc::clone(&self.entry.log))
    }

    /// The log this session's turns are recorded into.
    pub(super) fn log(&self) -> Arc<SessionLogWriter> {
        Arc::clone(&self.entry.log)
    }

    /// The session's display title, if it has one.
    pub(super) fn title(&self) -> Option<String> {
        self.entry.title.clone()
    }

    /// Sets the session's display title.
    pub(super) fn set_title(&mut self, title: Option<String>) {
        self.entry.title = title;
    }

    /// The model this session runs on, if one is chosen.
    pub(super) fn model(&self) -> Option<String> {
        self.selection.model.clone()
    }

    /// Sets the model this session runs on.
    pub(super) fn set_model(&mut self, model: Option<String>) {
        self.selection.model = model;
    }

    /// The thinking level this session sends, if one is chosen.
    pub(super) fn thinking(&self) -> Option<String> {
        self.selection.thinking.clone()
    }

    /// Sets the thinking level this session sends.
    pub(super) fn set_thinking(&mut self, level: Option<String>) {
        self.selection.thinking = level;
    }

    /// The agent definition this session runs.
    ///
    /// The model is whatever the session last chose, and the tool policy is the
    /// one its tools were prepared under, falling back to `agent_policy` for a
    /// session that was never prepared. Instruction blocks are empty: a session
    /// has no static role instructions of its own.
    pub(super) fn profile(&self, agent_policy: &ToolPolicy) -> AgentProfile {
        AgentProfile {
            instructions: Vec::new(),
            model: self.selection.model.clone(),
            tools: self
                .toolset
                .policy
                .clone()
                .unwrap_or_else(|| agent_policy.clone()),
        }
    }

    /// The tools this session runs with.
    ///
    /// An MCP set replaces the prepared base once it attaches. `None` is a
    /// session that was never prepared, which runs on the agent's own set.
    pub(super) fn tools(&self) -> Option<Arc<ToolRegistry>> {
        self.mcp
            .session
            .as_ref()
            .map(|mcp| Arc::clone(&mcp.tools))
            .or_else(|| self.toolset.set.clone())
    }

    /// Sets the tools this session was prepared with.
    pub(super) fn set_tools(&mut self, tools: Arc<ToolRegistry>) {
        self.toolset.set = Some(tools);
    }

    /// Sets the policy this session was prepared with.
    pub(super) fn set_tool_policy(&mut self, policy: ToolPolicy) {
        self.toolset.policy = Some(policy);
    }

    /// The policy this session was prepared with, when it has been.
    pub(super) fn tool_policy(&self) -> Option<ToolPolicy> {
        self.toolset.policy.clone()
    }

    /// Sets what this session's MCP servers contribute.
    pub(super) fn set_mcp(&mut self, mcp: Arc<McpSession>) {
        self.mcp.session = Some(mcp);
        self.set_phase(McpPhase::Ready);
    }

    /// Marks this session's servers as being connected.
    pub(super) fn set_mcp_connecting(&mut self) {
        self.mcp.waited = false;
        self.set_phase(McpPhase::Connecting);
    }

    /// Claims the one bounded wait this connection attempt gets.
    ///
    /// A later turn does not wait again: the window belongs to the attempt,
    /// not to every prompt that arrives while it is still running.
    pub(super) fn take_mcp_wait(&mut self) -> bool {
        if self.mcp.phase == McpPhase::Connecting && !self.mcp.waited {
            self.mcp.waited = true;
            true
        } else {
            false
        }
    }

    /// Records that no requested server could be reached.
    pub(super) fn set_mcp_failed(&mut self, reason: String) {
        self.set_phase(McpPhase::Failed(reason));
    }

    /// Remembers the task connecting this session's servers, so it can be aborted.
    ///
    /// A task that already finished has left its phase behind; there is nothing
    /// left to abort.
    pub(super) fn set_mcp_task(&mut self, task: tokio::task::AbortHandle) -> bool {
        if self.mcp.phase == McpPhase::Connecting {
            self.mcp.task = Some(task);
            true
        } else {
            false
        }
    }

    /// Records what a client was last told about this session's servers.
    pub(super) fn set_mcp_status(&mut self, status: SessionMcpStatus) {
        self.mcp.status = Some(status);
    }

    /// What a client was last told about this session's servers.
    pub(super) fn mcp_status(&self) -> Option<SessionMcpStatus> {
        self.mcp.status.clone()
    }

    /// How far this session's servers have got.
    pub(super) fn mcp_phase(&self) -> McpPhase {
        self.mcp.phase.clone()
    }

    /// A receiver for this session's phase changes, subscribed before a wait so
    /// nothing sent between the check and the wait is lost.
    pub(super) fn mcp_changes(&self) -> watch::Receiver<McpPhase> {
        self.mcp.changes.subscribe()
    }

    /// What this session's MCP servers contributed, when they contributed
    /// anything.
    ///
    /// `None` is a session that attached no servers: it runs on the agent's own
    /// set, and has nothing extra to say about it.
    pub(super) fn mcp_session(&self) -> Option<Arc<McpSession>> {
        self.mcp.session.clone()
    }

    /// Stops the task connecting this session's servers, if one is still running.
    pub(super) fn abort_mcp_task(&self) {
        if let Some(task) = &self.mcp.task {
            task.abort();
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
