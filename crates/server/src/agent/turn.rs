//! Running a turn.
//!
//! `session/prompt` runs one turn and resolves when it ends — the response is
//! the turn's termination signal. `session/cancel` interrupts it cooperatively,
//! `_srud/unstable/session/steer` injects input into a turn already in flight,
//! and `_srud/unstable/session/regenerate` takes the last turn's answer back and
//! answers the same words again.

use super::{parse_params, session_not_found, Agent};
use crate::convert::{prompt_outcome, prompt_parts};
use crate::events::TurnSink;
use serde_json::Value;
use srud_core::client::ModelClient;
use srud_core::session::Session;
use srud_core::session_store::SessionLogWriter;
use srud_core::types::TurnInput;
use srud_core::{EventSink, SessionEvent, SessionWriter};
use srud_protocol::acp::{AcpError, CancelNotification, PromptRequest, PromptResponse, SessionId};
use srud_protocol::error::{INTERNAL_ERROR, INVALID_PARAMS, SESSION_BUSY};
use srud_protocol::srud::methods::{
    RegenerateRequest, RegenerateResponse, SteerRequest, SteerResponse,
};
use srud_protocol::srud::turn_end::TurnEndWire;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

/// What one turn is asked to do once its session and sink are bound.
pub(super) struct TurnRequest {
    /// What the model answers.
    pub input: TurnInput,
    /// The history mark this turn answers, when its input is already recorded.
    pub opening: Option<usize>,
}

/// The handles a turn runs on, before its sink is bound.
pub(super) struct TurnRun<'a> {
    agent: &'a Agent,
    session_id: SessionId,
    session: Arc<Session>,
    log: Arc<SessionLogWriter>,
    client: Arc<dyn ModelClient>,
}

impl<'a> TurnRun<'a> {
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
    pub fn bind(self) -> Result<BoundTurn<'a>, AcpError> {
        let sink = self.agent.hub.sink_for(
            self.session.id(),
            self.agent.context_size_for(&self.session_id),
        );
        let mut sinks = self
            .agent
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
pub(super) struct BoundTurn<'a> {
    run: TurnRun<'a>,
    sink: TurnSink,
}

impl BoundTurn<'_> {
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
    pub async fn run(self, request: TurnRequest) -> Result<srud_core::turn::TurnResult, AcpError> {
        let plan = self.run.agent.turn_plan(&self.run.session_id);
        let result = srud_core::turn::run_turn_with(
            &self.run.session,
            request.input,
            srud_core::TurnOptions {
                opening: request.opening,
                sections: plan.sections(),
                model: plan.model_label.as_deref(),
                wake: false,
            },
            self.run.client.as_ref(),
            plan.tools.as_ref(),
            self.run.log.as_ref(),
            &self.sink,
        )
        .await;
        result.map_err(turn_error)
    }
}

