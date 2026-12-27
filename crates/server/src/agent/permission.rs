//! Asking the client before a gated tool call runs.
//!
//! The core turn loop calls a [`PermissionGate`] before a tool whose risk is
//! not read-only: a write, a command, a network call, or a tool that declares
//! no risk. This implementation turns that question into an ACP
//! `session/request_permission` request with a JSON-RPC id, keeps the waiting
//! turn in [`PermissionBroker`] until the client answers through `rpc_respond`,
//! and remembers "always" choices for the rest of the session.
//!
//! Only the `workspace-write` level asks, and only while the session's
//! `approval` option is on (the default). Under `read-only` the sandbox is
//! already the boundary and a single approval cannot lift it; under
//! `full-access` the user has already chosen to leave the boundary behind.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

use serde_json::Value;
use srud_core::permission::{PermissionDecision, PermissionGate, PermissionRequest};
use srud_core::SandboxLevel;
use srud_protocol::acp::methods::SESSION_REQUEST_PERMISSION;
use srud_protocol::acp::{
    PermissionOption, PermissionOptionKind, Request, RequestId, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SessionConfigOption,
    SessionConfigOptionCategory, SessionId,
};
use srud_protocol::transport::tauri::RpcRespond;
use tokio::sync::oneshot;

use super::runtime::Runtime;
use crate::convert::permission_tool_call;

/// Option ids on the wire. The client picks labels by `kind`; `id` is what
/// comes back.
const ALLOW_ONCE: &str = "allow_once";
const ALLOW_ALWAYS: &str = "allow_always";
const REJECT_ONCE: &str = "reject_once";
const REJECT_ALWAYS: &str = "reject_always";

/// SrudAgent's id for the session config option that switches approval on
/// and off. `true` asks before a gated call; `false` lets it run.
pub(super) const APPROVAL_OPTION_ID: &str = "approval";

/// The session's approval choice as an ACP boolean config option.
///
/// The category starts with `_`, ACP's reserved prefix for custom categories;
/// a client that does not know the option still renders it as an ordinary
/// toggle.
pub(super) fn approval_option(ask: bool) -> SessionConfigOption {
    SessionConfigOption::boolean(APPROVAL_OPTION_ID, "Ask before running tools", ask)
        .description(
            "Ask before each tool call that writes files or runs a command. Applies in workspace write mode.",
        )
        .category(SessionConfigOptionCategory::Other("_approval".into()))
}

/// What the client answered for one request.
enum Answer {
    Selected(String),
    Cancelled,
}

/// A remembered "always" choice for one rule key in one session.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    Allow,
    Deny,
}

/// Reverse requests waiting for an answer, and each session's "always" rules.
struct Pending {
    answer: oneshot::Sender<Answer>,
}

/// The state shared by every turn's gate.
pub(crate) struct PermissionBroker {
    next: AtomicI64,
    pending: Mutex<HashMap<i64, Pending>>,
    rules: Mutex<HashMap<(SessionId, String), Rule>>,
}

impl PermissionBroker {
    /// Creates a broker with no waiting request and no remembered choice.
    pub(crate) fn new() -> Self {
        Self {
            next: AtomicI64::new(1),
            pending: Mutex::new(HashMap::new()),
            rules: Mutex::new(HashMap::new()),
        }
    }

    /// Answers the reverse request `response` names.
    ///
    /// An id nothing is waiting on is ignored: the turn may have been
    /// cancelled, or the reply may be a duplicate.
    pub(crate) fn answer(&self, response: RpcRespond) {
        let RequestId::Number(id) = response.id else {
            return;
        };
        let Some(pending) = self
            .pending
            .lock()
            .expect("permission lock poisoned")
            .remove(&id)
        else {
            return;
        };
        let answer = if response.error.is_some() {
            Answer::Cancelled
        } else {
            response
                .result
                .and_then(|value| serde_json::from_value::<RequestPermissionResponse>(value).ok())
                .map_or(Answer::Cancelled, |response| match response.outcome {
                    RequestPermissionOutcome::Selected(selected) => {
                        Answer::Selected(selected.option_id.0.to_string())
                    }
                    _ => Answer::Cancelled,
                })
        };
        let _ = pending.answer.send(answer);
    }

