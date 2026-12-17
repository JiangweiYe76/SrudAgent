//! MCP state a session's servers contributed.

use std::time::Duration;

use srud_core::tools::Diagnostic;

use super::*;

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

impl SessionManager {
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
                tracked.mcp.session = Some(mcp);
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
                tracked.mcp.waited = false;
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
            Some(tracked) if tracked.mcp.phase == McpPhase::Connecting && !tracked.mcp.waited => {
                tracked.mcp.waited = true;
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
            Some(tracked) if tracked.mcp.phase == McpPhase::Connecting => {
                tracked.mcp.task = Some(task);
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
                tracked.mcp.status = Some(status);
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
            .and_then(|tracked| tracked.mcp.status.clone())
    }

    /// How far a session's servers have got, if the session exists.
    #[must_use]
    pub fn mcp_phase(&self, id: &SessionId) -> Option<McpPhase> {
        self.sessions
            .lock()
            .expect("session map lock poisoned")
            .get(id.0.as_ref())
            .map(|tracked| tracked.mcp.phase.clone())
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
            .map(|tracked| tracked.mcp.changes.subscribe())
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
            .and_then(|tracked| tracked.mcp.session.clone())
    }
}
