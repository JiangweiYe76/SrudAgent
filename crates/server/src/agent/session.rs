//! Creating, naming and closing sessions.
//!
//! `session/new` registers a session against the directory the client named,
//! or against a workspace of its own when it named none; `session/list`
//! reports what the registry holds; `session/close` and `session/delete`
//! deregister it. A session's title comes from the message that opened it and
//! can be overridden by a client.

use super::{parse_params, session_not_found, Agent};
use serde_json::Value;
use srud_core::tools::{ToolId, ToolPolicy};
use srud_protocol::acp::{
    AcpError, CloseSessionRequest, DeleteSessionRequest, ListSessionsRequest, ListSessionsResponse,
    Meta, NewSessionRequest, NewSessionResponse, SessionId,
};
use srud_protocol::error::{INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, SESSION_BUSY};
use srud_protocol::srud::meta::SrudMeta;
use srud_protocol::srud::methods::{
    ForkSessionRequest, ForkSessionResponse, SetSessionTitleRequest, SetSessionTitleResponse,
};

impl Agent {
    pub(super) async fn handle_new_session(
        &self,
        params: Value,
    ) -> Result<NewSessionResponse, AcpError> {
        let request: NewSessionRequest = parse_params(params)?;
        // Seeded from the configured default so the session and its log agree
        // from the first record, and nothing later has to guess what it was
        // running on before anyone chose. Nothing is seeded when no default is
        // set — the session opens with the picker waiting rather than with a
        // model its user never named.
        let start = self
            .runtime
            .providers
            .as_ref()
            .and_then(|providers| providers.store.start_reference());
        let start_thinking = start.as_deref().and_then(|reference| {
            let providers = self.runtime.providers.as_ref()?;
            let (_, model) = providers.store.resolve(reference).ok()?;
            model
                .default_thinking()
                .map(|level| level.as_str().to_owned())
        });
        let session_id = self
            .runtime
            .sessions
            .create_with_thinking(Some(request.cwd), start, start_thinking)
            .await
            .map_err(|err| {
                AcpError::new(
                    INTERNAL_ERROR,
                    format!("could not create the session workspace: {err}"),
                )
            })?;
        self.watch_jobs(&session_id);
        // Read back rather than guessed at: the agent may have settled on a
        // workspace of its own instead of the directory the client named, and
        // the servers start where the session works.
        let cwd = self
            .runtime
            .sessions
            .get(&session_id)
            .map(|session| session.cwd().to_path_buf())
            .ok_or_else(|| {
                AcpError::new(INTERNAL_ERROR, "the session it created is not registered")
            })?;
        // Started before the session is announced, so the tools it asked for are
        // on their way by the time it can be used. A transport this agent does
        // not declare fails the call; a server that cannot be reached leaves the
        // session running without its tools.
        if let Err(err) = self.prepare_session_tools(&session_id, request.meta.as_ref()) {
            self.runtime.sessions.remove(&session_id).await;
            return Err(err);
        }
        let tools = self.runtime.mcp.tools(&session_id, &self.runtime.tools);
        if let Err(err) = self.runtime.mcp.start(
            &session_id,
            &cwd,
            &request.mcp_servers,
            tools,
            &self.runtime.tool_policy,
        ) {
            self.runtime.sessions.remove(&session_id).await;
            return Err(err);
        }
        let mut response = NewSessionResponse::new(session_id.clone());
        // Offered to a client that may render it, and ignored by one that does
        // not know the category — which is the whole reason it travels here
        // rather than through a method of SrudAgent's own.
        if let Some(options) = self.config_options(&session_id) {
            response = response.config_options(options);
        }
        if let Some(modes) = self.mode_state(&session_id) {
            response = response.modes(modes);
        }
        // The client named a directory or the agent made one for it; which of
        // the two happened is only known here, so the path travels back with the
        // new session rather than being guessed at on the client side.
        let srud = SrudMeta {
            cwd: Some(cwd.to_string_lossy().into_owned()),
            ..Default::default()
        };
        Ok(response.meta(srud.to_meta()))
    }

