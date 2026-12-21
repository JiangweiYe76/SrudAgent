//! The sandbox mode a session runs in.
//!
//! A mode travels as an ACP session mode rather than a config option: it
//! describes what the session is, and a client that knows nothing about
//! SrudAgent can still render and switch it. This build advertises every
//! sandbox level: read only, workspace write, and full access.

use super::{parse_params, session_not_found, Agent};
use serde_json::Value;
use srud_core::sandbox::SandboxLevel;
use srud_protocol::acp::{
    AcpError, CurrentModeUpdate, Notification, SessionId, SessionMode, SessionModeState,
    SessionNotification, SessionUpdate, SetSessionModeRequest, SetSessionModeResponse,
    CLIENT_METHOD_NAMES,
};
use srud_protocol::error::{INTERNAL_ERROR, INVALID_PARAMS};

impl Agent {
    /// The mode state a session is offered.
    ///
    /// `None` for a session that does not exist. The available list is the set
    /// this build advertises: read only, workspace write, and full access.
    pub(super) fn mode_state(&self, id: &SessionId) -> Option<SessionModeState> {
        let level = self.runtime.sessions.sandbox_level(id)?;
        Some(SessionModeState::new(
            level.id(),
            available_modes().to_vec(),
        ))
    }

    /// Switches a session's mode.
    ///
    /// Only a mode this build advertises is accepted; an unknown id is refused
    /// rather than silently run with a different boundary.
    pub(super) async fn handle_set_mode(
        &self,
        params: Value,
    ) -> Result<SetSessionModeResponse, AcpError> {
        let request: SetSessionModeRequest = parse_params(params)?;
        let Some(level) = SandboxLevel::from_id(request.mode_id.0.as_ref()) else {
            return Err(AcpError::new(
                INVALID_PARAMS,
                format!("unknown session mode `{}`", request.mode_id.0),
            ));
        };

        match self
            .runtime
            .sessions
            .set_sandbox_level(&request.session_id, level)
            .await
        {
            Ok(true) => {}
            Ok(false) => return Err(session_not_found(&request.session_id)),
            Err(err) => {
                return Err(AcpError::new(
                    INTERNAL_ERROR,
                    format!("cannot record the session mode: {err}"),
                ));
            }
        }

        self.runtime.hub.send(Notification {
            method: CLIENT_METHOD_NAMES.session_update.into(),
            params: Some(SessionNotification::new(
                request.session_id.clone(),
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(level.id())),
            )),
        });
        Ok(SetSessionModeResponse::new())
    }
}

/// The modes this build can run.
fn available_modes() -> &'static [SessionMode] {
    // Leaked once rather than rebuilt per request: the set is fixed, and a
    // client compares ids across responses.
    static MODES: std::sync::OnceLock<Vec<SessionMode>> = std::sync::OnceLock::new();
    MODES.get_or_init(|| {
        [
            SandboxLevel::ReadOnly,
            SandboxLevel::WorkspaceWrite,
            SandboxLevel::FullAccess,
        ]
        .into_iter()
        .map(|level| SessionMode::new(level.id(), level.name()).description(level.description()))
        .collect()
    })
}

#[cfg(test)]
mod tests {
    use crate::agent::support::*;
    use srud_protocol::acp::methods::SESSION_SET_MODE;
    use srud_protocol::error::{INVALID_PARAMS, SESSION_NOT_FOUND};

    #[tokio::test]
    async fn a_new_session_offers_workspace_write() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let result = new_session_result(&agent).await;

        assert_eq!(result["modes"]["currentModeId"], "workspace-write");
        let ids: Vec<&str> = result["modes"]["availableModes"]
            .as_array()
            .expect("available modes")
            .iter()
            .map(|mode| mode["id"].as_str().expect("mode id"))
            .collect();
        assert_eq!(ids, ["read-only", "workspace-write", "full-access"]);
    }

    #[tokio::test]
    async fn full_access_is_accepted() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session_result(&agent).await["sessionId"].clone();

        result_of(
            agent
                .handle(request(
                    SESSION_SET_MODE,
                    serde_json::json!({ "sessionId": session_id, "modeId": "full-access" }),
                ))
                .await,
        );
    }

    #[tokio::test]
    async fn read_only_is_accepted() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session_result(&agent).await["sessionId"].clone();

        result_of(
            agent
                .handle(request(
                    SESSION_SET_MODE,
                    serde_json::json!({ "sessionId": session_id, "modeId": "read-only" }),
                ))
                .await,
        );
    }

    #[tokio::test]
    async fn an_unknown_mode_is_refused() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session_result(&agent).await["sessionId"].clone();

        let error = error_of(
            agent
                .handle(request(
                    SESSION_SET_MODE,
                    serde_json::json!({ "sessionId": session_id, "modeId": "danger-full-access" }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), INVALID_PARAMS);
    }

    #[tokio::test]
    async fn setting_the_mode_of_an_unknown_session_is_not_found() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let error = error_of(
            agent
                .handle(request(
                    SESSION_SET_MODE,
                    serde_json::json!({ "sessionId": "missing", "modeId": "full-access" }),
                ))
                .await,
        );

        assert_eq!(i32::from(error.code), SESSION_NOT_FOUND);
        assert_eq!(
            error.data,
            Some(serde_json::json!({ "sessionId": "missing" }))
        );
    }
}
