//! The ACP agent: JSON-RPC dispatch over the core runtime.
//!
//! [`Agent`] is the whole protocol surface. A host feeds it `rpc_request`
//! envelopes through [`Agent::handle`] and gets the JSON-RPC reply back, and
//! subscribes with [`Agent::subscribe`] for the `session/update` stream. It
//! owns no socket and no connection state beyond the `initialize` gate.
//!
//! Method coverage:
//!
//! | Method            | Behaviour                                            |
//! |-------------------|------------------------------------------------------|
//! | `initialize`      | version + capability negotiation (must come first)   |
//! | `session/new`     | register an in-memory session                        |
//! | `session/load`    | rebuild a session from its log and replay it         |
//! | `session/resume`  | rebuild a session from its log, without replaying    |
//! | `session/prompt`  | run one turn; the reply is the turn's end            |
//! | `session/cancel`  | interrupt the active turn                            |
//! | `session/list`    | snapshot live sessions                               |
//! | `session/close`   | interrupt + deregister                               |
//! | `session/delete`  | deregister                                           |
//! | `session/set_config_option` | choose the model a session runs on          |
//! | `_srud/unstable/session/config_options` | read a session's selectors     |
//! | `session/set_mode` | choose the session's sandbox mode                   |
//! | `_srud/unstable/session/set_title` | rename a session               |
//! | `_srud/unstable/session/fork` | branch a session at its current point   |
//! | `_srud/unstable/session/steer` | inject input into an in-flight turn    |
//! | `_srud/unstable/session/regenerate` | rerun the latest finished turn     |
//! | `_srud/unstable/job/kill` | ask a background job to stop                 |
//! | `_srud/unstable/skills/list` | list skills visible from a cwd          |
//! | `_srud/unstable/skills/read` | read one skill's metadata and body       |
//! | `_srud/unstable/provider/list` | list providers, with keys masked      |
//! | `_srud/unstable/provider/set` | add or replace a provider             |
//! | `_srud/unstable/provider/delete` | remove a provider                   |
//! | `_srud/unstable/provider/set_default` | choose new sessions' model     |
//! | `_srud/unstable/mcp/list` | list the configured MCP servers            |
//! | `_srud/unstable/mcp/set` | add or replace an MCP server                |
//! | `_srud/unstable/mcp/delete` | remove an MCP server                     |
//! | `_srud/unstable/mcp/import` | add or replace several at once           |
//! | `_srud/unstable/mcp/tools` | list what one server declares             |
//!
//! `session/cancel` is a JSON-RPC notification in ACP. It is accepted through
//! [`Agent::handle_notification`]; the request form is also accepted for
//! callers that send it as a request.
//!
//! Everything else — `authenticate` and the remaining `_srud/unstable/*`
//! extensions — answers `METHOD_NOT_FOUND`, matching what the advertised
//! capabilities promise.
//!
//! # Where a model client comes from
//!
//! A session names the model it runs on as a `providerId/modelId` reference, and
//! the agent resolves it per turn rather than holding one client for its whole
//! life. The reference travels to a client over ACP's own `configOptions`, so a
//! third-party client renders the same selector this one does; the credentials
//! behind it never leave this machine.
//!
//! An agent without a [`ProviderStore`] is one whose client was fixed at
//! construction: [`Agent::new`] takes one, which is what a test and an
//! environment-configured host both want. [`Agent::with_providers`] adds the
//! resolvable path on top.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use srud_core::client::ModelClient;
use srud_core::session::Session;
use srud_core::tools::{ToolPolicy, ToolRegistry};
use srud_protocol::acp::methods::{INITIALIZE, SESSION_CANCEL};
use srud_protocol::acp::{
    AcpError, Implementation, InitializeRequest, InitializeResponse, JsonRpcMessage,
    MaybeUndefined, Notification, ProtocolVersion, Request, RequestId, Response, SessionId,
    SessionInfoUpdate, SessionNotification, SessionUpdate, CLIENT_METHOD_NAMES,
};
use srud_protocol::error::{INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, SESSION_NOT_FOUND};

use crate::mcp_config::McpStore;
use crate::providers::{ModelFactory, ProviderStore};
mod compact;
mod jobs;
mod mcp;
mod mcp_admin;
mod methods;
mod mode;
mod model;
mod permission;
mod provider;
mod restore;
mod runtime;
mod session;
mod skills;
#[cfg(test)]
mod support;
mod turn;
mod wake;