    pub(super) async fn handle_list(
        &self,
        params: Value,
    ) -> Result<ListSessionsResponse, AcpError> {
        let request: ListSessionsRequest = parse_params(params)?;
        if request.cwd.as_ref().is_some_and(|cwd| !cwd.is_absolute()) {
            return Err(AcpError::new(
                INVALID_PARAMS,
                "session/list cwd must be an absolute path",
            ));
        }
        // This agent never issues a cursor, so any cursor supplied names a page
        // that cannot exist.
        if request.cursor.is_some() {
            return Err(AcpError::new(
                INVALID_PARAMS,
                "session/list cursor is invalid: this agent issues no cursors",
            ));
        }
        Ok(ListSessionsResponse::new(
            self.runtime.sessions.list(request.cwd.as_deref()).await,
        ))
    }

    pub(super) async fn handle_close(&self, params: Value) -> Result<(), AcpError> {
        let request: CloseSessionRequest = parse_params(params)?;
        // Closing is idempotent: a session that is no longer held has nothing
        // to stop or release, so it answers with the same empty result.
        if self.runtime.sessions.get(&request.session_id).is_none() {
            return Ok(());
        }
        // ACP requires the ongoing work to be cancelled and finished before the
        // resources are released, so the turn is stopped and awaited rather than
        // left running against a session the agent no longer holds.
        if !self.interrupt_and_wait(&request.session_id).await {
            return Err(AcpError::new(
                SESSION_BUSY,
                "the running turn did not stop; try again once it has",
            ));
        }
        // Closing leaves the log where it is: the session is over, not deleted, and
        // is what the next `session/list` reports so a client can load it again.
        self.runtime.sessions.forget(&request.session_id);
        self.unwatch_jobs(&request.session_id);
        Ok(())
    }

    pub(super) async fn handle_delete(&self, params: Value) -> Result<(), AcpError> {
        let request: DeleteSessionRequest = parse_params(params)?;
        // ACP defines `session/delete` as removing the session from `session/list`,
        // not as stopping it: a client that wants a running session gone cancels or
        // closes it first. Refusing keeps the two meanings apart and keeps a turn
        // from writing into a log this call is about to unlink.
        if self
            .runtime
            .active_sinks
            .lock()
            .expect("active sinks lock poisoned")
            .contains_key(&request.session_id)
        {
            return Err(AcpError::new(
                SESSION_BUSY,
                "the session has an active turn; cancel it before deleting",
            ));
        }
        // Deleting a session that is already gone succeeds silently, as ACP
        // defines; there is nothing left to remove.
        self.runtime.sessions.remove(&request.session_id).await;
        self.unwatch_jobs(&request.session_id);
        Ok(())
    }

    /// Names an unnamed session after the message that opened it.
    ///
    /// A session is named by its first prompt and never re-derived: later turns
    /// must not overwrite it, and a rename the user has already made wins. When
    /// this call is the one that named the session, it broadcasts the title so
    /// every attached client renders it without asking.
    ///
    /// A title that cannot be recorded is not announced, but does not fail the
    /// prompt: the name is cosmetic, and the turn it opened still has to run. The
    /// failure is dropped, which is the one place that is the right answer — a
    /// disk that refused the title will refuse the turn's own records a moment
    /// later and report it there.
    pub(super) async fn name_from_first_prompt(&self, session_id: &SessionId, text: &str) {
        let title = title_from_prompt(text);
        if let Ok(true) = self
            .runtime
            .sessions
            .name_if_unnamed(session_id, &title)
            .await
        {
            self.broadcast_title(session_id, Some(title));
        }
    }

    pub(super) async fn handle_set_title(
        &self,
        params: Value,
    ) -> Result<SetSessionTitleResponse, AcpError> {
        let request: SetSessionTitleRequest = parse_params(params)?;
        match self
            .runtime
            .sessions
            .set_title(&request.session_id, &request.title)
            .await
        {
            Ok(true) => {}
            Ok(false) => return Err(session_not_found(&request.session_id)),
            Err(err) => {
                return Err(AcpError::new(
                    INTERNAL_ERROR,
                    format!("cannot record the title: {err}"),
                ));
            }
        }
        // Echo the effective title rather than the request's, so a blank title
        // is reported as the clear it was.
        let title = self.runtime.sessions.title(&request.session_id);
        self.broadcast_title(&request.session_id, title.clone());
        Ok(SetSessionTitleResponse { title, meta: None })
    }

