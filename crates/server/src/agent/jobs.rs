//! Background job notifications for connected clients.

use serde_json::{json, Value};
use tokio::sync::broadcast;

use srud_core::jobs::JobEvent;
use srud_protocol::acp::SessionId;
use srud_protocol::srud::JOB_UPDATED;

use super::wake::Wake;
use super::Agent;

impl Agent {
    /// Forwards a session's background job changes to clients.
    ///
    /// Registering twice is a no-op: a client that loads the same session again
    /// must not receive every job twice.
    pub(super) fn watch_jobs(&self, session_id: &SessionId) {
        {
            let mut watched = self
                .watched_jobs
                .lock()
                .expect("job watchers lock poisoned");
            if !watched.insert(session_id.clone()) {
                return;
            }
        }

        let Some(session) = self.sessions.get(session_id) else {
            self.unwatch_jobs(session_id);
            return;
        };
        let mut events = session.jobs().subscribe();
        let hub = self.hub.clone();
        let session_id = session_id.clone();
        let wake = Wake {
            sessions: std::sync::Arc::clone(&self.sessions),
            hub: self.hub.clone(),
            tools: std::sync::Arc::clone(&self.tools),
            model: self.model.clone(),
            providers: self.providers.clone(),
            active_sinks: std::sync::Arc::clone(&self.active_sinks),
            prompt_gate: std::sync::Arc::clone(&self.prompt_gate),
            shutting_down: std::sync::Arc::clone(&self.shutting_down),
            session_id: session_id.clone(),
        };
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let settled = matches!(event, JobEvent::Settled(_));
                        hub.send_status(JOB_UPDATED, params(&session_id, event));
                        // A settled job leaves a completion for the model. An
                        // idle session has no turn to drain it, so one is
                        // started here; a busy one delivers it at its next step.
                        if settled {
                            tokio::spawn(wake.clone().run());
                        }
                    }
                    // A listener that fell behind still wants the next event;
                    // current state is what matters.
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    /// Stops forwarding a session's job changes.
    pub(super) fn unwatch_jobs(&self, session_id: &SessionId) {
        self.watched_jobs
            .lock()
            .expect("job watchers lock poisoned")
            .remove(session_id);
    }
}

/// The payload a client reads for one job change.
fn params(session_id: &SessionId, event: JobEvent) -> Value {
    match event {
        JobEvent::Started(job) => json!({
            "sessionId": session_id,
            "event": "started",
            "job": job,
        }),
        JobEvent::Settled(job) => json!({
            "sessionId": session_id,
            "event": "settled",
            "job": job,
        }),
        JobEvent::Removed(job_id) => json!({
            "sessionId": session_id,
            "event": "removed",
            "jobId": job_id.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::support::*;
    use crate::agent::*;
    use serde_json::json;
    use std::time::Duration;

    use srud_core::client::ModelEvent;
    use srud_core::jobs::{JobEnd, JobKind};
    use srud_core::types::{ResponseItem, Role};
    use srud_protocol::acp::methods::SESSION_NEW;
    use srud_protocol::srud::TURN_ENDED;

    async fn next_status(
        rx: &mut tokio::sync::broadcast::Receiver<
            srud_protocol::acp::Notification<serde_json::Value>,
        >,
    ) -> serde_json::Value {
        let notification = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("a notification arrives")
            .expect("the channel is open");
        serde_json::to_value(notification).expect("the notification is JSON")
    }

    #[tokio::test]
    async fn job_updates_are_published_for_new_sessions() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let mut rx = agent.subscribe_status();

        let reply = result_of(
            agent
                .handle(request(SESSION_NEW, json!({ "cwd": "", "mcpServers": [] })))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());
        let session = agent.sessions.get(&id).expect("the session");

        let job = session.jobs().start(JobKind::Shell, "sleep 1");
        session.jobs().mark_background(job.id);

        let started = next_status(&mut rx).await;
        assert_eq!(started["method"], json!(srud_protocol::srud::JOB_UPDATED));
        assert_eq!(started["params"]["sessionId"], json!(id.0.as_ref()));
        assert_eq!(started["params"]["event"], json!("started"));
        assert_eq!(started["params"]["job"]["id"], json!(job.id.to_string()));

        session.jobs().finish(job.id, JobEnd::completed());
        let settled = next_status(&mut rx).await;
        assert_eq!(settled["params"]["event"], json!("settled"));
        assert_eq!(settled["params"]["job"]["status"], json!("completed"));
    }

    #[tokio::test]
    async fn a_settled_job_wakes_an_idle_session() {
        let agent = agent(scripted(vec![ModelEvent::TextDelta {
            delta: "ack".into(),
        }]));
        initialize(&agent).await;
        let mut rx = agent.subscribe_status();
        let session_id = new_session(&agent).await;
        prompt_once(&agent, &session_id).await;

        let session = agent.sessions.get(&session_id).expect("the session");
        let answered = session.state().history().len();
        let job = session.jobs().start(JobKind::Shell, "sleep 1");
        assert!(session.jobs().mark_background(job.id));
        // The started event, so what follows is the completion's.
        let _ = next_status(&mut rx).await;

        session
            .jobs()
            .finish(job.id, JobEnd::completed().with_detail("exit code: 0"));

        // The completion reaches clients, and then the agent says how the turn
        // it started on its own ended.
        let settled = next_status(&mut rx).await;
        assert_eq!(settled["method"], json!(srud_protocol::srud::JOB_UPDATED));
        let ended = loop {
            let value = next_status(&mut rx).await;
            if value["method"] == json!(TURN_ENDED) {
                break value;
            }
        };
        assert_eq!(ended["params"]["sessionId"], json!(session_id.0.as_ref()));
        assert_eq!(ended["params"]["turnId"], json!("2"));
        assert_eq!(ended["params"]["stopReason"], json!("end_turn"));

        // The wake turn recorded the completion and answered it, without the
        // user having said anything.
        let state = session.state();
        let history = state.history();
        assert!(history.len() > answered);
        let block = history
            .iter()
            .find_map(|item| match item {
                ResponseItem::Message {
                    role: Role::User,
                    content,
                } if content.starts_with("<job-result>") => Some(content.clone()),
                _ => None,
            })
            .expect("the completion block is in history");
        assert!(block.contains("job-1"), "{block}");
    }
}