use runtime::Runtime;

pub use methods::{MethodFuture, MethodHandler, MethodTable};

/// The JSON-RPC reply to one `rpc_request` envelope.
pub type RpcReply = JsonRpcMessage<Response<Value>>;

/// The agent-side success reply the host resolves its promise with.
#[must_use]
pub fn reply_ok(id: RequestId, result: Value) -> RpcReply {
    JsonRpcMessage::wrap(Response::new(id, Ok(result)))
}

/// The agent-side error reply.
#[must_use]
pub fn reply_err(id: RequestId, error: AcpError) -> RpcReply {
    JsonRpcMessage::wrap(Response::new(id, Err(error)))
}

/// The provider configuration an agent resolves a session's model against.
///
/// The two halves belong together: the store says which providers exist and what
/// they offer, and the factory builds a client for one of them. Neither is much
/// use alone, and an agent has both or neither.
#[derive(Clone)]
pub struct ModelProviders {
    /// The configured providers, and the credentials behind them.
    pub store: Arc<ProviderStore>,
    /// Builds a model client for a provider the store names.
    pub factory: Arc<dyn ModelFactory>,
}

impl ModelProviders {
    /// Pairs a provider store with the factory that builds its clients.
    #[must_use]
    pub fn new(store: Arc<ProviderStore>, factory: Arc<dyn ModelFactory>) -> Self {
        Self { store, factory }
    }
}

/// An ACP v1 agent backed by the core runtime.
pub struct Agent {
    /// Everything a turn needs that is not protocol state.
    pub(super) runtime: Runtime,
    initialized: AtomicBool,
    methods: MethodTable,
}

impl Agent {
    /// Creates an agent over a model client and a tool registry.
    ///
    /// Every session runs on the given client: there is nothing to choose
    /// between, so `session/new` advertises no model selector and
    /// `session/set_config_option` answers `METHOD_NOT_FOUND`.
    #[must_use]
    pub fn new(model: Arc<dyn ModelClient>, tools: Arc<ToolRegistry>) -> Self {
        Self::with_method_table(Some(model), tools, None, MethodTable::builtin())
    }

    /// Creates an agent that resolves each session's model from a provider file.
    ///
    /// `model` is the fallback for a session that names no model — one created
    /// before any provider was configured, or restored from a log written then.
    /// `None` says the host has nothing to fall back to, which a host with
    /// providers genuinely can: a session that has no model to run on is told to
    /// choose one, rather than run on a model nobody picked.
    #[must_use]
    pub fn with_providers(
        model: Option<Arc<dyn ModelClient>>,
        tools: Arc<ToolRegistry>,
        providers: ModelProviders,
    ) -> Self {
        Self::with_method_table(model, tools, Some(providers), MethodTable::builtin())
    }

    /// Applies the policy to the agent's tool set and to every session it opens.
    ///
    /// The default keeps every tool and lets a builtin hold its name against a
    /// plugin or an MCP server.
    #[must_use]
    pub fn with_tool_policy(mut self, policy: ToolPolicy) -> Self {
        let (tools, _) = crate::tools::rebuild(&self.runtime.tools, Vec::new(), &policy)
            .expect("the agent's tool set has unique names");
        self.runtime.tools = tools;
        self.runtime.tool_policy = policy;
        self
    }

    /// Creates an agent whose method table the caller supplies, so a host can
    /// answer methods this build does not implement.
    #[must_use]
    pub fn with_method_table(
        model: Option<Arc<dyn ModelClient>>,
        tools: Arc<ToolRegistry>,
        providers: Option<ModelProviders>,
        methods: MethodTable,
    ) -> Self {
        Self {
            runtime: Runtime::new(model, tools, providers),
            initialized: AtomicBool::new(false),
            methods,
        }
    }

    /// Sets how many read-only tool calls one step may run at the same time.
    #[must_use]
    pub fn with_max_parallel_tool_calls(self, value: usize) -> Self {
        self.runtime.set_max_parallel_tool_calls(value);
        self
    }

    /// Changes the parallel tool call limit for later steps.
    pub fn set_max_parallel_tool_calls(&self, value: usize) {
        self.runtime.set_max_parallel_tool_calls(value);
    }

