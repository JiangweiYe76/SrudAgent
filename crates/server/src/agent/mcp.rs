//! Attaching the MCP servers a client names to the session that named them.
//!
//! `session/new`, `session/load` and `session/resume` all carry `mcpServers`.
//! A session answers as soon as it is registered; the servers connect in the
//! background, and the tools they declare are attached when they are ready.
//! The first turn's model request waits for them for a bounded time, so a slow
//! server cannot hold the conversation.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::{stream, StreamExt};
use srud_core::prompt;
use srud_core::tools::{RegisteredTool, Risk, ToolPolicy, ToolRegistry, ToolSource};
use srud_mcp::{connect_server, ConnectedTool, HttpEndpoint, ServerCommand, Transport};
use srud_protocol::acp::methods::SRUD_SESSION_MCP_STATUS;
use srud_protocol::acp::{AcpError, McpServer, SessionId};
use srud_protocol::error::INVALID_PARAMS;
use srud_protocol::srud::methods::{McpConnectionState, McpServerStatus, SessionMcpStatus};

use super::session_not_found;
use crate::events::EventHub;
use crate::sessions::{McpInstructions, McpPhase, McpSession, SessionManager};

/// How long one server gets to start before it is reported as failed.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// How many servers are connected at once.
///
/// Each attempt owns a child process or a remote endpoint, so this bounds the
/// processes started together rather than the work left to do.
const MAX_CONCURRENT_CONNECTS: usize = 4;

/// How long the first turn's model request waits for servers that are still
/// connecting.
///
/// The session itself never waits: the turn opens and announces its input at
/// once, and this is the point where the model's tool list would otherwise
/// silently lack what the user configured.
const STARTUP_WAIT: Duration = Duration::from_secs(5);

/// The MCP servers a session attaches, and the lifecycle around them.
///
/// Holds the configured server file and the session registry the connections
/// are recorded in. Tool and policy inputs stay with the caller, so this type
/// owns only what is specific to MCP.
#[derive(Clone)]
pub(crate) struct McpService {
    pub(super) store: Option<Arc<crate::mcp_config::McpStore>>,
    sessions: Arc<SessionManager>,
    hub: EventHub,
}

impl McpService {
    /// Builds the service over the session registry it records into.
    #[must_use]
    pub(super) fn new(
        store: Option<Arc<crate::mcp_config::McpStore>>,
        sessions: Arc<SessionManager>,
        hub: EventHub,
    ) -> Self {
        Self {
            store,
            sessions,
            hub,
        }
    }

    /// Starts connecting the servers this session was asked to run with.
    ///
    /// The transports are resolved here, so a transport this build does not
    /// support is still a bad request. The connections themselves run after
    /// the session answers; the tools they declare are attached when ready.
    ///
    /// # Errors
    ///
    /// [`INVALID_PARAMS`] for a transport this agent does not declare — the
    /// capabilities never offered it, so the client is out of contract rather
    /// than unlucky — and the session-not-found error when it went away.
    pub(super) fn start(
        &self,
        id: &SessionId,
        cwd: &Path,
        servers: &[McpServer],
        base: Arc<ToolRegistry>,
        fallback_policy: &ToolPolicy,
    ) -> Result<(), AcpError> {
        if servers.is_empty() {
            return Ok(());
        }
        let transports = servers
            .iter()
            .map(|server| transport_for(server, cwd))
            .collect::<Result<Vec<_>, _>>()?;
        if !self.sessions.set_mcp_connecting(id) {
            return Err(session_not_found(id));
        }
        let states: Vec<McpServerStatus> = transports
            .iter()
            .map(|(name, _)| McpServerStatus {
                name: name.clone(),
                state: McpConnectionState::Connecting,
                error: None,
            })
            .collect();
        publish_mcp_status(&self.sessions, &self.hub, id, &states);

        let sessions = Arc::clone(&self.sessions);
        let hub = self.hub.clone();
        let task_id = id.clone();
        let policy = self
            .sessions
            .tool_policy(id)
            .unwrap_or_else(|| fallback_policy.clone());
        let task = tokio::spawn(async move {
            connect_all(sessions, base, policy, hub, task_id, transports, states).await;
        });
        self.sessions.set_mcp_task(id, task.abort_handle());
        Ok(())
    }