impl Drop for BoundTurn<'_> {
    fn drop(&mut self) {
        self.run
            .agent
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

impl Agent {
    /// Resolves the handles one turn runs on.
    ///
    /// The session and its log are looked up together, so a turn cannot record
    /// against another session's log. The client is resolved here rather than at
    /// the model call: a prompt with no model to run on is not a turn, and a
    /// session named by one would be named after a message that never ran.
    pub(super) fn turn_run(&self, session_id: &SessionId) -> Result<TurnRun<'_>, AcpError> {
        let (session, log) = self
            .sessions
            .with_log(session_id)
            .ok_or_else(|| session_not_found(session_id))?;
        let client = self.client_for(session_id)?;
        Ok(TurnRun {
            agent: self,
            session_id: session_id.clone(),
            session,
            log,
            client,
        })
    }

    pub(super) async fn handle_prompt(&self, params: Value) -> Result<PromptResponse, AcpError> {
        // Held for the whole turn, so `shutdown`'s probe succeeds only once the
        // turn has settled.
        let _running = self.prompt_gate.read().await;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AcpError::new(INTERNAL_ERROR, "the agent is shutting down"));
        }

        let request: PromptRequest = parse_params(params)?;
        let turn = self.turn_run(&request.session_id)?;
        let parts = prompt_parts(&request.prompt)?;
        let turn = turn.bind()?;

        self.name_from_first_prompt(&request.session_id, &parts.text)
            .await;

        // The first turn waits for servers that are still connecting, so the
        // tool list it sends is the one the session was opened with. Bounded:
        // a slow server cannot hold the conversation.
        self.await_mcp_startup(&request.session_id).await;

        let result = turn
            .run(TurnRequest {
                input: TurnInput {
                    text: parts.text,
                    images: parts.images,
                },
                opening: None,
            })
            .await?;

        let wire: TurnEndWire = prompt_outcome(result.reason, result.error.as_deref())?;
        let response = PromptResponse::new(wire.stop_reason);
        Ok(match wire.meta {
            Some(meta) => response.meta(meta.to_meta()),
            None => response,
        })
    }

    pub(super) fn handle_cancel(&self, params: Value) -> Result<(), AcpError> {
        let request: CancelNotification = parse_params(params)?;
        let session = self.require_session(&request.session_id)?;
        // Cooperative: this signals the turn's token; the prompt reply then
        // carries `stopReason: "cancelled"`.
        session.interrupt();
        Ok(())
    }

    /// Interrupts a running turn and waits for it to close.
    ///
    /// The prompt that owns the turn removes its sink only after the turn has
    /// ended, so waiting for that removal is how this learns the turn is over
    /// without holding anything the prompt holds.
    ///
    /// Returns `false` on giving up, which only happens when the prompt never
    /// settles. The caller then refuses rather than starting a second turn on a
    /// session that still has one: two turns would record into one history in
    /// whatever order they happened to finish.
    pub(super) async fn interrupt_and_wait(&self, session_id: &SessionId) -> bool {
        // Loop, because a turn that had not claimed the session yet when the
        // first signal arrived claims it just after — the same reason
        // `shutdown` re-signals while it drains.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while self
            .active_sinks
            .lock()
            .expect("active sinks lock poisoned")
            .contains_key(session_id)
        {
            if let Some(session) = self.sessions.get(session_id) {
                session.interrupt();
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        true
    }

    /// Answers the last turn again, after discarding what it said.
    ///
    /// The session's history is the only thing that decides what the model sees,
    /// so the answer is taken back there before the second request is built —
    /// not merely stopped on the client. What the discard removes is everything
    /// the last turn appended, and nothing before it: the message the turn
    /// answered stays, which is what lets the replacement answer the same words
    /// without them being recorded twice.
    ///
    /// A turn still running is interrupted first and its end awaited, because a
    /// turn being generated is not a turn whose output can be taken back yet.
    pub(super) async fn handle_regenerate(
        &self,
        params: Value,
    ) -> Result<RegenerateResponse, AcpError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AcpError::new(INTERNAL_ERROR, "the agent is shutting down"));
        }

        let request: RegenerateRequest = parse_params(params)?;
        let turn = self.turn_run(&request.session_id)?;
        let opened = turn.session().last_prompt().ok_or_else(|| {
            AcpError::new(
                INVALID_PARAMS,
                "only a turn this session ran can be answered again",
            )
        })?;

        // A turn still arriving is stopped first and then replaced: a user
        // pressing regenerate while an answer is streaming means "not this one",
        // and the partial answer is as discardable as a finished one.
        if !self.interrupt_and_wait(&request.session_id).await {
            return Err(AcpError::new(
                SESSION_BUSY,
                "the running turn did not stop; try again once it has",
            ));
        }

        // Bound under the same lock the prompt's busy gate uses, so a prompt
        // that started between the wait and here cannot have its output cut.
        let turn = turn.bind()?;

        // The replacement is a turn, so it holds the gate `shutdown` waits on for
        // the whole of its run.
        let _running = self.prompt_gate.read().await;

        // Only the latest turn can be taken back: an older one has turns written
        // after it, and cutting history at its answer would take them with it.
        let latest = turn.log().last_turn().await.unwrap_or_default();
        if latest.map(|id| id.to_string()).as_deref() != Some(request.turn_id.as_str()) {
            return Err(AcpError::new(
                INVALID_PARAMS,
                "only the session's latest turn can be answered again",
            ));
        }
        let latest = latest.expect("checked above");

        // Recorded before the history is cut and before anything of the
        // replacement goes out: a session that could not record the discard
        // still has the answer it had, rather than a memory the log disagrees
        // with. A turn whose entries the client was shown but the log never
        // wrote has nothing to record — history already holds nothing of it.
        let cut = turn.session().state().len() > opened.mark;
        if cut {
            if let Err(err) =
                SessionWriter::record(turn.log().as_ref(), &SessionEvent::turn_discarded(latest))
                    .await
            {
                return Err(AcpError::new(
                    INTERNAL_ERROR,
                    format!("cannot record this discard: {err}"),
                ));
            }
            turn.session().truncate(opened.mark);
        }
        // Always announced, discarded or not: a client showing the turn must
        // drop it, and a client showing nothing is unaffected. Sent under the
        // discarded turn's own id rather than held until the replacement names
        // itself, because it is the answer that is leaving, not the one starting.
        turn.sink()
            .broadcast(latest, srud_core::Event::TurnDiscarded { turn_id: latest });

        let result = turn
            .run(TurnRequest {
                input: opened.input,
                opening: Some(opened.mark),
            })
            .await?;

        let wire: TurnEndWire = prompt_outcome(result.reason, result.error.as_deref())?;
        Ok(match wire.meta {
            Some(meta) => RegenerateResponse {
                stop_reason: wire.stop_reason,
                meta: meta.to_meta(),
            },
            None => RegenerateResponse {
                stop_reason: wire.stop_reason,
                meta: None,
            },
        })
    }

    pub(super) async fn handle_steer(&self, params: Value) -> Result<SteerResponse, AcpError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(AcpError::new(INTERNAL_ERROR, "the agent is shutting down"));
        }

        let request: SteerRequest = parse_params(params)?;
        let session = self
            .sessions
            .get(&request.session_id)
            .ok_or_else(|| session_not_found(&request.session_id))?;
        let parts = prompt_parts(&request.prompt)?;
        if !parts.images.is_empty() {
            return Err(AcpError::new(
                INVALID_PARAMS,
                "steering accepts text prompts only",
            ));
        }
        if !session.steer(&parts.text) {
            return Err(AcpError::new(
                SESSION_BUSY,
                "session has no active turn to steer",
            ));
        }
        // Announce the injected message the way a normal prompt does.
        if let Some(sink) = self
            .active_sinks
            .lock()
            .expect("active sinks lock poisoned")
            .get(&request.session_id)
            .cloned()
        {
            sink.emit(srud_core::types::Event::UserMessage {
                content: parts.text.clone(),
            });
        }
        Ok(SteerResponse::default())
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::support::*;
    use crate::agent::*;
    use std::sync::Arc;

    use serde_json::json;
    use srud_core::client::ModelEvent;
    use srud_core::jobs::{JobEnd, JobKind};
    use srud_protocol::acp::methods::{
        SESSION_CANCEL, SESSION_LOAD, SESSION_PROMPT, SRUD_SESSION_REGENERATE,
    };
    use srud_protocol::acp::{ContentBlock, Response, TextContent};
    use srud_protocol::error::{INTERNAL_ERROR, INVALID_PARAMS, SESSION_BUSY, SESSION_NOT_FOUND};

    #[tokio::test]
    async fn prompt_streams_updates_and_returns_stop_reason() {
        let agent = agent(scripted(vec![
            ModelEvent::TextDelta { delta: "he".into() },
            ModelEvent::TextDelta {
                delta: "llo".into(),
            },
        ]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        let mut rx = agent.subscribe();

        let result = result_of(
            agent
                .handle(request(
                    SESSION_PROMPT,
                    json!({
                        "sessionId": session_id.0.as_ref(),
                        "prompt": [{ "type": "text", "text": "hi" }]
                    }),
                ))
                .await,
        );
        assert_eq!(result["stopReason"], json!("end_turn"));

        let mut kinds = Vec::new();
        while let Ok(notification) = rx.try_recv() {
            let value = serde_json::to_value(&notification).unwrap();
            assert_eq!(value["params"]["sessionId"], json!(session_id.0.as_ref()));
            let kind = value["params"]["update"]["sessionUpdate"]
                .as_str()
                .unwrap()
                .to_string();
            // Session-metadata updates are not turn output, so they carry no
            // turn id; everything the turn loop emits does.
            if kind != "session_info_update" {
                assert!(
                    value["params"]["_meta"]["srud"]["turnId"].is_string(),
                    "{kind} carries a turn id"
                );
            }
            kinds.push(kind);
        }
        assert_eq!(
            kinds,
            vec![
                // The first prompt names the session, before any turn output.
                "session_info_update",
                // The block the turn writes ahead of the input, then the input.
                "user_message_chunk",
                "user_message_chunk",
                "agent_message_chunk",
                "agent_message_chunk"
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_turn_carries_the_provider_s_words() {
        // The client can only act on a cause it can read: "an internal error"
        // tells nobody whether to fix the key, wait, or shorten the prompt.
        let agent = agent(rejecting("401 Incorrect API key provided"));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let error = error_of(
            agent
                .handle(request(
                    SESSION_PROMPT,
                    json!({
                        "sessionId": session_id.0.as_ref(),
                        "prompt": [{ "type": "text", "text": "hi" }]
                    }),
                ))
                .await,
        );

        assert_eq!(i32::from(error.code), INTERNAL_ERROR);
        assert_eq!(
            error.message,
            "model request rejected: 401 Incorrect API key provided"
        );
        assert_eq!(
            error.data,
            Some(json!({
                "detail": "model request rejected: 401 Incorrect API key provided",
            }))
        );
    }

    #[tokio::test]
    async fn cancel_makes_prompt_return_cancelled() {
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let agent = Arc::new(agent(model));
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

        // Give the turn a moment to claim the slot and emit its first delta.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let cancel_reply = agent
            .handle(request(
                SESSION_CANCEL,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;
        assert!(matches!(cancel_reply.inner(), Response::Result { .. }));

        let result = result_of(prompt.await.unwrap());
        assert_eq!(result["stopReason"], json!("cancelled"));
    }

    #[tokio::test]
    async fn cancel_notification_makes_prompt_return_cancelled() {
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let agent = Arc::new(agent(model));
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

        // Give the turn a moment to claim the slot and emit its first delta.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        agent
            .handle_notification(notification(
                SESSION_CANCEL,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;

        let result = result_of(prompt.await.unwrap());
        assert_eq!(result["stopReason"], json!("cancelled"));
    }

    #[tokio::test]
    async fn shutdown_cancels_background_jobs() {
        let agent = agent(stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        let session = agent.sessions.get(&session_id).expect("the session");
        let job = session.jobs().start(JobKind::Shell, "sleep 60");

        let jobs = session.jobs().clone();
        let id = job.id;
        let cancel = job.cancel.clone();
        tokio::spawn(async move {
            cancel.cancelled().await;
            jobs.finish(id, JobEnd::killed("shutdown"));
        });

        assert!(
            agent.shutdown(std::time::Duration::from_secs(2)).await,
            "the job should stop within the timeout"
        );
        assert!(job.cancel.is_cancelled());
        assert_eq!(session.jobs().running(), 0);
    }

    #[tokio::test]
    async fn shutdown_interrupts_an_active_turn_and_refuses_new_prompts() {
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let agent = Arc::new(agent(model));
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

        for _ in 0..100 {
            if agent
                .sessions
                .get(&session_id)
                .is_some_and(|session| session.is_busy())
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            agent
                .sessions
                .get(&session_id)
                .is_some_and(|session| session.is_busy()),
            "the turn should have claimed the session before shutdown"
        );

        assert!(
            agent.shutdown(std::time::Duration::from_secs(2)).await,
            "the in-flight turn should settle within the timeout"
        );
        let result = result_of(prompt.await.unwrap());
        assert_eq!(result["stopReason"], json!("cancelled"));

        let error = error_of(
            agent
                .handle(request(
                    SESSION_PROMPT,
                    json!({
                        "sessionId": session_id.0.as_ref(),
                        "prompt": [{ "type": "text", "text": "after" }]
                    }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), INTERNAL_ERROR);
        assert!(
            error.message.contains("shutting down"),
            "the refusal names why: {error:?}"
        );
    }

    #[tokio::test]
    async fn prompt_again_while_busy_is_session_busy() {
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let agent = Arc::new(agent(model));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let prompt_agent = Arc::clone(&agent);
        let prompt_session = session_id.clone();
        let first = tokio::spawn(async move {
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

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let error = error_of(
            agent
                .handle(request(
                    SESSION_PROMPT,
                    json!({
                        "sessionId": session_id.0.as_ref(),
                        "prompt": [{ "type": "text", "text": "second" }]
                    }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), SESSION_BUSY);

        // Clean up: cancel so the in-flight turn finishes.
        agent
            .handle(request(
                SESSION_CANCEL,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;
        let _ = first.await.unwrap();
    }

    #[tokio::test]
    async fn prompt_on_unknown_session_is_session_not_found() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let error = error_of(
            agent
                .handle(request(
                    SESSION_PROMPT,
                    json!({
                        "sessionId": "missing",
                        "prompt": [{ "type": "text", "text": "hi" }]
                    }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), SESSION_NOT_FOUND);
    }

    #[tokio::test]
    async fn audio_prompt_is_invalid_params() {
        let agent = agent(scripted(vec![ModelEvent::TextDelta { delta: "ok".into() }]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        let blocks = vec![
            ContentBlock::Text(TextContent::new("a")),
            ContentBlock::Audio(srud_protocol::acp::AudioContent::new("data", "audio/wav")),
        ];
        let params = json!({
            "sessionId": session_id.0.as_ref(),
            "prompt": serde_json::to_value(&blocks).unwrap(),
        });
        let error = error_of(agent.handle(request(SESSION_PROMPT, params)).await);
        assert_eq!(i32::from(error.code), INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_regenerate_answers_the_last_turn_again() {
        let agent = agent(scripted(vec![
            ModelEvent::TextDelta {
                delta: "first answer".into(),
            },
            ModelEvent::Done,
        ]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        let turn_id = turn_id_of(&agent, &session_id, "Hola").await;
        assert!(!turn_id.is_empty(), "the prompt named its turn");

        let mut rx = agent.subscribe();
        let reply = tokio::time::timeout(
            Duration::from_secs(10),
            agent.handle(request(
                SRUD_SESSION_REGENERATE,
                json!({ "sessionId": session_id.0.as_ref(), "turnId": turn_id }),
            )),
        )
        .await
        .expect("a regenerate resolves rather than hanging");
        let value = result_of(reply);
        assert_eq!(value["stopReason"], json!("end_turn"), "{value:?}");

        // The question is not said again: the discard takes the answer, and the
        // replacement answers words the history already holds.
        let mut asked = 0;
        let mut discarded: Option<String> = None;
        while let Ok(notification) = rx.try_recv() {
            let value = serde_json::to_value(&notification).unwrap();
            let update = &value["params"]["update"];
            if update["sessionUpdate"] == json!("user_message_chunk") {
                asked += 1;
            }
            if let Some(id) = value["params"]["_meta"]["srud"]["turnDiscarded"].as_str() {
                discarded = Some(id.to_string());
            }
        }
        assert_eq!(
            discarded.as_deref(),
            Some(turn_id.as_str()),
            "the discard names the turn it takes back, not the one replacing it"
        );
        assert_eq!(asked, 0, "the question is not said again");
    }

    #[tokio::test]
    async fn a_failed_turn_can_be_answered_again() {
        // Retry is what the notice offers a failed turn, so the request that
        // failed has to be replaceable: the turn named its id and recorded the
        // words it was asked, even though the answer never came.
        let agent = agent(refusing_once(
            "500 upstream is unavailable",
            vec![ModelEvent::TextDelta {
                delta: "second answer".into(),
            }],
        ));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        let turn_id = turn_id_of(&agent, &session_id, "Hola").await;
        assert!(
            !turn_id.is_empty(),
            "the failed prompt still named its turn"
        );

        let reply = tokio::time::timeout(
            Duration::from_secs(10),
            agent.handle(request(
                SRUD_SESSION_REGENERATE,
                json!({ "sessionId": session_id.0.as_ref(), "turnId": turn_id }),
            )),
        )
        .await
        .expect("a regenerate resolves rather than hanging");
        let value = result_of(reply);
        assert_eq!(value["stopReason"], json!("end_turn"), "{value:?}");

        // The conversation ends with the answer, once: the failed attempt added
        // nothing to it.
        let session = agent
            .sessions
            .get(&session_id)
            .expect("the session is live");
        assert_eq!(
            session.state().history().last(),
            Some(&srud_core::types::ResponseItem::assistant("second answer"))
        );
    }

    #[tokio::test]
    async fn a_restored_session_can_answer_its_last_turn_again() {
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-regenerate"),
        );

        let first = agent(scripted(vec![ModelEvent::TextDelta {
            delta: "first answer".into(),
        }]));
        initialize(&first).await;
        let (session_id, cwd) = session_with_a_home(&first).await;
        prompt_titles(&first, &session_id, "Hola").await;
        drop(first);

        // A second agent, as after a restart: nothing in memory, everything in
        // the log. The question it must answer again is read back from history.
        let second = agent(scripted(vec![ModelEvent::TextDelta {
            delta: "second answer".into(),
        }]));
        initialize(&second).await;
        let loaded = result_of(
            second
                .handle(request(
                    SESSION_LOAD,
                    json!({
                        "sessionId": session_id.0.as_ref(),
                        "cwd": cwd,
                        "mcpServers": [],
                    }),
                ))
                .await,
        );
        let turn_id = loaded["_meta"]["srud"]["turns"][0]["turnId"]
            .as_str()
            .expect("the loaded session lists its turn")
            .to_string();

        let reply = tokio::time::timeout(
            Duration::from_secs(10),
            second.handle(request(
                SRUD_SESSION_REGENERATE,
                json!({ "sessionId": session_id.0.as_ref(), "turnId": turn_id }),
            )),
        )
        .await
        .expect("a regenerate resolves rather than being refused");
        let value = result_of(reply);
        assert_eq!(value["stopReason"], json!("end_turn"), "{value:?}");
    }
}