    /// Gives the agent the MCP server file its `_srud/unstable/mcp/*` methods
    /// read and write.
    ///
    /// An agent without one answers those methods with `METHOD_NOT_FOUND`, which
    /// is what a host that keeps no such file should say.
    #[must_use]
    pub fn with_mcp_store(mut self, store: Arc<McpStore>) -> Self {
        self.runtime.mcp.store = Some(store);
        self
    }

    /// Subscribes to the outgoing `session/update` notifications.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Notification<SessionNotification>> {
        self.runtime.hub.subscribe()
    }

    /// Subscribes to the requests the agent sends to the client.
    ///
    /// These are reverse JSON-RPC requests — `session/request_permission` —
    /// each with an id the client answers through [`Agent::handle_response`].
    #[must_use]
    pub fn subscribe_requests(
        &self,
    ) -> tokio::sync::broadcast::Receiver<srud_protocol::acp::Request<Value>> {
        self.runtime.hub.subscribe_requests()
    }

    /// Subscribes to SrudAgent's own notifications.
    ///
    /// These are not `session/update` items: currently the MCP connection state
    /// of a session.
    #[must_use]
    pub fn subscribe_status(
        &self,
    ) -> tokio::sync::broadcast::Receiver<Notification<serde_json::Value>> {
        self.runtime.hub.subscribe_status()
    }

    /// Stops accepting new prompts and steers, and waits for every in-flight
    /// turn to settle.
    ///
    /// Active turns are interrupted and re-interrupted while the drain waits,
    /// because a prompt that had already passed its entry check may claim its
    /// turn after the first signal.
    ///
    /// Returns whether every in-flight prompt finished before `timeout`.
    /// A turn that did not settle is left open in the log, exactly as after a
    /// process crash; the next load or resume closes it with a synthetic
    /// interruption.
    pub async fn shutdown(&self, timeout: Duration) -> bool {
        self.runtime.shutting_down.store(true, Ordering::Release);

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            self.runtime.sessions.interrupt_all();
            // Repeated because a turn that had already claimed its session can
            // still start a job after the first pass.
            self.runtime.sessions.cancel_jobs();

            // Every turn holds a read guard for its whole run — a prompt, or a
            // wake the job watcher started — so a write that becomes available
            // means none is left. Probing rather than awaiting the lock keeps
            // the loop free to re-signal a turn that claims the session late.
            if self.runtime.prompt_gate.try_write().is_ok()
                && self.runtime.sessions.running_jobs() == 0
            {
                return true;
            }

            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Handles one JSON-RPC request and produces its reply.
    ///
    /// `session/prompt` resolves only when the turn ends — that is the
    /// protocol's completion signal. All other methods reply immediately.
    pub async fn handle(&self, request: JsonRpcMessage<Request<Value>>) -> RpcReply {
        let request = request.into_inner();
        let id = request.id;
        let params = request.params.unwrap_or(Value::Null);
        let method = request.method.as_ref();

        // `initialize` is the mandatory first request; everything else is
        // refused until the negotiation has happened.
        if method != INITIALIZE && !self.initialized.load(Ordering::Acquire) {
            return reply_err(
                id,
                AcpError::new(
                    INVALID_REQUEST,
                    "initialize must be the first request on the connection",
                ),
            );
        }

        let outcome = match self.methods.get(method) {
            Some(handler) => (*handler)(self, params).await,
            // Known-but-unimplemented methods get the same treatment as
            // unknown ones: the capabilities never advertised them.
            None => Err(AcpError::new(
                METHOD_NOT_FOUND,
                format!("method `{method}` is not supported"),
            )),
        };

        match outcome {
            Ok(result) => reply_ok(id, result),
            Err(error) => reply_err(id, error),
        }
    }

    /// Handles one JSON-RPC notification from the client.
    ///
    /// Notifications never produce a reply, so an unknown method or params that
    /// cannot be parsed are ignored rather than reported.
    /// Handles the client's answer to a request the agent sent.
    ///
    /// An answer to a request nothing is waiting on is ignored: the turn may
    /// have been stopped, or the reply may be a duplicate.
    pub fn handle_response(&self, response: srud_protocol::transport::tauri::RpcRespond) {
        self.runtime.permissions.answer(response);
    }

    pub async fn handle_notification(&self, notification: JsonRpcMessage<Notification<Value>>) {
        if !self.initialized.load(Ordering::Acquire) {
            return;
        }
        let notification = notification.into_inner();
        if notification.method.as_ref() == SESSION_CANCEL {
            let params = notification.params.unwrap_or(Value::Null);
            let _ = self.handle_cancel(params);
        }
    }

    fn handle_initialize(&self, params: Value) -> Result<InitializeResponse, AcpError> {
        // ACP negotiates the protocol version rather than refusing it: when a
        // client asks for a version this build does not speak, the agent still
        // answers with the latest one it supports and leaves the decision to
        // continue to the client. Parsing is kept only to reject malformed
        // params.
        parse_params::<InitializeRequest>(params)?;
        // A new connection has no knowledge of questions the previous one left
        // open; they are dropped so their turns stop waiting for an answer.
        self.runtime.permissions.clear_pending();
        self.initialized.store(true, Ordering::Release);
        Ok(InitializeResponse::new(ProtocolVersion::LATEST)
            .agent_capabilities(srud_protocol::acp::capabilities::agent_capabilities())
            .agent_info(Implementation::new("srud-agent", env!("CARGO_PKG_VERSION")))
            .auth_methods(vec![]))
    }

    /// Publishes a title change on the `session/update` stream.
    ///
    /// ACP routes this through the standard progress channel as a
    /// `SessionInfoUpdate` variant rather than a method of its own, so a client
    /// already following `session/update` sees renames for free.
    fn broadcast_title(&self, session_id: &SessionId, title: Option<String>) {
        // The builder takes `IntoMaybeUndefined`, so a `String` becomes a set
        // title and `MaybeUndefined::Null` clears it — how ACP spells "no title".
        let title: MaybeUndefined<String> = match title {
            Some(title) => MaybeUndefined::Value(title),
            None => MaybeUndefined::Null,
        };
        let update = SessionInfoUpdate::new().title(title);
        self.runtime.hub.send(Notification {
            method: CLIENT_METHOD_NAMES.session_update.into(),
            params: Some(SessionNotification::new(
                session_id.clone(),
                SessionUpdate::SessionInfoUpdate(update),
            )),
        });
    }

    fn require_session(&self, id: &SessionId) -> Result<Arc<Session>, AcpError> {
        self.runtime
            .sessions
            .get(id)
            .ok_or_else(|| session_not_found(id))
    }
}

