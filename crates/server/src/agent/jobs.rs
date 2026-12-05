//! Background job notifications for connected clients.

use serde_json::{json, Value};
use tokio::sync::broadcast;

use srud_core::jobs::JobEvent;
use srud_protocol::acp::SessionId;
use srud_protocol::srud::JOB_UPDATED;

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
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => hub.send_status(JOB_UPDATED, params(&session_id, event)),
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

    use srud_core::jobs::{JobEnd, JobKind};
    use srud_protocol::acp::methods::SESSION_NEW;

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
}