    /// Drops every waiting question without an answer.
    ///
    /// A new connection knows nothing of questions the previous one left
    /// open; dropping the senders lets the waiting turns treat them as
    /// declined instead of waiting forever.
    pub(crate) fn clear_pending(&self) {
        self.pending
            .lock()
            .expect("permission lock poisoned")
            .clear();
    }

    fn rule(&self, session: &SessionId, key: &str) -> Option<Rule> {
        self.rules
            .lock()
            .expect("permission lock poisoned")
            .get(&(session.clone(), key.to_owned()))
            .copied()
    }

    fn remember(&self, session: &SessionId, key: &str, rule: Rule) {
        self.rules
            .lock()
            .expect("permission lock poisoned")
            .insert((session.clone(), key.to_owned()), rule);
    }

    fn decide(&self, session: &SessionId, key: Option<&str>, answer: Answer) -> PermissionDecision {
        match answer {
            Answer::Selected(option) if option == ALLOW_ONCE => PermissionDecision::Allow,
            Answer::Selected(option) if option == REJECT_ONCE => PermissionDecision::Deny,
            Answer::Selected(option) if option == ALLOW_ALWAYS => {
                if let Some(key) = key {
                    self.remember(session, key, Rule::Allow);
                }
                PermissionDecision::Allow
            }
            Answer::Selected(option) if option == REJECT_ALWAYS => {
                if let Some(key) = key {
                    self.remember(session, key, Rule::Deny);
                }
                PermissionDecision::Deny
            }
            // Cancelled, an option this build did not offer, or an error
            // response: nothing was approved, so nothing runs.
            _ => PermissionDecision::Deny,
        }
    }
}

/// Removes a waiting request when the turn stops waiting for it.
///
/// The turn races the gate against cancellation; a future dropped mid-wait
/// still owns its entry until this runs.
struct PendingGuard<'a> {
    broker: &'a PermissionBroker,
    id: i64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.broker
            .pending
            .lock()
            .expect("permission lock poisoned")
            .remove(&self.id);
    }
}

/// The gate one turn asks through.
pub(super) struct SessionGate {
    session_id: SessionId,
    runtime: Runtime,
}

impl SessionGate {
    /// Builds the gate for one session's turn.
    pub(super) fn new(session_id: SessionId, runtime: Runtime) -> Self {
        Self {
            session_id,
            runtime,
        }
    }
}

#[async_trait::async_trait]
impl PermissionGate for SessionGate {
    async fn request(&self, request: PermissionRequest) -> PermissionDecision {
        let asks = self
            .runtime
            .sessions
            .approval(&self.session_id)
            .unwrap_or(true);
        if !asks
            || self.runtime.sessions.sandbox_level(&self.session_id)
                != Some(SandboxLevel::WorkspaceWrite)
        {
            return PermissionDecision::Allow;
        }
        let broker = &self.runtime.permissions;
        let key = rule_key(&request.tool, &request.arguments);
        if let Some(rule) = key
            .as_deref()
            .and_then(|key| broker.rule(&self.session_id, key))
        {
            return match rule {
                Rule::Allow => PermissionDecision::Allow,
                Rule::Deny => PermissionDecision::Deny,
            };
        }

        let options = options_for(key.as_deref());
        let tool_call = permission_tool_call(request.call_id, request.tool, request.arguments);
        let ask = RequestPermissionRequest::new(self.session_id.clone(), tool_call, options);
        let id = broker.next.fetch_add(1, Ordering::Relaxed);
        let (answer, receiver) = oneshot::channel();
        broker
            .pending
            .lock()
            .expect("permission lock poisoned")
            .insert(id, Pending { answer });
        let _guard = PendingGuard { broker, id };
        let sent = self.runtime.hub.send_request(Request {
            id: RequestId::Number(id),
            method: SESSION_REQUEST_PERMISSION.into(),
            params: serde_json::to_value(&ask).ok(),
        });
        if !sent {
            return PermissionDecision::Deny;
        }
        let answer = receiver.await.unwrap_or(Answer::Cancelled);
        broker.decide(&self.session_id, key.as_deref(), answer)
    }
}