    /// Attaches servers unless a live session already has them.
    ///
    /// A session that is still open keeps the connections it has: the list it
    /// names again is the one it was opened with. A session whose servers
    /// failed is retried.
    pub(super) fn attach_if_needed(
        &self,
        id: &SessionId,
        cwd: &Path,
        servers: &[McpServer],
        base: Arc<ToolRegistry>,
        fallback_policy: &ToolPolicy,
    ) -> Result<(), AcpError> {
        match self.sessions.mcp_phase(id) {
            Some(McpPhase::Connecting | McpPhase::Ready) => {
                // A session opened again is told the state it already had; a
                // client that reloaded did not hear the earlier notifications.
                self.republish_status(id);
                Ok(())
            }
            _ => self.start(id, cwd, servers, base, fallback_policy),
        }
    }

    /// Re-sends the last MCP status of a session, when it has one.
    fn republish_status(&self, id: &SessionId) {
        let Some(status) = self.sessions.mcp_status(id) else {
            return;
        };
        self.hub.send_status(
            SRUD_SESSION_MCP_STATUS,
            serde_json::to_value(status).unwrap_or(serde_json::Value::Null),
        );
    }

    /// Waits for a session's servers before the turn that opened the session
    /// builds its model request.
    ///
    /// Bounded: a server that does not answer in time does not hold the
    /// conversation, and its tools are simply absent from this turn.
    pub(super) async fn await_startup(&self, id: &SessionId) {
        if !self.sessions.take_mcp_wait(id) {
            return;
        }
        let _ = self.sessions.wait_for_mcp(id, STARTUP_WAIT).await;
    }

    /// The tools a session runs with.
    ///
    /// The set its MCP servers contributed, or the agent's own when it attached
    /// none. Resolved per call so a turn that outlives a `session/load` keeps
    /// running on the set it started with.
    pub(super) fn tools(&self, id: &SessionId, fallback: &Arc<ToolRegistry>) -> Arc<ToolRegistry> {
        self.sessions
            .tools(id)
            .unwrap_or_else(|| Arc::clone(fallback))
    }

    /// The instruction blocks a session's MCP servers contribute.
    pub(super) fn sections(&self, id: &SessionId) -> Vec<prompt::Section> {
        let Some(mcp) = self.sessions.mcp(id) else {
            return Vec::new();
        };
        let body = mcp
            .instructions
            .iter()
            .filter(|server| !server.text.trim().is_empty())
            .map(|server| format!("## {}\n\n{}", server.server, server.text.trim()))
            .collect::<Vec<_>>()
            .join("\n\n");
        if body.is_empty() {
            return Vec::new();
        }
        vec![prompt::Section::new("MCP servers", body)]
    }
}

/// What one server contributed, or why it contributed nothing.
enum Settled {
    Connected {
        tools: Vec<ConnectedTool>,
        instructions: Option<String>,
    },
    Failed(String),
}

