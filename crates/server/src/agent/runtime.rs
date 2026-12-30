//! Running one turn: the services it needs, the inputs resolved from the
//! session, and the gate that keeps a session to one turn at a time.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use srud_core::agent::AgentProfile;
use srud_core::client::ModelClient;
use srud_core::prompt;
use srud_core::session::Session;
use srud_core::session_store::SessionLogWriter;
use srud_core::tools::{ToolPolicy, ToolRegistry};
use srud_core::types::TurnInput;
use srud_protocol::acp::{AcpError, SessionId};
use srud_protocol::error::{INTERNAL_ERROR, SESSION_BUSY};

use super::mcp::McpService;
use super::model::{context_size, model_label, resolve_client};
use super::permission::{PermissionBroker, SessionGate};
use super::{session_not_found, ModelProviders};
use crate::events::{EventHub, TurnSink};
use crate::sessions::SessionManager;

/// The services an agent runs against.
///
/// Cloned rather than borrowed from the agent, so a turn can outlive the call
/// that started it — the job watcher starts one from its own task.
#[derive(Clone)]
pub(crate) struct Runtime {
    pub(super) sessions: Arc<SessionManager>,
    pub(super) hub: EventHub,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) tool_policy: ToolPolicy,
    pub(super) model: Option<Arc<dyn ModelClient>>,
    pub(super) providers: Option<ModelProviders>,
    pub(super) mcp: McpService,
    pub(super) permissions: Arc<PermissionBroker>,
    pub(super) active_sinks: Arc<Mutex<HashMap<SessionId, TurnSink>>>,
    pub(super) watched_jobs: Arc<Mutex<HashSet<SessionId>>>,
    pub(super) shutting_down: Arc<AtomicBool>,
    pub(super) prompt_gate: Arc<tokio::sync::RwLock<()>>,
    pub(super) max_parallel_tool_calls: Arc<AtomicUsize>,
}

impl Runtime {
    /// Builds the services an agent starts with.
    pub(super) fn new(
        model: Option<Arc<dyn ModelClient>>,
        tools: Arc<ToolRegistry>,
        providers: Option<ModelProviders>,
    ) -> Self {
        let sessions = Arc::new(SessionManager::new());
        let hub = EventHub::new();
        Self {
            model,
            providers,
            mcp: McpService::new(None, Arc::clone(&sessions), hub.clone()),
            tools,
            tool_policy: ToolPolicy::default(),
            sessions,
            hub,
            permissions: Arc::new(PermissionBroker::new()),
            active_sinks: Arc::new(Mutex::new(HashMap::new())),
            watched_jobs: Arc::new(Mutex::new(HashSet::new())),
            shutting_down: Arc::new(AtomicBool::new(false)),
            prompt_gate: Arc::new(tokio::sync::RwLock::new(())),
            max_parallel_tool_calls: Arc::new(AtomicUsize::new(
                srud_core::DEFAULT_MAX_PARALLEL_TOOL_CALLS,
            )),
        }
    }

    /// How many read-only tool calls a step may run at the same time.
    pub(super) fn max_parallel_tool_calls(&self) -> usize {
        self.max_parallel_tool_calls.load(Ordering::Relaxed)
    }

    /// Replaces the parallel tool call limit for later steps.
    ///
    /// The stored value is clamped to `1..=MAX_PARALLEL_TOOL_CALLS`.
    pub(super) fn set_max_parallel_tool_calls(&self, value: usize) {
        self.max_parallel_tool_calls.store(
            value.clamp(1, srud_core::MAX_PARALLEL_TOOL_CALLS),
            Ordering::Relaxed,
        );
    }
    /// Resolves what one turn is configured with.
    ///
    /// Takes the profile the turn already resolved, so the session's definition
    /// is read once per turn. The servers' contribution is read here rather
    /// than with it: that part is only known once they have connected, and the
    /// first turn waits for them.
    fn plan(&self, id: &SessionId, profile: &AgentProfile) -> TurnPlan {
        let mut profile = profile.clone();
        profile.instructions.extend(self.mcp.sections(id));
        TurnPlan {
            profile,
            tools: self.mcp.tools(id, &self.tools),
        }
    }