fn session_not_found(id: &SessionId) -> AcpError {
    AcpError::new(
        SESSION_NOT_FOUND,
        format!("no session with ID `{}`", id.0.as_ref()),
    )
    .data(serde_json::json!({ "sessionId": id.0.as_ref() }))
}

/// Deserialises method params, reporting invalid payloads as
/// `INVALID_PARAMS` with the serde message attached.
fn parse_params<T>(params: Value) -> Result<T, AcpError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(params)
        .map_err(|err| AcpError::new(INVALID_PARAMS, format!("invalid method params: {err}")))
}

fn serialize<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value)
        .unwrap_or_else(|err| Value::String(format!("response serialization failed: {err}")))
}

#[cfg(test)]
mod tests {
    use super::support::*;
    use crate::agent::*;

    use serde_json::json;
    use srud_protocol::acp::methods::{INITIALIZE, SESSION_NEW};
    use srud_protocol::acp::{AcpError, RequestId};
    use srud_protocol::error::{INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND};

    #[test]
    fn the_parallel_tool_call_limit_is_clamped_to_its_range() {
        let agent =
            Agent::new(scripted(vec![]), crate::standard_tools()).with_max_parallel_tool_calls(999);
        assert_eq!(
            agent.runtime.max_parallel_tool_calls(),
            srud_core::MAX_PARALLEL_TOOL_CALLS,
            "a limit above the top is capped"
        );

        agent.set_max_parallel_tool_calls(0);
        assert_eq!(
            agent.runtime.max_parallel_tool_calls(),
            1,
            "a zero limit still runs one call at a time"
        );

        agent.set_max_parallel_tool_calls(12);
        assert_eq!(agent.runtime.max_parallel_tool_calls(), 12);
    }