/// Connects one session's servers and attaches what they contribute.
///
/// Servers are connected concurrently, so a slow one does not push the others
/// behind it. A server that does not answer is left out; the others still
/// attach.
async fn connect_all(
    sessions: Arc<SessionManager>,
    base: Arc<ToolRegistry>,
    policy: ToolPolicy,
    hub: EventHub,
    id: SessionId,
    servers: Vec<(String, Transport)>,
    mut states: Vec<McpServerStatus>,
) {
    let names: Vec<String> = states.iter().map(|state| state.name.clone()).collect();
    let mut settled: Vec<Option<Settled>> = names.iter().map(|_| None).collect();

    let mut pending = stream::iter(servers.into_iter().enumerate().map(
        |(index, (name, transport))| async move {
            let result =
                tokio::time::timeout(START_TIMEOUT, connect_server(&name, transport)).await;
            (index, result)
        },
    ))
    .buffer_unordered(MAX_CONCURRENT_CONNECTS);

    while let Some((index, result)) = pending.next().await {
        match result {
            Ok(Ok(server)) => {
                states[index].state = McpConnectionState::Ready;
                settled[index] = Some(Settled::Connected {
                    tools: server.tools,
                    instructions: server.instructions,
                });
            }
            Ok(Err(err)) => {
                let error = err.to_string();
                states[index].state = McpConnectionState::Failed;
                states[index].error = Some(error.clone());
                settled[index] = Some(Settled::Failed(error));
            }
            Err(_) => {
                let error = format!("no answer in {}s", START_TIMEOUT.as_secs());
                states[index].state = McpConnectionState::Failed;
                states[index].error = Some(error.clone());
                settled[index] = Some(Settled::Failed(error));
            }
        }
        publish_mcp_status(&sessions, &hub, &id, &states);
    }

    let mut tools = Vec::new();
    let mut instructions = Vec::new();
    let mut failures = Vec::new();
    let mut connected = 0;
    for (index, outcome) in settled.into_iter().enumerate() {
        match outcome {
            Some(Settled::Connected {
                tools: server_tools,
                instructions: text,
            }) => {
                connected += 1;
                let name = names[index].clone();
                tools.extend(server_tools.into_iter().map(|tool| {
                    let risk = if tool.read_only {
                        Risk::ReadOnly
                    } else {
                        Risk::Unknown
                    };
                    RegisteredTool::new(ToolSource::Mcp(name.clone()), tool.local, risk, tool.tool)
                }));
                if let Some(text) = text {
                    instructions.push(McpInstructions {
                        server: names[index].clone(),
                        text,
                    });
                }
            }
            Some(Settled::Failed(error)) => {
                failures.push(format!("{}: {error}", names[index]));
            }
            // Every future yields an outcome; a missing one would be a bug in
            // the fan-out rather than a server state.
            None => {}
        }
    }

    if connected == 0 {
        sessions.set_mcp_failed(&id, failures.join("; "));
        return;
    }
    match crate::tools::rebuild(&base, tools, &policy) {
        Ok((registry, diagnostics)) => {
            sessions.set_mcp(
                &id,
                Arc::new(McpSession {
                    tools: registry,
                    instructions,
                    failures,
                    diagnostics,
                }),
            );
        }
        Err(duplicate) => {
            let reason = format!("two MCP servers declare the same tool: {duplicate}");
            for state in &mut states {
                if state.state == McpConnectionState::Ready {
                    state.state = McpConnectionState::Failed;
                    state.error = Some(reason.clone());
                }
            }
            publish_mcp_status(&sessions, &hub, &id, &states);
            sessions.set_mcp_failed(&id, reason);
        }
    }
}

/// Records and broadcasts how far one session's servers have got.
///
/// The aggregate fails only when no server could be reached: a partial success
/// still attaches tools, and the per-server entries say which ones are absent.
fn publish_mcp_status(
    sessions: &SessionManager,
    hub: &EventHub,
    id: &SessionId,
    servers: &[McpServerStatus],
) {
    let state = if servers
        .iter()
        .any(|server| server.state == McpConnectionState::Connecting)
    {
        McpConnectionState::Connecting
    } else if servers
        .iter()
        .all(|server| server.state == McpConnectionState::Failed)
    {
        McpConnectionState::Failed
    } else {
        McpConnectionState::Ready
    };
    let status = SessionMcpStatus {
        session_id: id.clone(),
        state,
        servers: servers.to_vec(),
    };
    sessions.set_mcp_status(id, status.clone());
    hub.send_status(
        SRUD_SESSION_MCP_STATUS,
        serde_json::to_value(status).unwrap_or(serde_json::Value::Null),
    );
}