/// The choices offered for one request.
///
/// A command whose "always" scope cannot be stated safely offers only the
/// one-shot pair.
fn options_for(key: Option<&str>) -> Vec<PermissionOption> {
    let mut options = vec![PermissionOption::new(
        ALLOW_ONCE,
        "Allow once",
        PermissionOptionKind::AllowOnce,
    )];
    if let Some(scope) = key.map(scope_of) {
        options.push(PermissionOption::new(
            ALLOW_ALWAYS,
            format!("Always allow {scope} in this session"),
            PermissionOptionKind::AllowAlways,
        ));
    }
    options.push(PermissionOption::new(
        REJECT_ONCE,
        "Reject",
        PermissionOptionKind::RejectOnce,
    ));
    if let Some(scope) = key.map(scope_of) {
        options.push(PermissionOption::new(
            REJECT_ALWAYS,
            format!("Always reject {scope} in this session"),
            PermissionOptionKind::RejectAlways,
        ));
    }
    options
}

/// What an "always" choice covers, as shown to a person.
fn scope_of(key: &str) -> &str {
    key.split_once(':').map_or(key, |(_, scope)| scope)
}

/// Programs whose first argument names the command that actually runs.
///
/// A rule named after one of these would cover whatever it is given later, so
/// such a command has no "always" scope and can only be answered once.
const WRAPPERS: &[&str] = &[
    "command", "doas", "env", "exec", "ionice", "nice", "nohup", "setsid", "stdbuf", "sudo",
    "time", "timeout", "watch", "xargs",
];