    #[test]
    fn a_tool_policy_filters_the_agent_set() {
        use srud_core::tools::{ToolId, ToolSource};

        let policy = srud_core::tools::ToolPolicy {
            deny: vec![ToolId {
                source: ToolSource::Builtin,
                local: "shell".into(),
            }],
            ..srud_core::tools::ToolPolicy::default()
        };
        let agent = Agent::new(scripted(vec![]), crate::standard_tools()).with_tool_policy(policy);

        assert!(agent.runtime.tools.contains("read"));
        assert!(!agent.runtime.tools.contains("shell"));
    }

    #[tokio::test]
    async fn requests_before_initialize_are_refused() {
        let agent = agent(scripted(vec![]));
        let error = error_of(
            agent
                .handle(request(SESSION_NEW, json!({ "cwd": "/" })))
                .await,
        );
        assert_eq!(i32::from(error.code), INVALID_REQUEST);
    }

    #[tokio::test]
    async fn initialize_negotiates_v1_and_capabilities() {
        let agent = agent(scripted(vec![]));
        let result = result_of(
            agent
                .handle(request(
                    INITIALIZE,
                    json!({ "protocolVersion": 1, "clientCapabilities": {} }),
                ))
                .await,
        );
        assert_eq!(result["protocolVersion"], json!(1));
        assert_eq!(result["agentCapabilities"]["loadSession"], json!(true));
        assert!(result["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
        assert!(result["agentCapabilities"]["sessionCapabilities"]["resume"].is_object());
        // stdio is never declared, HTTP is, and what is not served is stated as
        // false instead of omitted.
        assert_eq!(
            result["agentCapabilities"]["mcpCapabilities"]["http"],
            json!(true)
        );
        assert_eq!(
            result["agentCapabilities"]["mcpCapabilities"]["sse"],
            json!(false)
        );
        assert!(result.get("authMethods").is_some());
    }

    #[tokio::test]
    async fn unsupported_protocol_version_negotiates_to_the_latest_supported() {
        let agent = agent(scripted(vec![]));
        let result = result_of(
            agent
                .handle(request(
                    INITIALIZE,
                    json!({ "protocolVersion": 99, "clientCapabilities": {} }),
                ))
                .await,
        );
        assert_eq!(result["protocolVersion"], json!(1));

        // Negotiation still initialises the connection, so the next request is
        // not refused as "initialize must be first".
        result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "/", "mcpServers": [] }),
                ))
                .await,
        );
    }

    #[tokio::test]
    async fn unknown_and_unimplemented_methods_are_not_found() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        for method in UNIMPLEMENTED_METHODS {
            let error = error_of(agent.handle(request(method, json!({}))).await);
            assert_eq!(i32::from(error.code), METHOD_NOT_FOUND, "for {method}");
        }
        let error = error_of(agent.handle(request("bogus/method", json!({}))).await);
        assert_eq!(i32::from(error.code), METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn malformed_params_are_invalid_params() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let error = error_of(
            agent
                .handle(request(SESSION_NEW, json!({ "notCwd": 1 })))
                .await,
        );
        assert_eq!(i32::from(error.code), INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_method_table_can_add_a_method() {
        fn custom<'a>(_agent: &'a Agent, _params: Value) -> MethodFuture<'a> {
            Box::pin(async { Ok(json!({ "custom": true })) })
        }

        let mut methods = MethodTable::builtin();
        methods.insert("example/custom", custom);
        let agent = Agent::with_method_table(
            Some(scripted(vec![])),
            Arc::new(ToolRegistry::new()),
            None,
            methods,
        );
        initialize(&agent).await;

        let result = result_of(agent.handle(request("example/custom", json!({}))).await);
        assert_eq!(result, json!({ "custom": true }));

        let error = error_of(agent.handle(request("example/missing", json!({}))).await);
        assert_eq!(i32::from(error.code), METHOD_NOT_FOUND);
    }

    #[test]
    fn reply_helpers_produce_well_formed_envelopes() {
        let ok = reply_ok(RequestId::Number(3), json!({ "a": 1 }));
        let value = serde_json::to_value(&ok).unwrap();
        assert_eq!(value["jsonrpc"], json!("2.0"));
        assert_eq!(value["id"], json!(3));
        assert_eq!(value["result"]["a"], json!(1));

        let err = reply_err(
            RequestId::Str("x".into()),
            AcpError::new(INTERNAL_ERROR, "boom"),
        );
        let value = serde_json::to_value(&err).unwrap();
        assert_eq!(value["error"]["code"], json!(INTERNAL_ERROR));
    }
}