    /// Resolves the handles one turn runs on.
    ///
    /// The session and its log are looked up together, so a turn cannot record
    /// against another session's log. The client is resolved here rather than at
    /// the model call: a prompt with no model to run on is not a turn, and a
    /// session named by one would be named after a message that never ran.
    pub(super) fn turn_run(&self, id: &SessionId) -> Result<TurnRun, AcpError> {
        let (session, log) = self
            .sessions
            .with_log(id)
            .ok_or_else(|| session_not_found(id))?;
        let profile = self
            .sessions
            .profile(id, &self.tool_policy)
            .ok_or_else(|| session_not_found(id))?;
        let thinking = self.sessions.thinking(id);
        let client = resolve_client(
            self.model.as_ref(),
            self.providers.as_ref(),
            profile.model.as_deref(),
            thinking.as_deref(),
        )?;
        Ok(TurnRun {
            runtime: self.clone(),
            profile,
            session_id: id.clone(),
            session,
            log,
            client,
        })
    }
}

/// What one turn is configured with, resolved from the session.
///
/// The profile is the agent's definition for this session: the instruction
/// blocks its servers contribute, the model it runs on, and the policy its
/// tools were kept under. `tools` is the resolved set that policy produced, so
/// a turn does not have to assemble it again.
pub(super) struct TurnPlan {
    /// The agent definition this turn runs.
    pub profile: AgentProfile,
    /// The tools this turn may call.
    pub tools: Arc<ToolRegistry>,
}

impl TurnPlan {
    /// The instruction blocks this turn's profile contributes.
    #[must_use]
    pub fn sections(&self) -> &[prompt::Section] {
        &self.profile.instructions
    }
}

/// What one turn is asked to do once its session and sink are bound.
pub(super) struct TurnRequest {
    /// What the model answers.
    pub input: TurnInput,
    /// The history mark this turn answers, when its input is already recorded.
    pub opening: Option<usize>,
    /// Whether this turn answers background job completions.
    pub wake: bool,
}

/// The handles a turn runs on, before its sink is bound.
pub(super) struct TurnRun {
    runtime: Runtime,
    /// The definition this turn resolved when it was prepared.
    profile: AgentProfile,
    session_id: SessionId,
    session: Arc<Session>,
    log: Arc<SessionLogWriter>,
    client: Arc<dyn ModelClient>,
}

impl TurnRun {
    /// The session this turn runs on.
    #[must_use]
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// The log this turn records into.
    #[must_use]
    pub fn log(&self) -> &Arc<SessionLogWriter> {
        &self.log
    }

    /// Binds the turn's sink and marks the session busy.
    ///
    /// The sink is what a steer is announced through, so it is in place before
    /// anything of the turn goes out. Binding is also the gate: a second turn
    /// for the same session is refused here, before it can change state.
    pub fn bind(self) -> Result<BoundTurn, AcpError> {
        let sink = self.runtime.hub.sink_for(
            self.session.id(),
            context_size(
                self.runtime.providers.as_ref(),
                &self.runtime.sessions,
                &self.session_id,
            ),
        );
        let mut sinks = self
            .runtime
            .active_sinks
            .lock()
            .expect("active sinks lock poisoned");
        if sinks.contains_key(&self.session_id) {
            return Err(AcpError::new(
                SESSION_BUSY,
                "session already has an active turn",
            ));
        }
        sinks.insert(self.session_id.clone(), sink.clone());
        drop(sinks);
        Ok(BoundTurn { run: self, sink })
    }
}

/// A turn whose sink is bound.
pub(super) struct BoundTurn {
    run: TurnRun,
    sink: TurnSink,
}

impl BoundTurn {
    /// The session this turn runs on.
    #[must_use]
    pub fn session(&self) -> &Arc<Session> {
        self.run.session()
    }

    /// The log this turn records into.
    #[must_use]
    pub fn log(&self) -> &Arc<SessionLogWriter> {
        self.run.log()
    }