/// A server's name beside the way to reach it.
///
/// The two travel together because a failure has to name the server it came
/// from, and the name is only reachable by matching the variant that also
/// yields the transport.
fn transport_for(server: &McpServer, cwd: &Path) -> Result<(String, Transport), AcpError> {
    match server {
        McpServer::Stdio(stdio) => {
            let mut command = ServerCommand::new(stdio.command.to_string_lossy().into_owned());
            for arg in &stdio.args {
                command = command.arg(arg);
            }
            for env in &stdio.env {
                command = command.env(&env.name, &env.value);
            }
            // A session works in its own directory, so a server that resolves
            // relative paths starts where the conversation does rather than in
            // whatever directory the app was launched from.
            Ok((stdio.name.clone(), command.cwd(cwd).into()))
        }
        McpServer::Http(http) => {
            let mut endpoint = HttpEndpoint::new(&http.url);
            for header in &http.headers {
                endpoint = endpoint.header(&header.name, &header.value);
            }
            Ok((http.name.clone(), endpoint.into()))
        }
        // `McpServer` is non-exhaustive, and SSE and ACP are the two transports
        // this agent leaves undeclared.
        _ => Err(AcpError::new(
            INVALID_PARAMS,
            "this agent serves stdio and HTTP MCP servers: its capabilities declare no SSE or ACP transport",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::support::*;
    use crate::sessions::McpPhase;
    use futures::stream;
    use serde_json::{json, Value};
    use srud_core::client::{ModelClient, ModelError, ModelEvent, ModelRequest, ModelStream};
    use srud_core::types::ResponseItem;
    use srud_protocol::acp::methods::{
        SESSION_CANCEL, SESSION_CLOSE, SESSION_LIST, SESSION_LOAD, SESSION_NEW, SESSION_PROMPT,
    };
    use tokio_util::sync::CancellationToken;

    /// A client that answers one round at a time, so a turn can call a tool and
    /// then close.
    struct Rounds {
        rounds: std::sync::Mutex<Vec<Vec<ModelEvent>>>,
    }

    #[async_trait::async_trait]
    impl ModelClient for Rounds {
        async fn stream(
            &self,
            _request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            let mut rounds = self.rounds.lock().expect("rounds lock");
            if rounds.is_empty() {
                return Err(ModelError::Rejected("script exhausted".into()));
            }
            let events = rounds.remove(0);
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
        }
    }

    /// A server the tests can start for real: the same script the client
    /// crate's own tests use, so both layers are exercised against it.
    fn mock_server() -> Value {
        json!({
            "name": "docs",
            "command": "python3",
            "args": [concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../mcp/tests/fixtures/mock_server.py"
            )],
            "env": [],
        })
    }

    /// The mock server, held back before it answers the first request.
    fn slow_server(seconds: &str) -> Value {
        let mut server = mock_server();
        server["env"] = json!([{ "name": "MCP_STARTUP_DELAY", "value": seconds }]);
        server
    }

    /// The next `_srud/unstable/session/mcp_status` notification.
    async fn next_status(
        rx: &mut tokio::sync::broadcast::Receiver<srud_protocol::acp::Notification<Value>>,
    ) -> Value {
        let notification = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("a status notification arrives")
            .expect("the status stream is open");
        serde_json::to_value(notification).unwrap()
    }

    /// Statuses up to and including the first one in `wanted`.
    async fn status_until(
        rx: &mut tokio::sync::broadcast::Receiver<srud_protocol::acp::Notification<Value>>,
        wanted: &str,
    ) -> Value {
        loop {
            let status = next_status(rx).await;
            if status["params"]["state"] == json!(wanted) {
                return status;
            }
        }
    }

    #[tokio::test]
    async fn a_stdio_server_puts_its_tools_on_the_session() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());
        assert_eq!(mcp_phase(&agent, &id).await, McpPhase::Ready);

        let tools = agent
            .runtime
            .sessions
            .tools(&id)
            .expect("the session runs with what its server declared");
        assert!(tools.contains("mcp__docs__echo"));
        assert!(tools.contains("mcp__docs__add"));
        assert_eq!(
            tools
                .get("mcp__docs__echo")
                .expect("the echo tool is attached")
                .descriptor()
                .risk,
            Risk::ReadOnly,
            "a server-marked read-only tool is registered as read-only"
        );
        assert_eq!(
            tools
                .get("mcp__docs__add")
                .expect("the add tool is attached")
                .descriptor()
                .risk,
            Risk::Unknown,
            "a tool without the hint keeps the unknown risk"
        );
        assert!(
            !agent.runtime.tools.contains("mcp__docs__echo"),
            "the tools belong to the session that asked for them"
        );
    }

    #[tokio::test]
    async fn session_new_answers_before_a_slow_server_starts() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let started = std::time::Instant::now();
        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [slow_server("2")] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        assert!(
            started.elapsed() < std::time::Duration::from_millis(1500),
            "session/new waited for the server: {:?}",
            started.elapsed()
        );
        assert_eq!(
            agent.runtime.sessions.mcp_phase(&id),
            Some(McpPhase::Connecting)
        );

        assert_eq!(mcp_phase(&agent, &id).await, McpPhase::Ready);
        let tools = agent
            .runtime
            .sessions
            .tools(&id)
            .expect("the tools arrive later");
        assert!(tools.contains("mcp__docs__echo"));
    }

    #[tokio::test]
    async fn a_slow_server_does_not_hold_the_environment_block() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let mut rx = agent.subscribe();

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [slow_server("2")] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        let prompt = agent.handle(request(
            SESSION_PROMPT,
            json!({
                "sessionId": id.0.as_ref(),
                "prompt": [{ "type": "text", "text": "hello" }],
            }),
        ));
        tokio::pin!(prompt);

        // The server holds its first answer for two seconds; the env-context
        // block rides the turn's opening and must not wait for it.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1000);
        let saw_context = tokio::time::timeout_at(deadline, async {
            loop {
                tokio::select! {
                    reply = &mut prompt => {
                        panic!("the prompt settled before the block arrived: {reply:?}")
                    }
                    received = rx.recv() => {
                        let notification = received.expect("the status stream is open");
                        let value = serde_json::to_value(&notification).unwrap();
                        let update = &value["params"]["update"];
                        if update["sessionUpdate"] != json!("user_message_chunk") {
                            continue;
                        }
                        let text = update["content"]["text"].as_str().unwrap_or_default();
                        if text.starts_with("<env-context>") {
                            return;
                        }
                    }
                }
            }
        })
        .await
        .is_ok();

        // Stop the turn and let the prompt settle behind the server's answer.
        let _ = agent
            .handle(request(
                SESSION_CANCEL,
                json!({ "sessionId": id.0.as_ref() }),
            ))
            .await;
        let _ = prompt.await;
        assert!(
            saw_context,
            "the environment block waited for the server to start"
        );
    }

    #[tokio::test]
    async fn mcp_status_reports_the_servers_as_they_settle() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let mut rx = agent.subscribe_status();

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        let connecting = next_status(&mut rx).await;
        assert_eq!(
            connecting["method"],
            json!("_srud/unstable/session/mcp_status")
        );
        assert_eq!(connecting["params"]["sessionId"], json!(id.0.as_ref()));
        assert_eq!(connecting["params"]["state"], json!("connecting"));
        assert_eq!(connecting["params"]["servers"][0]["name"], json!("docs"));

        let ready = status_until(&mut rx, "ready").await;
        assert_eq!(ready["params"]["state"], json!("ready"));
        assert_eq!(ready["params"]["servers"][0]["state"], json!("ready"));
        assert!(ready["params"]["servers"][0].get("error").is_none());
    }

    #[tokio::test]
    async fn mcp_status_reports_a_server_that_could_not_start() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let mut rx = agent.subscribe_status();

        result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({
                        "cwd": "",
                        "mcpServers": [{
                            "name": "dead",
                            "command": "/nonexistent/mcp-server",
                            "args": [],
                            "env": [],
                        }],
                    }),
                ))
                .await,
        );

        let failed = status_until(&mut rx, "failed").await;
        assert_eq!(failed["params"]["state"], json!("failed"));
        assert_eq!(failed["params"]["servers"][0]["name"], json!("dead"));
        assert_eq!(failed["params"]["servers"][0]["state"], json!("failed"));
        assert!(
            failed["params"]["servers"][0]["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "the failure carries what went wrong"
        );
    }

    #[tokio::test]
    async fn loading_a_live_session_republishes_its_mcp_status() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let cwd = std::env::temp_dir().join(format!("srud-mcp-status-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).expect("a directory to work in");
        let cwd = cwd.to_string_lossy().into_owned();

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": cwd, "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());
        assert_eq!(mcp_phase(&agent, &id).await, McpPhase::Ready);

        let mut rx = agent.subscribe_status();
        result_of(
            agent
                .handle(request(
                    SESSION_LOAD,
                    json!({ "sessionId": id.0.as_ref(), "cwd": cwd, "mcpServers": [mock_server()] }),
                ))
                .await,
        );

        let ready = next_status(&mut rx).await;
        assert_eq!(ready["params"]["sessionId"], json!(id.0.as_ref()));
        assert_eq!(ready["params"]["state"], json!("ready"));
    }

    #[tokio::test]
    async fn an_sse_server_is_refused_and_leaves_no_session() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let error = error_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({
                        "cwd": "",
                        "mcpServers": [{
                            "type": "sse",
                            "name": "docs",
                            "url": "https://example.com/sse",
                            "headers": [],
                        }],
                    }),
                ))
                .await,
        );

        assert_eq!(i32::from(error.code), INVALID_PARAMS);
        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        assert_eq!(
            listed["sessions"],
            json!([]),
            "a session nobody could connect servers for is not left behind"
        );
    }

    #[test]
    fn an_http_server_becomes_an_endpoint_with_its_headers() {
        let server: McpServer = serde_json::from_value(json!({
            "type": "http",
            "name": "docs",
            "url": "https://example.com/mcp",
            "headers": [{ "name": "Authorization", "value": "Bearer token" }],
        }))
        .expect("an HTTP server config");

        let (name, transport) =
            transport_for(&server, Path::new("/workspace")).expect("HTTP is declared");

        assert_eq!(name, "docs");
        let Transport::Http(endpoint) = transport else {
            panic!("an HTTP server is reached over HTTP");
        };
        assert_eq!(endpoint.url, "https://example.com/mcp");
        assert_eq!(
            endpoint.headers,
            [("Authorization".to_owned(), "Bearer token".to_owned())]
        );
    }

    #[test]
    fn a_stdio_server_starts_in_the_session_workspace() {
        let server: McpServer = serde_json::from_value(json!({
            "name": "docs",
            "command": "/usr/bin/mcp-server",
            "args": ["--root", "."],
            "env": [{ "name": "TOKEN", "value": "abc" }],
        }))
        .expect("a stdio server config");

        let (name, transport) =
            transport_for(&server, Path::new("/workspace")).expect("stdio is the baseline");

        assert_eq!(name, "docs");
        let Transport::Stdio(command) = transport else {
            panic!("a stdio server is started, not dialled");
        };
        assert_eq!(command.program, "/usr/bin/mcp-server");
        assert_eq!(command.args, ["--root", "."]);
        assert_eq!(command.env, [("TOKEN".to_owned(), "abc".to_owned())]);
        assert_eq!(command.cwd.as_deref(), Some(Path::new("/workspace")));
    }

    #[tokio::test]
    async fn a_server_that_cannot_start_leaves_the_session_without_it() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({
                        "cwd": "",
                        "mcpServers": [{
                            "name": "dead",
                            "command": "/nonexistent/mcp-server",
                            "args": [],
                            "env": [],
                        }],
                    }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        assert!(
            matches!(
                mcp_phase(&agent, &id).await,
                McpPhase::Failed(reason) if reason.contains("dead")
            ),
            "the failure names the server"
        );
        assert!(
            agent.runtime.sessions.tools(&id).is_none(),
            "nothing was attached"
        );
        assert!(
            agent.runtime.sessions.get(&id).is_some(),
            "the session still runs without the server's tools"
        );
        let listed = result_of(agent.handle(request(SESSION_LIST, json!({}))).await);
        assert!(
            listed["sessions"].as_array().is_some_and(|all| all
                .iter()
                .any(|info| info["sessionId"] == json!(id.0.as_ref()))),
            "the session is still listed"
        );
    }

    #[tokio::test]
    async fn a_server_s_usage_notes_become_one_instruction_block() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());
        assert_eq!(mcp_phase(&agent, &id).await, McpPhase::Ready);

        let sections = agent.runtime.mcp.sections(&id);

        assert_eq!(sections.len(), 1, "one block, however many servers spoke");
        assert_eq!(sections[0].title, "MCP servers");
        assert_eq!(
            sections[0].body, "## docs\n\nUse the echo tool to repeat text.",
            "each server keeps its own heading under the shared one"
        );
    }

    #[tokio::test]
    async fn a_session_with_no_servers_has_no_mcp_block() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let id = new_session(&agent).await;

        assert!(
            agent.runtime.mcp.sections(&id).is_empty(),
            "a heading with no server under it is text read for nothing"
        );
    }

    #[tokio::test]
    async fn a_session_with_no_servers_runs_on_the_agent_set() {
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let id = new_session(&agent).await;

        assert!(agent.runtime.sessions.tools(&id).is_none());
        assert!(
            Arc::ptr_eq(
                &agent.runtime.mcp.tools(&id, &agent.runtime.tools),
                &agent.runtime.tools,
            ),
            "a session with no servers runs on the set the agent was built with"
        );
    }

    #[tokio::test]
    async fn loading_a_session_reconnects_the_servers_it_names() {
        let _home = home();
        let agent = agent(scripted(vec![]));
        initialize(&agent).await;
        let cwd = std::env::temp_dir().join(format!("srud-mcp-load-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).expect("a directory to work in");
        let cwd = cwd.to_string_lossy().into_owned();

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": cwd, "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());
        assert_eq!(mcp_phase(&agent, &id).await, McpPhase::Ready);

        // Closing drops the connections: the session is over, and a server it
        // started stops running.
        result_of(
            agent
                .handle(request(
                    SESSION_CLOSE,
                    json!({ "sessionId": id.0.as_ref() }),
                ))
                .await,
        );
        assert!(
            agent.runtime.sessions.tools(&id).is_none(),
            "the tools go with the session that had them"
        );

        // A log holds no record of what was spawned, which is why ACP has the
        // client name the servers again.
        result_of(
            agent
                .handle(request(
                    SESSION_LOAD,
                    json!({ "sessionId": id.0.as_ref(), "cwd": cwd, "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        assert_eq!(mcp_phase(&agent, &id).await, McpPhase::Ready);
        let tools = agent
            .runtime
            .sessions
            .tools(&id)
            .expect("loading reconnects what the client named");
        assert!(tools.contains("mcp__docs__echo"));
    }

    #[tokio::test]
    async fn a_turn_runs_the_tool_a_server_declared() {
        let _home = home();
        let model: Arc<dyn ModelClient> = Arc::new(Rounds {
            rounds: std::sync::Mutex::new(vec![
                vec![
                    ModelEvent::ToolCall {
                        call_id: "call-1".into(),
                        name: "mcp__docs__add".into(),
                        arguments: json!({ "a": 1, "b": 2 }).to_string(),
                    },
                    ModelEvent::Done,
                ],
                vec![
                    ModelEvent::TextDelta {
                        delta: "all done".into(),
                    },
                    ModelEvent::Done,
                ],
            ]),
        });
        let agent = crate::Agent::new(model, Arc::new(ToolRegistry::new()));
        initialize(&agent).await;

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        let (reply, requests) = prompt_answering(&agent, &id, "add 1 and 2", ["allow_once"]).await;
        assert_eq!(
            requests.len(),
            1,
            "a server tool without the read-only hint asks before it runs"
        );
        let ended = result_of(reply);
        assert_eq!(ended["stopReason"], json!("end_turn"));

        let session = agent
            .runtime
            .sessions
            .get(&id)
            .expect("the session is open");
        let state = session.state();
        let ran = state.history().iter().any(|item| {
            matches!(
                item,
                ResponseItem::FunctionCallOutput { output, .. } if output == "3"
            )
        });
        assert!(
            ran,
            "the server's answer reaches the model: {:?}",
            state.history()
        );
    }

    #[tokio::test]
    async fn a_read_only_mcp_tool_runs_without_asking() {
        let _home = home();
        let model: Arc<dyn ModelClient> = Arc::new(Rounds {
            rounds: std::sync::Mutex::new(vec![
                vec![
                    ModelEvent::ToolCall {
                        call_id: "call-1".into(),
                        name: "mcp__docs__echo".into(),
                        arguments: json!({ "text": "hi" }).to_string(),
                    },
                    ModelEvent::Done,
                ],
                vec![
                    ModelEvent::TextDelta {
                        delta: "all done".into(),
                    },
                    ModelEvent::Done,
                ],
            ]),
        });
        let agent = crate::Agent::new(model, Arc::new(ToolRegistry::new()));
        initialize(&agent).await;

        let reply = result_of(
            agent
                .handle(request(
                    SESSION_NEW,
                    json!({ "cwd": "", "mcpServers": [mock_server()] }),
                ))
                .await,
        );
        let id = SessionId::new(reply["sessionId"].as_str().expect("an id").to_owned());

        let (reply, requests) = prompt_answering(&agent, &id, "echo hi", []).await;
        assert!(
            requests.is_empty(),
            "a server-marked read-only tool does not ask"
        );
        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));

        let session = agent
            .runtime
            .sessions
            .get(&id)
            .expect("the session is open");
        assert!(
            session.state().history().iter().any(|item| {
                matches!(
                    item,
                    ResponseItem::FunctionCallOutput { output, .. } if output == "Echo: hi"
                )
            }),
            "the server's answer reaches the model"
        );
    }
}