    /// Copies a session's history into a session of its own.
    ///
    /// The fork stands where the source stands and the source is left as it
    /// was. A turn in flight refuses the fork rather than copying one.
    pub(super) async fn handle_fork(&self, params: Value) -> Result<ForkSessionResponse, AcpError> {
        let request: ForkSessionRequest = parse_params(params)?;
        let session_id = self
            .runtime
            .sessions
            .fork(&request.session_id, request.title)
            .await
            .map_err(|err| match err {
                crate::sessions::ForkError::Restore(crate::sessions::RestoreError::NotFound(
                    id,
                )) => session_not_found(&id),
                crate::sessions::ForkError::Busy => AcpError::new(
                    INVALID_REQUEST,
                    "cannot fork a session while a turn is in flight",
                ),
                err => AcpError::new(INTERNAL_ERROR, format!("could not fork the session: {err}")),
            })?;
        Ok(ForkSessionResponse {
            session_id,
            meta: None,
        })
    }

    /// Applies a client's tool policy to one session.
    ///
    /// A session that named no policy keeps the agent's own set. A policy the
    /// client sent narrows that set now, so a session without MCP servers still
    /// runs on what it asked for.
    ///
    /// # Errors
    ///
    /// [`INVALID_PARAMS`] for a tool id this build cannot parse, and the
    /// session-not-found error when the session went away.
    pub(super) fn prepare_session_tools(
        &self,
        id: &SessionId,
        meta: Option<&Meta>,
    ) -> Result<(), AcpError> {
        let Some(extra) = session_tool_policy(meta)? else {
            return Ok(());
        };
        let mut policy = self.runtime.tool_policy.clone();
        policy.deny.extend(extra.deny);
        policy.overridable.extend(extra.overridable);

        let (tools, _) =
            crate::tools::rebuild(&self.runtime.tools, Vec::new(), &policy).map_err(|err| {
                AcpError::new(
                    INTERNAL_ERROR,
                    format!("cannot assemble the session's tools: {err}"),
                )
            })?;
        if !self.runtime.sessions.set_prepared_tools(id, tools, policy) {
            return Err(session_not_found(id));
        }
        Ok(())
    }
}

/// Reads a client's tool policy from `_meta.srud`, when it sent one.
fn session_tool_policy(meta: Option<&Meta>) -> Result<Option<ToolPolicy>, AcpError> {
    let Some(policy) = meta
        .and_then(SrudMeta::from_meta)
        .and_then(|srud| srud.tool_policy)
    else {
        return Ok(None);
    };

    let policy = ToolPolicy {
        deny: tool_ids(policy.deny, "deny")?,
        overridable: tool_ids(policy.overridable, "overridable")?,
    };
    if policy.deny.is_empty() && policy.overridable.is_empty() {
        return Ok(None);
    }
    Ok(Some(policy))
}

/// Parses the ids in one policy list, naming the field a bad one came from.
fn tool_ids(values: Vec<String>, field: &str) -> Result<Vec<ToolId>, AcpError> {
    values
        .into_iter()
        .map(|text| {
            text.parse::<ToolId>()
                .map_err(|err| AcpError::new(INVALID_PARAMS, format!("{field}: {err}")))
        })
        .collect()
}