/// The unit a remembered "always" choice covers.
///
/// A shell command is narrowed to its program and, when the next word is a
/// plain subcommand, that word as well: "cargo test" covers later flags on the
/// same command without covering another cargo subcommand. A command that
/// chains, pipes, redirects, or expands anything has no safe scope and returns
/// `None`, so it can only be allowed once. So does a command whose program is a
/// wrapper such as `env` or `sudo`, since the wrapper decides what runs. Every
/// other tool is remembered by its name.
fn rule_key(tool: &str, arguments: &Value) -> Option<String> {
    if tool != "shell" {
        return Some(format!("tool:{tool}"));
    }
    let command = arguments.get("command")?.as_str()?.trim();
    if command.is_empty() {
        return None;
    }
    if command.chars().any(|c| {
        matches!(
            c,
            ';' | '&' | '|' | '<' | '>' | '$' | '`' | '(' | ')' | '\n' | '\r'
        )
    }) {
        return None;
    }
    let mut words = command.split_whitespace();
    let mut program = None;
    for word in words.by_ref() {
        if word.starts_with('-') {
            break;
        }
        // Leading environment assignments are skipped: the key names the
        // program that runs.
        if word.contains('=') {
            continue;
        }
        program = Some(word);
        break;
    }
    let program = program?;
    let name = std::path::Path::new(program)
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or(program);
    if WRAPPERS.contains(&name) {
        return None;
    }
    let subcommand = words.next().filter(|word| {
        !word.starts_with('-')
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
    });
    Some(match subcommand {
        Some(subcommand) => format!("shell:{name} {subcommand}"),
        None => format!("shell:{name}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::support::{
        initialize, new_session, new_session_in, prompt_answering, request, result_of,
    };
    use crate::agent::Agent;
    use futures::stream;
    use serde_json::json;
    use srud_core::client::{ModelClient, ModelError, ModelEvent, ModelRequest, ModelStream};
    use srud_core::tools::{
        RegisteredTool, Risk, Tool, ToolContext, ToolError, ToolOutcome, ToolRegistry,
    };
    use srud_protocol::acp::methods::{SESSION_LOAD, SESSION_SET_CONFIG_OPTION, SESSION_SET_MODE};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    /// A model that answers each request from the next scripted round.
    struct Rounds {
        rounds: Mutex<Vec<Vec<ModelEvent>>>,
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl Rounds {
        fn new(rounds: Vec<Vec<ModelEvent>>) -> Arc<Self> {
            Arc::new(Self {
                rounds: Mutex::new(rounds),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> usize {
            self.requests.lock().expect("requests lock").len()
        }
    }

    #[async_trait::async_trait]
    impl ModelClient for Rounds {
        async fn stream(
            &self,
            request: ModelRequest,
            _cancel: CancellationToken,
        ) -> Result<ModelStream, ModelError> {
            self.requests.lock().expect("requests lock").push(request);
            let mut rounds = self.rounds.lock().expect("rounds lock");
            let events = rounds.remove(0);
            Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
        }
    }

    /// A tool whose only effect is counting that it ran.
    struct NoteTool {
        calls: Arc<Mutex<usize>>,
    }

    #[async_trait::async_trait]
    impl Tool for NoteTool {
        fn name(&self) -> &str {
            "note"
        }
        fn description(&self) -> &str {
            "Records a note."
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }
        async fn call(
            &self,
            _ctx: &ToolContext,
            _arguments: Value,
        ) -> Result<ToolOutcome, ToolError> {
            *self.calls.lock().expect("calls lock") += 1;
            Ok(ToolOutcome::success("noted"))
        }
    }

    fn agent_with_note(model: Arc<dyn ModelClient>) -> (Agent, Arc<Mutex<usize>>) {
        let calls = Arc::new(Mutex::new(0));
        let mut tools = ToolRegistry::new();
        tools
            .register(RegisteredTool::builtin(
                Risk::Writes,
                Arc::new(NoteTool {
                    calls: Arc::clone(&calls),
                }),
            ))
            .expect("unique name");
        (Agent::new(model, Arc::new(tools)), calls)
    }

    fn note_call(call_id: &str) -> ModelEvent {
        ModelEvent::ToolCall {
            call_id: call_id.into(),
            name: "note".into(),
            arguments: json!({ "text": "hi" }).to_string(),
        }
    }

    fn text(delta: &str) -> ModelEvent {
        ModelEvent::TextDelta {
            delta: delta.into(),
        }
    }

    #[tokio::test]
    async fn a_writing_tool_asks_before_it_runs_and_runs_once_allowed() {
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model.clone());
        initialize(&agent).await;
        let id = new_session(&agent).await;

        let (reply, requests) = prompt_answering(&agent, &id, "write a note", ["allow_once"]).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert_eq!(*calls.lock().expect("calls lock"), 1);
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request["id"], json!(1));
        assert_eq!(request["method"], json!("session/request_permission"));
        assert_eq!(request["params"]["sessionId"], json!(id.0.as_ref()));
        assert_eq!(request["params"]["toolCall"]["toolCallId"], json!("c1"));
        assert_eq!(request["params"]["toolCall"]["name"], json!("note"));
        assert_eq!(request["params"]["toolCall"]["title"], json!("note"));
        assert_eq!(
            request["params"]["toolCall"]["rawInput"],
            json!({ "text": "hi" })
        );
        let kinds: Vec<&str> = request["params"]["options"]
            .as_array()
            .expect("options")
            .iter()
            .map(|option| option["kind"].as_str().expect("a kind"))
            .collect();
        assert_eq!(
            kinds,
            vec!["allow_once", "allow_always", "reject_once", "reject_always"]
        );
    }

    #[tokio::test]
    async fn a_declined_call_does_not_run_and_the_model_is_told() {
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![text("ok"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model.clone());
        initialize(&agent).await;
        let id = new_session(&agent).await;

        let (reply, requests) =
            prompt_answering(&agent, &id, "write a note", ["reject_once"]).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert_eq!(requests.len(), 1);
        assert_eq!(
            *calls.lock().expect("calls lock"),
            0,
            "the declined call never runs"
        );
        assert_eq!(
            model.requests(),
            2,
            "the refusal is an ordinary tool result and the turn asks the model again"
        );
        let session = agent
            .runtime
            .sessions
            .get(&id)
            .expect("the session is open");
        let output = session
            .state()
            .history()
            .iter()
            .find_map(|item| match item {
                srud_core::ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
                _ => None,
            })
            .expect("the declined call is answered in the history");
        assert!(output.starts_with(srud_core::tools::FAILURE_MARKER));
        assert!(output.contains("declined"), "{output}");
    }

    #[tokio::test]
    async fn always_allow_answers_the_next_call_without_asking() {
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![note_call("c2"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model);
        initialize(&agent).await;
        let id = new_session(&agent).await;

        let (reply, requests) =
            prompt_answering(&agent, &id, "write twice", ["allow_always"]).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert_eq!(
            requests.len(),
            1,
            "the second call uses the remembered rule"
        );
        assert_eq!(*calls.lock().expect("calls lock"), 2);
    }

    #[tokio::test]
    async fn always_reject_answers_again_without_asking() {
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![note_call("c2"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model.clone());
        initialize(&agent).await;
        let id = new_session(&agent).await;

        let (reply, requests) =
            prompt_answering(&agent, &id, "write twice", ["reject_always"]).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert_eq!(requests.len(), 1, "the second call is refused from memory");
        assert_eq!(*calls.lock().expect("calls lock"), 0);
        assert_eq!(model.requests(), 3, "the model is told about both refusals");
    }

    #[tokio::test]
    async fn a_read_only_tool_is_not_asked_about() {
        let calls = Arc::new(Mutex::new(0));
        let mut tools = ToolRegistry::new();
        tools
            .register(RegisteredTool::builtin(
                Risk::ReadOnly,
                Arc::new(NoteTool {
                    calls: Arc::clone(&calls),
                }),
            ))
            .expect("unique name");
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let agent = Agent::new(model, Arc::new(tools));
        initialize(&agent).await;
        let id = new_session(&agent).await;

        let (reply, requests) = prompt_answering(&agent, &id, "look", []).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert!(requests.is_empty());
        assert_eq!(*calls.lock().expect("calls lock"), 1);
    }

    #[tokio::test]
    async fn full_access_does_not_ask() {
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model);
        initialize(&agent).await;
        let id = new_session(&agent).await;
        result_of(
            agent
                .handle(request(
                    SESSION_SET_MODE,
                    json!({ "sessionId": id.0.as_ref(), "modeId": "full-access" }),
                ))
                .await,
        );

        let (reply, requests) = prompt_answering(&agent, &id, "write", []).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert!(requests.is_empty());
        assert_eq!(*calls.lock().expect("calls lock"), 1);
    }

    #[tokio::test]
    async fn turning_approval_off_lets_a_gated_call_run_without_asking() {
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model);
        initialize(&agent).await;
        let id = new_session(&agent).await;

        let changed = result_of(
            agent
                .handle(request(
                    SESSION_SET_CONFIG_OPTION,
                    json!({
                        "sessionId": id.0.as_ref(),
                        "configId": "approval",
                        "type": "boolean",
                        "value": false,
                    }),
                ))
                .await,
        );
        let approval = changed["configOptions"]
            .as_array()
            .expect("options")
            .iter()
            .find(|option| option["id"] == json!("approval"))
            .expect("the approval switch is in the reply");
        assert_eq!(approval["currentValue"], json!(false));

        let (reply, requests) = prompt_answering(&agent, &id, "write a note", []).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert!(requests.is_empty(), "approval off does not ask");
        assert_eq!(*calls.lock().expect("calls lock"), 1);
    }

    #[tokio::test]
    async fn the_approval_choice_survives_a_reload() {
        let _env = crate::test_env::Guard::take(&[crate::config::HOME_VAR]);
        std::env::set_var(
            crate::config::HOME_VAR,
            crate::test_env::unique_dir("srud-approval"),
        );
        let cwd = std::env::temp_dir().join(format!("srud-approval-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&cwd).expect("a directory to work in");
        let cwd = cwd.to_string_lossy().into_owned();

        let (agent, _calls) = agent_with_note(Rounds::new(vec![]));
        initialize(&agent).await;
        let id = new_session_in(&agent, &cwd).await;
        result_of(
            agent
                .handle(request(
                    SESSION_SET_CONFIG_OPTION,
                    json!({
                        "sessionId": id.0.as_ref(),
                        "configId": "approval",
                        "type": "boolean",
                        "value": false,
                    }),
                ))
                .await,
        );
        drop(agent);

        // A second agent, as after a restart, rebuilt from the same log.
        let model = Rounds::new(vec![
            vec![note_call("c1"), ModelEvent::Done],
            vec![text("done"), ModelEvent::Done],
        ]);
        let (agent, calls) = agent_with_note(model);
        initialize(&agent).await;
        let loaded = result_of(
            agent
                .handle(request(
                    SESSION_LOAD,
                    json!({
                        "sessionId": id.0.as_ref(),
                        "cwd": cwd,
                        "mcpServers": [],
                    }),
                ))
                .await,
        );
        let approval = loaded["configOptions"]
            .as_array()
            .expect("options")
            .iter()
            .find(|option| option["id"] == json!("approval"))
            .expect("the approval switch is in the reply");
        assert_eq!(approval["currentValue"], json!(false));

        let (reply, requests) = prompt_answering(&agent, &id, "write a note", []).await;

        assert_eq!(result_of(reply)["stopReason"], json!("end_turn"));
        assert!(
            requests.is_empty(),
            "the restored choice still skips asking"
        );
        assert_eq!(*calls.lock().expect("calls lock"), 1);
    }

    #[test]
    fn shell_rules_name_the_program_and_a_plain_subcommand() {
        let key = |command: &str| rule_key("shell", &json!({ "command": command }));
        assert_eq!(key("cargo test --release"), Some("shell:cargo test".into()));
        assert_eq!(key("git push origin main"), Some("shell:git push".into()));
        assert_eq!(key("ls -la"), Some("shell:ls".into()));
        assert_eq!(key("FOO=1 cargo test"), Some("shell:cargo test".into()));
        assert_eq!(key("/usr/bin/git status"), Some("shell:git status".into()));
        assert_ne!(key("git status"), key("git push"));
    }

    #[test]
    fn a_chaining_command_has_no_always_rule() {
        let key = |command: &str| rule_key("shell", &json!({ "command": command }));
        assert_eq!(key("cargo test && rm -rf /"), None);
        assert_eq!(key("cat a | wc -l"), None);
        assert_eq!(key("echo $HOME"), None);
        assert_eq!(key("echo hi > out.txt"), None);
        assert_eq!(key(""), None);
    }

    #[test]
    fn a_wrapper_program_has_no_always_rule() {
        let key = |command: &str| rule_key("shell", &json!({ "command": command }));
        assert_eq!(key("sudo cargo test"), None);
        assert_eq!(key("FOO=1 sudo cargo test"), None);
        assert_eq!(key("env FOO=1 cargo test"), None);
        assert_eq!(key("/usr/bin/env cargo test"), None);
        assert_eq!(key("timeout 10 curl https://example.com"), None);
        assert_eq!(key("xargs rm"), None);
        assert_eq!(key("cargo test"), Some("shell:cargo test".into()));
    }

    #[test]
    fn other_tools_are_scoped_by_name() {
        assert_eq!(rule_key("write", &json!({})), Some("tool:write".into()));
        assert_eq!(rule_key("edit", &json!({})), Some("tool:edit".into()));
    }
}