    /// The sink the turn's events go through.
    #[must_use]
    pub fn sink(&self) -> &TurnSink {
        &self.sink
    }

    /// Runs the turn and reports why it stopped.
    ///
    /// The inputs are resolved once, before the turn starts: a `session/load`
    /// that lands while it runs replaces the session's set, and the turn keeps
    /// the one it was asked to run with.
    ///
    /// A session whose instruction blocks are not settled yet opens the turn
    /// before its servers are waited for: the env-context block and the input
    /// reach the client while the connections finish, and only the plan the
    /// model request is built from waits. Every later turn already knows its
    /// blocks, so its plan is resolved before the turn opens.
    pub async fn run(self, request: TurnRequest) -> Result<srud_core::turn::TurnResult, AcpError> {
        let TurnRequest {
            input,
            opening,
            wake,
        } = request;
        let gate = SessionGate::new(self.run.session_id.clone(), self.run.runtime.clone());
        let model = model_label(
            self.run.runtime.providers.as_ref(),
            &self.run.runtime.sessions,
            &self.run.session_id,
        );
        let max_parallel_tool_calls = self.run.runtime.max_parallel_tool_calls();
        // Read before the branch: the state guard must not be held across an await.
        let settles_blocks = self.run.session.state().sections().is_none();
        let result = if settles_blocks {
            let opened = srud_core::open_turn(
                &self.run.session,
                input,
                srud_core::OpenOptions {
                    opening,
                    model: model.as_deref(),
                    wake,
                },
                None,
                self.run.log.as_ref(),
                &self.sink,
            )
            .await
            .map_err(turn_error)?;
            self.run
                .runtime
                .mcp
                .await_startup(&self.run.session_id)
                .await;
            let plan = self
                .run
                .runtime
                .plan(&self.run.session_id, &self.run.profile);
            opened
                .run(
                    plan.sections(),
                    self.run.client.as_ref(),
                    plan.tools.as_ref(),
                    max_parallel_tool_calls,
                    Some(&gate),
                )
                .await
        } else {
            self.run
                .runtime
                .mcp
                .await_startup(&self.run.session_id)
                .await;
            let plan = self
                .run
                .runtime
                .plan(&self.run.session_id, &self.run.profile);
            srud_core::turn::run_turn_with(
                &self.run.session,
                input,
                srud_core::TurnOptions {
                    opening,
                    sections: plan.sections(),
                    model: model.as_deref(),
                    wake,
                    max_parallel_tool_calls,
                    gate: Some(&gate),
                },
                self.run.client.as_ref(),
                plan.tools.as_ref(),
                self.run.log.as_ref(),
                &self.sink,
            )
            .await
        };
        result.map_err(turn_error)
    }
}

impl Drop for BoundTurn {
    fn drop(&mut self) {
        self.run
            .runtime
            .active_sinks
            .lock()
            .expect("active sinks lock poisoned")
            .remove(&self.run.session_id);
    }
}

/// The protocol error a turn that could not run reports.
fn turn_error(err: srud_core::TurnError) -> AcpError {
    match err {
        srud_core::TurnError::Busy => {
            AcpError::new(SESSION_BUSY, "session already has an active turn")
        }
        // Distinct from `Busy`: nothing ran, and the session is still usable —
        // the log is what refused. Saying "busy" would tell the client to wait
        // for something that will never start.
        srud_core::TurnError::Unrecordable(err) => {
            AcpError::new(INTERNAL_ERROR, format!("cannot record this turn: {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::support::{initialize, new_session, scripted};
    use crate::agent::Agent;

    #[tokio::test]
    async fn a_plan_carries_the_session_tools_and_its_empty_definition() {
        let agent = Agent::new(scripted(Vec::new()), crate::standard_tools());
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let plan = agent.runtime.plan(&session_id, &AgentProfile::default());

        assert!(plan.tools.contains("read"), "the agent's tools are used");
        assert_eq!(plan.profile.model, None, "no model was chosen");
        assert!(plan.profile.instructions.is_empty(), "no server spoke");
        assert!(plan.sections().is_empty());
    }
}