/// Derives a session title from the message that opened it.
///
/// The message is a whole paragraph, so it is flattened to one line and cut to
/// a length a sidebar row can show. Truncation is on a character boundary, not
/// a byte one, so multi-byte text cannot panic.
fn title_from_prompt(text: &str) -> String {
    const MAX_CHARS: usize = 60;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_CHARS {
        return flat;
    }
    let cut: String = flat.chars().take(MAX_CHARS).collect();
    // Drop a trailing partial word so the title does not end mid-word.
    match cut.rfind(' ') {
        Some(idx) if idx > MAX_CHARS / 2 => cut[..idx].to_string(),
        _ => cut,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::agent::support::*;
    use serde_json::json;
    use srud_core::client::ModelEvent;
    use srud_protocol::acp::methods::{
        SESSION_CANCEL, SESSION_CLOSE, SESSION_DELETE, SESSION_LIST, SESSION_LOAD, SESSION_NEW,
        SESSION_PROMPT, SRUD_SESSION_FORK, SRUD_SESSION_SET_TITLE,
    };
    use srud_protocol::acp::{Response, SessionId};
    use srud_protocol::error::{INVALID_PARAMS, INVALID_REQUEST, SESSION_BUSY, SESSION_NOT_FOUND};

    #[tokio::test]
    async fn a_session_tool_policy_narrows_its_tools() {
        let _home = home();
        let agent = crate::Agent::new(scripted(vec![]), crate::standard_tools());
        initialize(&agent).await;

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({
                        "cwd": "",
                        "mcpServers": [],
                        "_meta": {
                            "srud": {
                                "toolPolicy": { "deny": ["builtin/shell"] }
                            }
                        }
                    }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        let tools = agent
            .runtime
            .sessions
            .tools(&id)
            .expect("the session was prepared");
        assert!(tools.contains("read"));
        assert!(!tools.contains("shell"));
    }

    #[tokio::test]
    async fn session_new_returns_an_opaque_id() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let id = new_session(&agent).await;
        assert!(!id.0.is_empty());
        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        // Counted rather than asserted as the only one: the configuration
        // directory comes from a process-wide environment variable that tests
        // beside this one also set, so the listing may be reading their home.
        assert!(
            listed["sessions"]
                .as_array()
                .is_some_and(|all| !all.is_empty()),
            "the session it just made is listed"
        );
        // The session works in the workspace created for it, named by its id —
        // not in the directory the client sent.
        let mine = listed["sessions"]
            .as_array()
            .expect("a list")
            .iter()
            .find(|info| info["sessionId"] == json!(id.0.as_ref()))
            .expect("the session it just made is listed");
        let cwd = mine["cwd"]
            .as_str()
            .expect("the session reports a working directory");
        assert!(
            cwd.ends_with(id.0.as_ref()),
            "the workspace is named by the session id: {cwd}"
        );
        assert!(
            std::path::Path::new(cwd).is_dir(),
            "the workspace exists: {cwd}"
        );
    }

    #[tokio::test]
    async fn session_new_reports_the_directory_it_settled_on() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let reply = result_of(
            agent
                .handle(request(SESSION_NEW, json!({ "cwd": "", "mcpServers": [] })))
                .await,
        );
        let cwd = reply["_meta"]["srud"]["cwd"]
            .as_str()
            .expect("the agent reports the directory it settled on");
        assert!(
            cwd.ends_with(reply["sessionId"].as_str().expect("an id")),
            "the workspace is named by the session id: {cwd}"
        );
    }

    #[tokio::test]
    async fn list_filters_by_the_directory_the_client_names() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let id = new_session(&agent).await;
        let unfiltered = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        let cwd = unfiltered["sessions"]
            .as_array()
            .expect("a list")
            .iter()
            .find(|info| info["sessionId"] == json!(id.0.as_ref()))
            .and_then(|info| info["cwd"].as_str())
            .expect("the session reports a working directory")
            .to_owned();

        let filtered = result_of(
            agent
                .handle(request(SESSION_LIST, json!({ "cwd": cwd.clone() })))
                .await,
        );
        let wanted = json!(cwd);
        let sessions = filtered["sessions"].as_array().expect("a list");
        assert!(
            sessions.iter().all(|info| info["cwd"] == wanted),
            "only the sessions of the named directory are listed"
        );
        assert!(
            sessions
                .iter()
                .any(|info| info["sessionId"] == json!(id.0.as_ref())),
            "the session it just made is listed"
        );

        let error = error_of(
            agent
                .handle(request(SESSION_LIST, json!({ "cwd": "relative/dir" })))
                .await,
        );
        assert_eq!(i32::from(error.code), INVALID_PARAMS);
    }

    #[tokio::test]
    async fn list_rejects_a_cursor_it_never_issued() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let error = error_of(
            agent
                .handle(request(SESSION_LIST, json!({ "cursor": "page-2" })))
                .await,
        );
        assert_eq!(i32::from(error.code), INVALID_PARAMS);
    }

    #[tokio::test]
    async fn session_new_works_where_the_client_said_to() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let chosen = std::env::temp_dir().join(format!("srud-chosen-{}", std::process::id()));
        std::fs::create_dir_all(&chosen).expect("a directory to work in");

        let reply = agent
            .handle(request(
                SESSION_NEW,
                json!({ "cwd": chosen.to_str(), "mcpServers": [] }),
            ))
            .await;
        let Response::Result { result, .. } = reply.into_inner() else {
            panic!("session/new should succeed");
        };
        let id = SessionId::new(result["sessionId"].as_str().unwrap().to_string());

        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        assert_eq!(listed["sessions"][0]["cwd"], chosen.to_str().unwrap());

        // A directory the client named is the user's, so deleting the session
        // must leave it standing.
        result_of(
            agent
                .handle(request(
                    SESSION_DELETE,
                    json!({ "sessionId": id.0.as_ref() }),
                ))
                .await,
        );
        assert!(chosen.is_dir(), "{chosen:?} is not the agent's to delete");
    }

    #[tokio::test]
    async fn the_first_prompt_names_the_session_and_broadcasts_it() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let titles = prompt_titles(&agent, &session_id, "Why is the timestamp wrong?").await;
        assert_eq!(
            titles,
            vec![Some("Why is the timestamp wrong?".to_string())],
            "the first prompt names the session once"
        );

        // A later turn must not rename it.
        let later = prompt_titles(&agent, &session_id, "A completely different question").await;
        assert!(
            later.is_empty(),
            "a later prompt does not rename the session"
        );
    }

    #[tokio::test]
    async fn set_title_renames_and_broadcasts() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        let mut rx = agent.subscribe();
        let result = result_of(
            agent
                .handle(request(
                    SRUD_SESSION_SET_TITLE,
                    json!({ "sessionId": session_id.0.as_ref(), "title": "Chosen by hand" }),
                ))
                .await,
        );
        assert_eq!(result["title"], json!("Chosen by hand"));

        let notification = rx.try_recv().expect("the rename is broadcast");
        let value = serde_json::to_value(&notification).unwrap();
        assert_eq!(value["method"], json!("session/update"));
        assert_eq!(
            value["params"]["update"]["sessionUpdate"],
            json!("session_info_update")
        );
        assert_eq!(value["params"]["update"]["title"], json!("Chosen by hand"));

        // A rename outranks the derived name, so the next prompt leaves it alone.
        let titles = prompt_titles(&agent, &session_id, "another question").await;
        assert!(titles.is_empty());
    }

    #[tokio::test]
    async fn a_blank_rename_clears_the_title_and_reports_it() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        agent
            .handle(request(
                SRUD_SESSION_SET_TITLE,
                json!({ "sessionId": session_id.0.as_ref(), "title": "Named" }),
            ))
            .await;

        let mut rx = agent.subscribe();
        let result = result_of(
            agent
                .handle(request(
                    SRUD_SESSION_SET_TITLE,
                    json!({ "sessionId": session_id.0.as_ref(), "title": "  " }),
                ))
                .await,
        );
        assert!(
            result.get("title").is_none(),
            "a blank title is reported as the clear it was"
        );

        let notification = rx.try_recv().expect("the clear is broadcast");
        let value = serde_json::to_value(&notification).unwrap();
        assert_eq!(value["params"]["update"]["title"], json!(null));
    }

    #[tokio::test]
    async fn renaming_an_unknown_session_is_session_not_found() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let error = error_of(
            agent
                .handle(request(
                    SRUD_SESSION_SET_TITLE,
                    json!({ "sessionId": "missing", "title": "x" }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), SESSION_NOT_FOUND);
        assert_eq!(error.data, Some(json!({ "sessionId": "missing" })));
    }

    #[tokio::test]
    async fn list_reports_the_derived_title() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;
        prompt_titles(&agent, &session_id, "Name me").await;

        let result = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        let listed = result["sessions"]
            .as_array()
            .expect("sessions is an array")
            .iter()
            .find(|info| info["sessionId"] == json!(session_id.0.as_ref()))
            .expect("the prompted session is listed");
        assert_eq!(listed["title"], json!("Name me"));
    }

    #[tokio::test]
    async fn close_and_delete_deregister_the_session() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session_in(&agent, "").await;

        result_of(
            agent
                .handle(request(
                    SESSION_CLOSE,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );
        result_of(
            agent
                .handle(request(
                    SESSION_DELETE,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );

        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        assert!(
            listed["sessions"].as_array().is_some_and(|all| all
                .iter()
                .all(|info| info["sessionId"] != json!(session_id.0.as_ref()))),
            "the deleted session is gone from the listing"
        );
    }

    #[tokio::test]
    async fn deleting_an_unknown_session_succeeds_silently() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        result_of(
            agent
                .handle(request(SESSION_DELETE, json!({ "sessionId": "missing" })))
                .await,
        );
    }

    #[tokio::test]
    async fn deleting_a_session_twice_succeeds() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session_in(&agent, "").await;

        for _ in 0..2 {
            result_of(
                agent
                    .handle(request(
                        SESSION_DELETE,
                        json!({ "sessionId": session_id.0.as_ref() }),
                    ))
                    .await,
            );
        }
    }

    #[tokio::test]
    async fn closing_twice_returns_the_same_empty_result() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        for _ in 0..2 {
            let reply = agent
                .handle(request(
                    SESSION_CLOSE,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await;
            assert!(matches!(reply.inner(), Response::Result { .. }));
        }
    }

    #[tokio::test]
    async fn closing_a_deleted_session_returns_the_same_empty_result() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let session_id = new_session(&agent).await;

        result_of(
            agent
                .handle(request(
                    SESSION_DELETE,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );

        let reply = agent
            .handle(request(
                SESSION_CLOSE,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;
        assert!(matches!(reply.inner(), Response::Result { .. }));
    }

    #[tokio::test]
    async fn delete_refuses_a_session_with_a_turn_in_flight() {
        // ACP scopes `session/delete` to `session/list`: it removes a stored
        // conversation rather than stopping one. Refusing here keeps the turn
        // from writing into a log this call is about to unlink.
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-delete-busy"),
        );
        let agent = Arc::new(agent(model));
        initialize(&agent).await;
        let session_id = new_session_in(&agent, "").await;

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
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let error = error_of(
            agent
                .handle(request(
                    SESSION_DELETE,
                    json!({ "sessionId": session_id.0.as_ref() }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), SESSION_BUSY);

        // The refusal left the session where it was, turn included.
        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        assert!(
            listed["sessions"]
                .as_array()
                .expect("sessions is an array")
                .iter()
                .any(|info| info["sessionId"] == json!(session_id.0.as_ref())),
            "the session is still listed"
        );

        agent
            .handle(request(
                SESSION_CANCEL,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;
        let _ = prompt.await.expect("the prompt task finishes");
    }

    #[tokio::test]
    async fn close_stops_the_turn_before_it_deregisters() {
        // ACP says the agent must cancel the ongoing work and then free the
        // resources, so the turn has to be over when close answers — and it ends
        // because close stopped it, not because the test sent a cancel first.
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-close-running"),
        );
        let agent = Arc::new(agent(model));
        initialize(&agent).await;
        let session_id = new_session_in(&agent, "").await;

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
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let reply = agent
            .handle(request(
                SESSION_CLOSE,
                json!({ "sessionId": session_id.0.as_ref() }),
            ))
            .await;
        assert!(matches!(reply.inner(), Response::Result { .. }));
        assert!(
            prompt.is_finished(),
            "close answered only after the turn settled"
        );

        let result = result_of(prompt.await.expect("the prompt task finishes"));
        assert_eq!(result["stopReason"], json!("cancelled"));

        // Closed, not deleted: the log survives and the session is listed again.
        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        assert!(
            listed["sessions"]
                .as_array()
                .expect("sessions is an array")
                .iter()
                .any(|info| info["sessionId"] == json!(session_id.0.as_ref())),
            "closing keeps the session on disk"
        );
    }

    #[tokio::test]
    async fn fork_copies_the_conversation_and_names_the_fork() {
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-fork"),
        );
        let agent = agent(scripted(vec![ModelEvent::TextDelta {
            delta: "answer".into(),
        }]));
        initialize(&agent).await;
        let source = new_session_in(&agent, "").await;
        agent
            .handle(request(
                SRUD_SESSION_SET_TITLE,
                json!({ "sessionId": source.0.as_ref(), "title": "Chosen" }),
            ))
            .await;
        prompt_titles(&agent, &source, "question").await;

        let result = result_of(
            agent
                .handle(request(
                    SRUD_SESSION_FORK,
                    json!({ "sessionId": source.0.as_ref() }),
                ))
                .await,
        );
        let forked = result["sessionId"]
            .as_str()
            .expect("the fork reports its id")
            .to_owned();
        assert_ne!(
            forked,
            source.0.as_ref(),
            "the fork is a session of its own"
        );

        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        let title = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["sessionId"] == json!(forked))
            .map(|entry| entry["title"].as_str().unwrap_or_default().to_owned())
            .expect("the fork is listed");
        assert_eq!(title, "Fork of Chosen");

        // The fork stands where the source stood: its conversation replays.
        let mut rx = agent.subscribe();
        agent
            .handle(request(
                SESSION_LOAD,
                json!({ "sessionId": forked, "cwd": "", "mcpServers": [] }),
            ))
            .await;
        let replayed = conversation(&mut rx);
        assert!(
            replayed
                .iter()
                .any(|(kind, text)| kind == "user_message_chunk" && text == "question"),
            "the fork replays the source's conversation: {replayed:?}"
        );
    }

    #[tokio::test]
    async fn fork_honours_the_title_it_is_given() {
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-fork"),
        );
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let source = new_session_in(&agent, "").await;

        let result = result_of(
            agent
                .handle(request(
                    SRUD_SESSION_FORK,
                    json!({ "sessionId": source.0.as_ref(), "title": "Side branch" }),
                ))
                .await,
        );
        let forked = result["sessionId"].as_str().unwrap();
        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        let entry = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["sessionId"] == json!(forked))
            .expect("the fork is listed");
        assert_eq!(entry["title"], json!("Side branch"));
    }

    #[tokio::test]
    async fn forking_an_unknown_session_is_session_not_found() {
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-fork"),
        );
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let error = error_of(
            agent
                .handle(request(
                    SRUD_SESSION_FORK,
                    json!({ "sessionId": "missing" }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), SESSION_NOT_FOUND);
        assert_eq!(error.data, Some(json!({ "sessionId": "missing" })));
    }

    #[tokio::test]
    async fn fork_refuses_a_session_with_a_turn_in_flight() {
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-fork"),
        );
        let model = stalling(vec![ModelEvent::TextDelta {
            delta: "partial".into(),
        }]);
        let agent = Arc::new(agent(model));
        initialize(&agent).await;
        let source = new_session_in(&agent, "").await;

        let prompt_agent = Arc::clone(&agent);
        let prompt_session = source.clone();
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
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let error = error_of(
            agent
                .handle(request(
                    SRUD_SESSION_FORK,
                    json!({ "sessionId": source.0.as_ref() }),
                ))
                .await,
        );
        assert_eq!(i32::from(error.code), INVALID_REQUEST);

        agent
            .handle(request(
                SESSION_CANCEL,
                json!({ "sessionId": source.0.as_ref() }),
            ))
            .await;
        prompt.await.unwrap();
    }
}
