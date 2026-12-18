//! Replacing a session's history with a summary.
//!
//! `_srud/unstable/session/compact` runs one summary request and records the
//! result. It is refused while a turn is running: the history a turn is writing
//! to cannot be replaced under it. The request is not a turn — it has no turn
//! id, no step, and records no usage — so the only record it leaves is the
//! compaction itself.

use std::sync::atomic::Ordering;

use serde_json::Value;

use srud_core::compact::{self, CompactError, CompactionSink};
use srud_protocol::acp::methods::{SRUD_SESSION_COMPACTED, SRUD_SESSION_COMPACTION_DELTA};
use srud_protocol::acp::AcpError;
use srud_protocol::error::{INTERNAL_ERROR, INVALID_PARAMS, SESSION_BUSY};
use srud_protocol::srud::methods::{
    CompactSessionRequest, CompactSessionResponse, SessionCompacted, SessionCompactionDelta,
};

use super::{parse_params, session_not_found, Agent};

/// Forwards the summary chunks to the client as they arrive.
struct DeltaSink<'a> {
    hub: &'a crate::events::EventHub,
    session_id: &'a srud_protocol::acp::SessionId,
}

impl CompactionSink for DeltaSink<'_> {
    fn delta(&self, chunk: &str) {
        self.hub.send_status(
            SRUD_SESSION_COMPACTION_DELTA,
            serde_json::to_value(SessionCompactionDelta {
                session_id: self.session_id.clone(),
                delta: chunk.to_owned(),
            })
            .unwrap_or(Value::Null),
        );
    }
}

impl Agent {
    pub(super) async fn handle_compact(
        &self,
        params: Value,
    ) -> Result<CompactSessionResponse, AcpError> {
        if self.runtime.shutting_down.load(Ordering::Acquire) {
            return Err(AcpError::new(INTERNAL_ERROR, "the agent is shutting down"));
        }

        let request: CompactSessionRequest = parse_params(params)?;
        let (session, log) = self
            .runtime
            .sessions
            .with_log(&request.session_id)
            .ok_or_else(|| session_not_found(&request.session_id))?;
        let client = self.client_for(&request.session_id)?;

        // Taken without waiting: a turn holds the read side for its whole run, so
        // waiting here would block until it ends instead of refusing a request
        // the caller can retry. Holding the write side keeps a prompt from
        // starting between the history the summary reads and the one it
        // replaces.
        let Ok(_running) = self.runtime.prompt_gate.try_write() else {
            return Err(AcpError::new(
                SESSION_BUSY,
                "session already has an active turn",
            ));
        };
        if session.is_busy() {
            return Err(AcpError::new(
                SESSION_BUSY,
                "session already has an active turn",
            ));
        }

        let tools = self
            .runtime
            .mcp
            .tools(&request.session_id, &self.runtime.tools);
        let sink = DeltaSink {
            hub: &self.runtime.hub,
            session_id: &request.session_id,
        };
        let result = compact::compact(
            &session,
            client.as_ref(),
            tools.as_ref(),
            log.as_ref(),
            &sink,
        )
        .await
        .map_err(compact_failed)?;

        // Compaction runs between turns, so every turn started so far sits
        // before the summary.
        let after_turns = session.turns_started();
        self.runtime.hub.send_status(
            SRUD_SESSION_COMPACTED,
            serde_json::to_value(SessionCompacted {
                session_id: request.session_id.clone(),
                summary: result.summary.clone(),
                after_turns,
            })
            .unwrap_or(Value::Null),
        );

        Ok(CompactSessionResponse {
            summary: result.summary,
            after_turns,
            meta: None,
        })
    }
}

/// Maps a compaction failure onto the wire.
///
/// A running turn is the client's to wait out; a session with no history has
/// nothing to compact; everything else happened on the agent's side.
fn compact_failed(error: CompactError) -> AcpError {
    match error {
        CompactError::Busy => AcpError::new(SESSION_BUSY, "session already has an active turn"),
        CompactError::EmptyHistory => {
            AcpError::new(INVALID_PARAMS, "there is no history to compact")
        }
        CompactError::EmptySummary => {
            AcpError::new(INTERNAL_ERROR, "the model produced no summary")
        }
        CompactError::Model(err) => AcpError::new(
            INTERNAL_ERROR,
            format!("cannot summarize the session: {err}"),
        ),
        CompactError::Record(err) => AcpError::new(
            INTERNAL_ERROR,
            format!("cannot record this compaction: {err}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::support::*;
    use serde_json::json;
    use srud_core::client::ModelEvent;
    use srud_core::types::ResponseItem;
    use srud_protocol::acp::methods::{SESSION_CANCEL, SESSION_PROMPT, SRUD_SESSION_COMPACT};
    use srud_protocol::error::INVALID_PARAMS;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn compact_replaces_the_history_and_announces_the_summary() {
        let agent = agent(scripted(vec![ModelEvent::TextDelta {
            delta: "## Goal\nfix".into(),
        }]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        prompt_titles(&agent, &session_id, "hello").await;

        let mut rx = agent.subscribe_status();
        let reply = result_of(
            agent
                .handle(request(
                    SRUD_SESSION_COMPACT,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );

        assert_eq!(reply["summary"], json!("## Goal\nfix"));
        assert_eq!(reply["afterTurns"], json!(1));
        let session = agent
            .runtime
            .sessions
            .get(&session_id)
            .expect("the session is live");
        assert_eq!(
            session.state().history().len(),
            2,
            "the old history is replaced by an env block and the summary"
        );
        assert!(matches!(
            session.state().history().last(),
            Some(ResponseItem::Message { content, .. })
                if content.contains("## Goal\nfix")
        ));

        let mut announced = false;
        let mut streamed = String::new();
        while let Ok(notification) = rx.try_recv() {
            let value = serde_json::to_value(&notification).unwrap();
            if value["method"] == json!(SRUD_SESSION_COMPACTION_DELTA) {
                streamed.push_str(value["params"]["delta"].as_str().unwrap_or_default());
            }
            if value["method"] == json!(SRUD_SESSION_COMPACTED) {
                announced = true;
                assert_eq!(value["params"]["sessionId"], json!(session_id.0.as_ref()));
                assert_eq!(value["params"]["summary"], json!("## Goal\nfix"));
                assert_eq!(value["params"]["afterTurns"], json!(1));
            }
        }
        assert_eq!(
            streamed, "## Goal\nfix",
            "the summary streams as it is written"
        );
        assert!(announced, "the compaction is announced");
    }

    #[tokio::test]
    async fn a_session_with_nothing_said_is_not_compacted() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let error = error_of(
            agent
                .handle(request(
                    SRUD_SESSION_COMPACT,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );

        assert_eq!(i32::from(error.code), INVALID_PARAMS);
        assert!(error.message.contains("no history"), "{error:?}");
    }

    #[tokio::test]
    async fn a_running_turn_is_refused() {
        let agent = Arc::new(agent(stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }])));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let prompt_agent = Arc::clone(&agent);
        let prompt_session = session_id.clone();
        let prompt = tokio::spawn(async move {
            prompt_agent
                .handle(request(
                    SESSION_PROMPT,
                    json!({
                        "sessionId": prompt_session.0.as_ref(),
                        "prompt": [{ "type": "text", "text": "go" }]
                    }),
                ))
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        let error = error_of(
            agent
                .handle(request(
                    SRUD_SESSION_COMPACT,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), srud_protocol::error::SESSION_BUSY);

        agent
            .handle(request(
                SESSION_CANCEL,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;
        let _ = prompt.await.unwrap();
    }
}
