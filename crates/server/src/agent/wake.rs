//! Waking an idle session when a background job settles.
//!
//! A completion reaches the model only when a request is built, and an idle
//! session builds none. This runs a turn of its own once a background job
//! settles, so the model learns of the completion as soon as the work ends
//! instead of waiting for the next thing the user says.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::json;

use srud_core::types::{TurnEndReason, TurnInput};
use srud_protocol::acp::SessionId;
use srud_protocol::srud::TURN_ENDED;

use super::runtime::{TurnRequest, TurnRuntime};

/// The agent state a wake turn runs with, cloned out of the agent so the job
/// watcher task can start a turn without holding the agent itself.
#[derive(Clone)]
pub(super) struct Wake {
    pub(super) runtime: TurnRuntime,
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
            let Ok(turn) = self.runtime.turn_run(&self.session_id) else {
                return;
            };
            // Binding is the busy gate a prompt uses. A prompt that got there
            // first means this wake is unnecessary: that turn delivers the
            // notice itself.
            let Ok(turn) = turn.bind() else {
                return;
            };
            let session = Arc::clone(turn.session());
            let before = session.state().len();
            let result = turn
                .run(TurnRequest {
                    input: TurnInput::default(),
                    opening: None,
                    wake: true,
                })
                .await;
            let recorded = session.state().len() > before;

            match result {
                // Nothing recorded means nothing reached the screen: an empty
                // wake (the notice was taken by another turn) has no turn for a
                // client to close.
                Ok(result) if recorded => {
                    self.announce(result.turn_id, result.reason, result.error)
                }
                Ok(_) => {}
                // The session is run by someone else, or its log refused a
                // record; another attempt would meet the same state.
                Err(_) => return,
            }
        }
    }

    /// Whether the session is idle with a completion waiting for the model.
    fn idle_with_notices(&self) -> bool {
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let Some(session) = self.runtime.sessions.get(&self.session_id) else {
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
        self.runtime.hub.send_status(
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
