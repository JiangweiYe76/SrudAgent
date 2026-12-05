//! Waking an idle session when a background job settles.
//!
//! A completion reaches the model only when a request is built, and an idle
//! session builds none. This runs a turn of its own once a background job
//! settles, so the model learns of the completion as soon as the work ends
//! instead of waiting for the next thing the user says.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

use srud_core::client::ModelClient;
use srud_core::tools::ToolRegistry;
use srud_core::types::{TurnEndReason, TurnInput};
use srud_core::TurnOptions;
use srud_protocol::acp::SessionId;
use srud_protocol::srud::TURN_ENDED;

use super::mcp::{mcp_sections, tools_for};
use super::model::{context_size, model_label, resolve_client};
use super::ModelProviders;
use crate::events::{EventHub, TurnSink};
use crate::sessions::SessionManager;

/// The agent state a wake turn runs with, cloned out of the agent so the job
/// watcher task can start a turn without holding the agent itself.
#[derive(Clone)]
pub(super) struct Wake {
    pub(super) sessions: Arc<SessionManager>,
    pub(super) hub: EventHub,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) model: Option<Arc<dyn ModelClient>>,
    pub(super) providers: Option<ModelProviders>,
    pub(super) active_sinks: Arc<Mutex<HashMap<SessionId, TurnSink>>>,
    pub(super) prompt_gate: Arc<tokio::sync::RwLock<()>>,
    pub(super) shutting_down: Arc<AtomicBool>,
    pub(super) session_id: SessionId,
}

impl Wake {
    /// Runs wake turns until nothing is left to deliver.
    ///
    /// One settle can queue more than one notice, and a job that finishes while
    /// a wake turn runs queues behind it, so this repeats while the session has
    /// a completion waiting and is still idle.
    pub(super) async fn run(self) {
        loop {
            if !self.idle_with_notices() {
                return;
            }

            // Shared with prompts, so shutdown waits for this turn like any
            // other and a compaction cannot rewrite the history underneath it.
            let _running = self.prompt_gate.read().await;

            // A prompt may have claimed the session while this waited for the
            // gate. Its turn drains the notice at its next step.
            if !self.idle_with_notices() {
                return;
            }
            let Some((session, log)) = self.sessions.with_log(&self.session_id) else {
                return;
            };
            let Ok(client) = resolve_client(
                self.model.as_ref(),
                self.providers.as_ref(),
                &self.sessions,
                &self.session_id,
            ) else {
                return;
            };
            let sink = self.hub.sink_for(
                session.id(),
                context_size(self.providers.as_ref(), &self.sessions, &self.session_id),
            );
            {
                // Registering the sink is the busy gate a prompt uses. A prompt
                // that got there first means this wake is unnecessary: that turn
                // delivers the notice itself.
                let mut sinks = self
                    .active_sinks
                    .lock()
                    .expect("active sinks lock poisoned");
                if sinks.contains_key(&self.session_id) {
                    return;
                }
                sinks.insert(self.session_id.clone(), sink.clone());
            }

            let tools = tools_for(&self.sessions, &self.tools, &self.session_id);
            let sections = mcp_sections(&self.sessions, &self.session_id);
            let model = model_label(self.providers.as_ref(), &self.sessions, &self.session_id);
            let before = session.state().len();
            let result = srud_core::turn::run_turn_with(
                &session,
                TurnInput::default(),
                TurnOptions {
                    wake: true,
                    sections: &sections,
                    model: model.as_deref(),
                    ..TurnOptions::default()
                },
                client.as_ref(),
                tools.as_ref(),
                log.as_ref(),
                &sink,
            )
            .await;
            let recorded = session.state().len() > before;
            self.active_sinks
                .lock()
                .expect("active sinks lock poisoned")
                .remove(&self.session_id);

            match result {
                // Nothing recorded means nothing reached the screen: an empty
                // wake (the notice was taken by another turn) has no turn for a
                // client to close.
                Ok(result) if recorded => {
                    self.announce(result.turn_id, result.reason, result.error)
                }
                Ok(_) => {}
                // The session is run by someone else after all.
                Err(srud_core::TurnError::Busy) => return,
                // The log refused a record; another attempt would be refused the
                // same way.
                Err(srud_core::TurnError::Unrecordable(_)) => return,
            }
        }
    }

    /// Whether the session is idle with a completion waiting for the model.
    fn idle_with_notices(&self) -> bool {
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let Some(session) = self.sessions.get(&self.session_id) else {
            return false;
        };
        !session.is_busy() && session.jobs().has_notices()
    }

    /// Tells clients how a turn that had no `session/prompt` reply ended.
    fn announce(
        &self,
        turn_id: srud_core::types::TurnId,
        reason: TurnEndReason,
        error: Option<String>,
    ) {
        self.hub.send_status(
            TURN_ENDED,
            json!({
                "sessionId": self.session_id,
                "turnId": turn_id.to_string(),
                "stopReason": stop_reason(reason),
                "error": error,
            }),
        );
    }
}

/// The ACP stop reason a turn-end reason maps onto.
///
/// An errored turn has no result-bearing reason; the client reads this one with
/// the `error` field beside it.
fn stop_reason(reason: TurnEndReason) -> &'static str {
    match reason {
        TurnEndReason::Completed | TurnEndReason::Error => "end_turn",
        TurnEndReason::Interrupted => "cancelled",
        TurnEndReason::Blocked => "blocked",
    }
}
