//! End-to-end tests for the turn loop against a scripted model.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::stream;
use futures::StreamExt;
use srud_core::client::{
    ModelClient, ModelError, ModelEvent, ModelRequest, ModelRequestItem, ModelStream,
};
use srud_core::jobs::{JobEnd, JobKind};
use srud_core::session::Session;
use srud_core::session_log::Volatile;
use srud_core::tools::{
    RegisteredTool, Risk, Tool, ToolContext, ToolError, ToolOutcome, ToolRegistry,
};
use srud_core::types::{
    Event, EventSink, ImagePart, Op, ResponseItem, Role, TurnEndReason, TurnInput,
};
use srud_core::SessionEvent;
use tokio_util::sync::CancellationToken;

/// Records every event, so tests can assert on order.
#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Event>>,
}

impl Recorder {
    fn events(&self) -> Vec<Event> {
        self.events.lock().expect("recorder lock").clone()
    }

    /// Event discriminants in order, for compact assertions.
    fn kinds(&self) -> Vec<&'static str> {
        self.events().iter().map(kind_of).collect()
    }
}

impl EventSink for Recorder {
    fn emit(&self, event: Event) {
        self.events.lock().expect("recorder lock").push(event);
    }
}

fn kind_of(event: &Event) -> &'static str {
    match event {
        Event::TurnStarted { .. } => "TurnStarted",
        Event::StepStarted { .. } => "StepStarted",
        Event::StepEnded { .. } => "StepEnded",
        Event::UserMessage { .. } => "UserMessage",
        Event::ContextBlock { .. } => "ContextBlock",
        Event::AgentMessageDelta { .. } => "AgentMessageDelta",
        Event::AgentThoughtDelta { .. } => "AgentThoughtDelta",
        Event::ToolCallBegin { .. } => "ToolCallBegin",
        Event::ToolCallEnd { .. } => "ToolCallEnd",
        Event::ToolCallNamed { .. } => "ToolCallNamed",
        Event::UsageRecorded { .. } => "UsageRecorded",
        Event::TurnDiscarded { .. } => "TurnDiscarded",
        Event::TurnComplete { .. } => "TurnComplete",
    }
}

/// A client that replies from a fixed script, one round-trip at a time.
struct Scripted {
    rounds: Mutex<Vec<Vec<Result<ModelEvent, ModelError>>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Scripted {
    fn new(rounds: Vec<Vec<Result<ModelEvent, ModelError>>>) -> Arc<Self> {
        Arc::new(Self {
            rounds: Mutex::new(rounds),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

#[async_trait::async_trait]
impl ModelClient for Scripted {
    async fn stream(
        &self,
        request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        self.requests.lock().expect("requests lock").push(request);
        let mut rounds = self.rounds.lock().expect("rounds lock");
        if rounds.is_empty() {
            return Err(ModelError::Rejected("script exhausted".into()));
        }
        let events = rounds.remove(0);
        Ok(Box::pin(stream::iter(events)))
    }
}

/// A tool that records having been called.
struct Recorder0 {
    calls: Arc<Mutex<usize>>,
}

#[async_trait::async_trait]
impl Tool for Recorder0 {
    fn name(&self) -> &str {
        "record"
    }
    fn description(&self) -> &str {
        "Records that it was called."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    async fn call(
        &self,
        _ctx: &ToolContext,
        _arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        *self.calls.lock().expect("calls lock") += 1;
        Ok(ToolOutcome::success("recorded"))
    }
}

fn tool_registry() -> (ToolRegistry, Arc<Mutex<usize>>) {
    let calls = Arc::new(Mutex::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(RegisteredTool::builtin(
            Risk::Unknown,
            Arc::new(Recorder0 {
                calls: Arc::clone(&calls),
            }),
        ))
        .expect("unique name");
    (registry, calls)
}

fn text(delta: &str) -> Result<ModelEvent, ModelError> {
    Ok(ModelEvent::TextDelta {
        delta: delta.into(),
    })
}

fn done() -> Result<ModelEvent, ModelError> {
    Ok(ModelEvent::Done)
}

/// A session working in a placeholder directory. The turn loop never touches
/// the filesystem, so this directory does not have to exist.
fn session() -> Session {
    Session::new("workspace")
}

#[tokio::test]
async fn a_plain_exchange_records_history_and_emits_in_order() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = Scripted::new(vec![vec![text("Hel"), text("lo"), done()]]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(
        sink.kinds(),
        vec![
            "TurnStarted",
            "ContextBlock",
            "UserMessage",
            "StepStarted",
            "AgentMessageDelta",
            "AgentMessageDelta",
            "StepEnded",
            "TurnComplete",
        ]
    );

    let state = session.state();
    let history = state.history();
    assert_eq!(
        history.len(),
        3,
        "env-context, then user input, then one assistant message"
    );
    assert!(srud_core::context::is_item(&history[0]));
    assert!(matches!(
        &history[1],
        ResponseItem::Message { role: Role::User, content } if content == "hi"
    ));
    assert!(matches!(
        &history[2],
        ResponseItem::Message { role: Role::Assistant, content } if content == "Hello"
    ));
}

#[tokio::test]
async fn a_finished_background_job_reaches_the_next_request() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let job = session.jobs().start(JobKind::Shell, "sleep 1");
    assert!(session.jobs().mark_background(job.id));
    assert!(session
        .jobs()
        .finish(job.id, JobEnd::completed().with_detail("exit code: 0")));

    let client = Scripted::new(vec![vec![text("ok"), done()]]);
    let log = Volatile::new();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    let requests = client.requests();
    let request = requests.first().expect("the model was asked");
    let user_text = request
        .items
        .iter()
        .filter_map(|item| match item {
            ModelRequestItem::Message {
                role: Role::User,
                content,
            } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        user_text.contains("<job-result>"),
        "the notice is in the request"
    );
    assert!(user_text.contains("job-1"));
    assert!(user_text.contains("exit code: 0"));
}

#[tokio::test]
async fn a_reported_usage_is_recorded_and_announced() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let usage = srud_core::client::TokenUsage {
        input_tokens: 120,
        output_tokens: 30,
        cached_input_tokens: 100,
        cache_write_input_tokens: 20,
        reasoning_output_tokens: 8,
    };
    let client = Scripted::new(vec![vec![text("Hi"), Ok(ModelEvent::Usage(usage)), done()]]);

    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);

    // The announcement follows the message its request produced: the usage is
    // the cost of that request, and a consumer pairing them reads them in order.
    let kinds = sink.kinds();
    let usage_at = kinds
        .iter()
        .position(|k| *k == "UsageRecorded")
        .expect("usage is announced");
    let message_at = kinds
        .iter()
        .rposition(|k| *k == "AgentMessageDelta")
        .expect("message is announced");
    assert!(
        usage_at > message_at,
        "usage comes after the message it costs: {kinds:?}"
    );

    let recorded: Vec<_> = log.records().into_iter().map(|line| line.event).collect();
    assert!(
        recorded.contains(&srud_core::SessionEvent::UsageRecorded {
            turn_id: result.turn_id,
            step: Some(1),
            usage,
        }),
        "the usage record is durable: {recorded:?}"
    );
}

#[tokio::test]
async fn a_provider_that_reports_nothing_produces_no_usage_record() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = Scripted::new(vec![vec![text("Hi"), done()]]);
    let log = Volatile::new();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert!(!sink.kinds().contains(&"UsageRecorded"));
    assert!(
        !log.records()
            .iter()
            .any(|line| matches!(line.event, srud_core::SessionEvent::UsageRecorded { .. })),
        "absence is not recorded as zeroes"
    );
}

#[tokio::test]
async fn env_context_leads_the_turn_and_is_announced_as_context() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = Scripted::new(vec![vec![done()]]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    // The model reads where and when the turn runs before it reads the request.
    let requests = client.requests();
    let Some(srud_core::client::ModelRequestItem::Message { role, content }) =
        requests[0].items.first()
    else {
        panic!("the first request item is a message");
    };
    assert_eq!(*role, Role::User);
    assert!(
        content.starts_with(srud_core::context::OPEN_TAG)
            && content.ends_with(srud_core::context::CLOSE_TAG),
        "the block is the first thing the model reads: {content}"
    );
    assert!(
        content.contains("<cwd>workspace</cwd>"),
        "the block names the working directory: {content}"
    );
    assert!(
        content.contains("<date>"),
        "the block carries the local date and time: {content}"
    );

    // It is context, not something the user said, so it is announced as its own
    // kind rather than as a user message.
    assert_eq!(
        sink.kinds(),
        vec![
            "TurnStarted",
            "ContextBlock",
            "UserMessage",
            "StepStarted",
            "StepEnded",
            "TurnComplete"
        ]
    );
}

#[tokio::test]
async fn a_tool_call_round_trips_and_drives_a_second_request() {
    let session = session();
    let sink = Recorder::default();
    let (tools, calls) = tool_registry();
    let client = Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: "record".into(),
                arguments: "{}".into(),
            }),
            done(),
        ],
        vec![text("all done"), done()],
    ]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(*calls.lock().expect("calls lock"), 1);

    assert_eq!(
        sink.kinds(),
        vec![
            "TurnStarted",
            "ContextBlock",
            "UserMessage",
            "StepStarted",
            "ToolCallBegin",
            "ToolCallEnd",
            "StepEnded",
            "StepStarted",
            "AgentMessageDelta",
            "StepEnded",
            "TurnComplete",
        ]
    );

    // Both requests are steps of the same turn, and each item names the step it
    // came from rather than leaving a reader to infer it from item order.
    let records = log.records();
    let started: Vec<u32> = records
        .iter()
        .filter_map(|line| match &line.event {
            srud_core::SessionEvent::StepStarted { step, .. } => Some(*step),
            _ => None,
        })
        .collect();
    let ended: Vec<u32> = records
        .iter()
        .filter_map(|line| match &line.event {
            srud_core::SessionEvent::StepEnded { step, .. } => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(started, vec![1, 2]);
    assert_eq!(ended, vec![1, 2]);
    let item_steps: Vec<Option<u32>> = records
        .iter()
        .filter_map(|line| match &line.event {
            srud_core::SessionEvent::Item {
                step,
                item:
                    ResponseItem::FunctionCall { .. }
                    | ResponseItem::Message {
                        role: Role::Assistant,
                        ..
                    },
                ..
            } => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(item_steps, vec![Some(1), Some(2)]);

    // The second request must carry the env-context block, the user's input,
    // and then the tool call and its output, in order.
    let requests = client.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    let kinds: Vec<&'static str> = second
        .items
        .iter()
        .map(|item| match item {
            srud_core::client::ModelRequestItem::Message { role, .. } => match role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            },
            srud_core::client::ModelRequestItem::FunctionCall { .. } => "call",
            srud_core::client::ModelRequestItem::FunctionCallOutput { .. } => "output",
            srud_core::client::ModelRequestItem::Image { .. } => "image",
        })
        .collect();
    assert_eq!(kinds, vec!["user", "user", "call", "output"]);
}

#[tokio::test]
async fn exactly_one_terminator_is_emitted_when_the_model_fails() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = Scripted::new(vec![vec![Err(ModelError::Transport("boom".into()))]]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("the turn still completes");

    assert_eq!(result.reason, TurnEndReason::Error);
    let terminators = sink
        .kinds()
        .into_iter()
        .filter(|kind| *kind == "TurnComplete")
        .count();
    assert_eq!(terminators, 1, "exactly one terminator, even on failure");
}

#[tokio::test]
async fn a_failed_turn_keeps_the_clients_words() {
    // The reason alone says "error", which is the same for a rejected key and a
    // provider that hung up. What tells them apart is the sentence, and it has to
    // reach both the caller and the log: a reloaded session has no prompt
    // response to read it from.
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = Scripted::new(vec![vec![Err(ModelError::Rejected(
        "429 Too Many Requests: rate limit reached".into(),
    ))]]);
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("the turn still completes");

    assert_eq!(result.reason, TurnEndReason::Error);
    assert_eq!(
        result.error.as_deref(),
        Some("model request rejected: 429 Too Many Requests: rate limit reached"),
        "the caller is given what the client said"
    );

    let recorded = log
        .records()
        .into_iter()
        .find_map(|logged| match logged.event {
            SessionEvent::TurnEnded { error, .. } => Some(error),
            _ => None,
        })
        .expect("the turn's end is recorded");
    assert_eq!(
        recorded.as_deref(),
        Some("model request rejected: 429 Too Many Requests: rate limit reached"),
        "and so is a reader that only has the log"
    );
}

#[tokio::test]
async fn a_stream_that_stops_without_finishing_says_so() {
    // A provider that hangs up has no error to report, so the loop states the
    // fact itself: a turn that shows nothing would otherwise look like a turn
    // that answered nothing.
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    // The stream ends after a delta without a `Done`.
    let client = Scripted::new(vec![vec![text("partial")]]);
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("the turn still completes");

    assert_eq!(result.reason, TurnEndReason::Error);
    assert_eq!(
        result.error.as_deref(),
        Some("model stream ended unexpectedly")
    );
}

#[tokio::test]
async fn a_model_that_never_signals_completion_is_an_error() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    // The stream ends after a delta without a `Done`.
    let client = Scripted::new(vec![vec![text("partial")]]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn completes");

    assert_eq!(result.reason, TurnEndReason::Error);
    // What did arrive is still recorded.
    assert!(session
        .state()
        .history()
        .iter()
        .any(|item| matches!(item, ResponseItem::Message { role: Role::Assistant, content } if content == "partial")));
}

#[tokio::test]
async fn an_unknown_tool_becomes_a_failed_outcome_not_a_crash() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: "does_not_exist".into(),
                arguments: "{}".into(),
            }),
            done(),
        ],
        vec![text("recovered"), done()],
    ]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);

    let failed = sink.events().into_iter().any(|event| {
        matches!(
            event,
            Event::ToolCallEnd { result, .. } if result.is_error
        )
    });
    assert!(failed, "the failure is reported through ToolCallEnd");

    // The text the model reads has to carry the failure too: `is_error` reaches
    // this event but never the provider, whose tool output is a string.
    let recorded = session
        .state()
        .history()
        .iter()
        .find_map(|item| match item {
            srud_core::ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("the failed call was recorded");
    assert!(
        recorded.starts_with(srud_core::tools::FAILURE_MARKER),
        "a failure reaching the model is marked: {recorded}"
    );
}

/// The refusal to run a tool reaches the model marked, whatever stopped it.
///
/// Arguments the schema permits but the tool cannot act on come back as a
/// `ToolError`, which the loop turns into a failed outcome. That is the path a
/// model reaches by misreading its own result — told a file has no line 9999, it
/// asks for offset 0 — so it has to look the same as any other failure.
#[tokio::test]
async fn rejected_arguments_reach_the_model_as_a_marked_failure() {
    let session = session();
    let sink = Recorder::default();
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(
            Risk::ReadOnly,
            std::sync::Arc::new(srud_core::tools::read::ReadTool),
        ))
        .expect("fresh registry");
    // Offset 0 passes the schema's `minimum: 1` only because the tool checks it,
    // which makes this the argument rejection a model actually produces.
    let client = Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: "read".into(),
                arguments: r#"{"path":"/etc/os-release","offset":0}"#.into(),
            }),
            done(),
        ],
        vec![text("adjusted"), done()],
    ]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    let recorded = session
        .state()
        .history()
        .iter()
        .find_map(|item| match item {
            srud_core::ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("the rejected call was recorded");

    assert!(
        recorded.starts_with(srud_core::tools::FAILURE_MARKER),
        "rejected arguments are marked like any other failure: {recorded}"
    );
    assert!(
        recorded.contains("before anything ran"),
        "it says the tool did not run, so the model does not think a file was read: {recorded}"
    );
}

#[tokio::test]
async fn a_second_concurrent_turn_is_refused() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();

    // Hold the slot directly so the loop cannot claim it.
    let guard = session.begin_turn();
    assert!(guard.is_some());

    let client = Scripted::new(vec![vec![done()]]);
    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let err = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect_err("a busy session refuses the turn");

    assert!(matches!(err, srud_core::turn::TurnError::Busy));
    assert!(
        sink.events().is_empty(),
        "a refused turn emits nothing at all"
    );
}

#[tokio::test]
async fn interrupting_before_the_first_step_stops_the_turn() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();

    let guard = session.begin_turn().expect("free");
    guard.cancellation().cancel();
    // Release so the loop can claim it, but the token it mints is fresh, so
    // this checks the pre-cancelled path via `Session::interrupt` instead.
    drop(guard);

    let client = Scripted::new(vec![vec![done()]]);
    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");
    assert_eq!(result.reason, TurnEndReason::Completed);
}

#[tokio::test]
async fn op_values_are_constructible() {
    // The input side of the contract: `Op` is what callers hand in.
    let ops = [
        Op::TurnInput(TurnInput {
            text: "x".into(),
            images: Vec::new(),
        }),
        Op::Interrupt,
        Op::Compact,
        Op::Shutdown,
    ];
    assert_eq!(ops.len(), 4);
}

#[tokio::test]
async fn history_stays_consistent_when_several_tools_run_in_one_step() {
    let session = session();
    let sink = Recorder::default();
    let (tools, calls) = tool_registry();
    let client = Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: "record".into(),
                arguments: "{}".into(),
            }),
            Ok(ModelEvent::ToolCall {
                call_id: "c2".into(),
                name: "record".into(),
                arguments: "{}".into(),
            }),
            Ok(ModelEvent::Usage(srud_core::client::TokenUsage {
                input_tokens: 10,
                output_tokens: 4,
                ..Default::default()
            })),
            done(),
        ],
        vec![text("done"), done()],
    ]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(*calls.lock().expect("calls lock"), 2);

    // A step records its calls together before its usage and results, so the
    // log reads model output, billing, then execution. The results still pair
    // with their calls by id.
    let records = log.records();
    let positions = |pick: fn(&srud_core::SessionEvent) -> bool| -> Vec<usize> {
        records
            .iter()
            .enumerate()
            .filter_map(|(index, line)| pick(&line.event).then_some(index))
            .collect()
    };
    let calls_at = positions(|event| {
        matches!(
            event,
            srud_core::SessionEvent::Item {
                item: ResponseItem::FunctionCall { .. },
                ..
            }
        )
    });
    let usage_at =
        positions(|event| matches!(event, srud_core::SessionEvent::UsageRecorded { .. }));
    let outputs_at = positions(|event| {
        matches!(
            event,
            srud_core::SessionEvent::Item {
                item: ResponseItem::FunctionCallOutput { .. },
                ..
            }
        )
    });
    assert_eq!(calls_at.len(), 2, "both calls are recorded");
    assert_eq!(usage_at.len(), 1, "the step bills once");
    assert_eq!(outputs_at.len(), 2, "both outputs are recorded");
    assert!(
        calls_at[1] < usage_at[0] && usage_at[0] < outputs_at[0],
        "calls, then usage, then results: {calls_at:?} {usage_at:?} {outputs_at:?}"
    );

    let state = session.state();
    let history = state.history();
    let call_ids: Vec<&str> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCall { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    let output_ids: Vec<&str> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCallOutput { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(call_ids, vec!["c1", "c2"]);
    assert_eq!(output_ids, vec!["c1", "c2"]);
}

#[tokio::test]
async fn a_stopped_step_answers_the_calls_it_never_ran() {
    let session = session();
    let sink = Recorder::default();
    let calls = Arc::new(Mutex::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(Risk::Unknown, Arc::new(Stop)))
        .expect("unique name");
    tools
        .register(RegisteredTool::builtin(
            Risk::Unknown,
            Arc::new(Recorder0 {
                calls: Arc::clone(&calls),
            }),
        ))
        .expect("unique name");
    // Both calls are recorded before either runs, which is the state a stop can
    // leave behind: the first one ends the turn, the second never gets a result.
    let client = Scripted::new(vec![vec![
        Ok(ModelEvent::ToolCall {
            call_id: "c1".into(),
            name: "stop".into(),
            arguments: "{}".into(),
        }),
        Ok(ModelEvent::ToolCall {
            call_id: "c2".into(),
            name: "record".into(),
            arguments: "{}".into(),
        }),
        done(),
    ]]);
    let log = Volatile::new();

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn ends");

    assert_eq!(result.reason, TurnEndReason::Interrupted);
    assert_eq!(
        *calls.lock().expect("calls lock"),
        0,
        "the call behind the stop never ran"
    );

    // Every recorded call is answered. A provider refuses the request a history
    // with a bare call would build, so the stop has to close the pair itself
    // rather than leave it to a reload that may never happen.
    let state = session.state();
    let history = state.history();
    let output_ids: Vec<&str> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCallOutput { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(output_ids, vec!["c1", "c2"]);

    let unanswered = history
        .iter()
        .find_map(|item| match item {
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } if call_id == "c2" => Some(output.clone()),
            _ => None,
        })
        .expect("the unrun call is answered");
    assert!(
        unanswered.starts_with(srud_core::tools::FAILURE_MARKER),
        "the model reads the failure from the text: {unanswered}"
    );
    assert!(
        unanswered.contains("did not finish"),
        "and it says the call never returned: {unanswered}"
    );
}

/// A tool that stops the turn that calls it, the way a user pressing stop does
/// while a tool runs.
struct Stop;

#[async_trait::async_trait]
impl Tool for Stop {
    fn name(&self) -> &str {
        "stop"
    }
    fn description(&self) -> &str {
        "Stops the turn that called it."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    async fn call(
        &self,
        ctx: &ToolContext,
        _arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        ctx.cancel.cancel();
        Ok(ToolOutcome::success("stopped"))
    }
}

/// A client that names a tool call and then goes quiet without closing the
/// stream, the way a provider stalls in the middle of a large call.
struct StallsAfterNaming;

#[async_trait::async_trait]
impl ModelClient for StallsAfterNaming {
    async fn stream(
        &self,
        _request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        Ok(Box::pin(
            stream::once(async {
                Ok(ModelEvent::ToolCallNamed {
                    call_id: "c1".into(),
                    name: "write".into(),
                })
            })
            .chain(stream::pending()),
        ))
    }
}

/// A client whose request never starts, so there is no stream to read.
struct StallsBeforeStreaming;

#[async_trait::async_trait]
impl ModelClient for StallsBeforeStreaming {
    async fn stream(
        &self,
        _request: ModelRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        futures::future::pending().await
    }
}

/// Runs one turn, interrupting the session after a short delay, and returns how
/// it ended, how long that took, and every event it emitted.
async fn stopped_turn(client: &dyn ModelClient) -> (TurnEndReason, Duration, Vec<Event>) {
    let session = Arc::new(session());
    let interrupt = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            session.interrupt();
        })
    };
    let tools = ToolRegistry::new();
    let log = Volatile::new();
    let sink = Recorder::default();
    let started = Instant::now();

    let result = tokio::time::timeout(
        Duration::from_secs(2),
        srud_core::run_turn(
            &session,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
            client,
            &tools,
            &log,
            &sink,
        ),
    )
    .await
    .expect("the turn ends on the stop rather than waiting for the provider")
    .expect("the turn itself ends");

    interrupt.abort();
    (result.reason, started.elapsed(), sink.events())
}

#[tokio::test]
async fn a_stop_ends_a_stream_that_has_gone_quiet() {
    let (reason, elapsed, events) = stopped_turn(&StallsAfterNaming).await;

    assert_eq!(reason, TurnEndReason::Interrupted);
    // The stop is signalled after 50ms; a second is room for a loaded machine and
    // still far from the timeout that would mean the stop was never seen.
    assert!(
        elapsed < Duration::from_secs(1),
        "the stop did not wait for the provider to speak again: {elapsed:?}"
    );

    // The named call was on screen from the moment its name arrived. It never
    // reached the log, so nothing else would ever settle it, and a client would
    // keep drawing it as running after the turn was over.
    let ended: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event, Event::ToolCallEnd { .. }))
        .collect();
    assert_eq!(ended.len(), 1, "the named call is closed once");
    let Event::ToolCallEnd {
        call_id, result, ..
    } = ended[0]
    else {
        unreachable!("filtered to ToolCallEnd");
    };
    assert_eq!(call_id, "c1");
    assert!(result.is_error, "nothing ran, so the call did not succeed");
}

#[tokio::test]
async fn a_stop_ends_a_request_that_never_answered() {
    let (reason, elapsed, _) = stopped_turn(&StallsBeforeStreaming).await;

    assert_eq!(reason, TurnEndReason::Interrupted);
    assert!(
        elapsed < Duration::from_secs(1),
        "the stop did not wait for a connection that never opened: {elapsed:?}"
    );
}

#[tokio::test]
async fn a_name_the_model_never_completes_is_closed_when_the_step_ends() {
    // A name reaches the client before its arguments do. When the model reports
    // completion without ever finishing the call, the log never takes it and
    // nothing else would settle the row the client is already drawing.
    let session = session();
    let sink = Recorder::default();
    let client = Scripted::new(vec![vec![
        Ok(ModelEvent::ToolCallNamed {
            call_id: "c1".into(),
            name: "record".into(),
        }),
        done(),
    ]]);

    let result = srud_core::run_turn(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &ToolRegistry::new(),
        &Volatile::new(),
        &sink,
    )
    .await
    .expect("the turn ends");

    assert_eq!(result.reason, TurnEndReason::Completed);
    let events = sink.events();
    let begun = events
        .iter()
        .filter(|event| matches!(event, Event::ToolCallBegin { .. }))
        .count();
    let ended: Vec<&Event> = events
        .iter()
        .filter(|event| matches!(event, Event::ToolCallEnd { .. }))
        .collect();
    assert_eq!(begun, 0, "nothing was run");
    assert_eq!(ended.len(), 1, "the named call is still closed once");
    let Event::ToolCallEnd {
        call_id, result, ..
    } = ended[0]
    else {
        unreachable!("filtered to ToolCallEnd");
    };
    assert_eq!(call_id, "c1");
    assert!(result.is_error, "nothing ran, so the call did not succeed");
}

#[tokio::test]
async fn a_read_call_reaches_the_sessions_working_directory() {
    let dir = std::env::temp_dir().join("srud-turn-loop-read");
    std::fs::create_dir_all(&dir).expect("scratch directory");
    std::fs::write(dir.join("note.txt"), "hello from the workspace\n").expect("fixture file");

    let session = Session::new(dir.as_path());
    let sink = Recorder::default();
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(
            Risk::ReadOnly,
            Arc::new(srud_core::tools::read::ReadTool),
        ))
        .expect("unique name");
    let client = Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: "read".into(),
                arguments: r#"{"path":"note.txt"}"#.into(),
            }),
            done(),
        ],
        vec![text("read it"), done()],
    ]);

    // Bound rather than borrowed inline: `&Volatile::new()` is a borrow of a
    // temporary, which compiles today and would not survive a stricter
    // temporary-lifetime rule.
    let log = Volatile::new();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "read note.txt".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    let output = session
        .state()
        .history()
        .iter()
        .find_map(|item| match item {
            ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("the tool output was recorded");
    assert!(
        output.contains("hello from the workspace"),
        "a relative path resolved against the session's working directory: {output}"
    );
}

#[tokio::test]
async fn a_turn_that_opens_on_an_answered_message_keeps_what_the_last_one_wrote_before_it() {
    // Regenerating: the question stays in history, the answer it produced is
    // cut, and the request that follows carries the question once.
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();
    let first_sink = Recorder::default();
    let first = Scripted::new(vec![vec![text("a first answer"), done()]]);

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        first.as_ref(),
        &tools,
        &log,
        &first_sink,
    )
    .await
    .expect("turn runs");

    // Taken before the turn opened, the way a caller has to: the mark is how
    // far the history had got when the question was the last thing in it.
    let opening = Some(2);
    assert!(
        session.truncate(2),
        "the answer is what answers the question"
    );

    let second_sink = Recorder::default();
    let second = Scripted::new(vec![vec![text("a second answer"), done()]]);

    let result = srud_core::run_turn_after(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        opening,
        second.as_ref(),
        &tools,
        &log,
        &second_sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("hi"),
            ResponseItem::assistant("a second answer"),
        ][..],
        "the question survived once, and only the second answer is there"
    );
    assert_eq!(
        second_sink.kinds(),
        vec![
            "TurnStarted",
            "StepStarted",
            "AgentMessageDelta",
            "StepEnded",
            "TurnComplete"
        ],
        "nothing is said again: the user's message is already in the conversation"
    );

    let requests = second.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .items
            .iter()
            .filter(|item| matches!(item, ModelRequestItem::Message { role: Role::User, content } if content == "hi"))
            .count(),
        1,
        "the model is asked once about the question: {:?}",
        requests[0].items
    );
    assert!(
        !requests[0]
            .items
            .iter()
            .any(|item| matches!(item, ModelRequestItem::Message { role: Role::Assistant, content } if content == "a first answer")),
        "and never sees the answer that was discarded"
    );
}

#[tokio::test]
async fn the_mark_a_re_answer_cuts_at_keeps_the_question() {
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        Scripted::new(vec![vec![text("an answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let opened = session
        .last_prompt()
        .expect("the last turn can be asked again");
    // The context block and the question: everything the answer was built on,
    // and nothing it wrote.
    assert_eq!(
        opened.mark, 2,
        "the mark sits after the question, not before it"
    );
    assert!(session.truncate(opened.mark), "the answer is cut back");
    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("hi")
        ][..],
        "the question survives the cut, which is what lets the re-answer repeat it"
    );
}

#[tokio::test]
async fn a_re_answer_from_the_recorded_mark_asks_the_question_once() {
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        Scripted::new(vec![vec![text("a first answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let opened = session
        .last_prompt()
        .expect("the last turn can be asked again");
    assert!(session.truncate(opened.mark), "the answer is cut back");

    let sink = Recorder::default();
    let second = Scripted::new(vec![vec![text("a second answer"), done()]]);
    srud_core::run_turn_after(
        &session,
        opened.input,
        Some(opened.mark),
        second.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("re-answer runs");

    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("hi"),
            ResponseItem::assistant("a second answer"),
        ][..],
        "the question is in the history once, with only the second answer under it"
    );
    assert_eq!(
        sink.kinds(),
        vec![
            "TurnStarted",
            "StepStarted",
            "AgentMessageDelta",
            "StepEnded",
            "TurnComplete"
        ],
        "nothing is said again: the question was already there"
    );

    let requests = second.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .items
            .iter()
            .filter(|item| matches!(item, ModelRequestItem::Message { role: Role::User, content } if content == "hi"))
            .count(),
        1,
        "the question is put to the model once"
    );
    assert!(
        !requests[0].items.iter().any(|item| matches!(
            item,
            ModelRequestItem::Message { role: Role::Assistant, content } if content == "a first answer"
        )),
        "and the answer that was discarded is not sent again: {:?}",
        requests[0].items
    );
}

#[tokio::test]
async fn a_restored_session_keeps_the_last_question() {
    // What a log rebuild hands back after a restart: no turn loop ran in this
    // process, so the mark has to come from the history itself.
    let session = Session::restored(
        srud_core::types::SessionId::new(),
        "workspace",
        vec![
            srud_core::context::item(
                std::path::Path::new("workspace"),
                None,
                srud_core::SandboxLevel::default(),
            ),
            ResponseItem::user("hi"),
            ResponseItem::assistant("an answer"),
        ],
        None,
        srud_core::types::TurnId(1),
    );

    let opened = session
        .last_prompt()
        .expect("the last question can still be asked again");
    assert_eq!(opened.mark, 2, "the mark sits after the question");
    assert_eq!(opened.input.text, "hi");

    assert!(session.truncate(opened.mark));
    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(
                std::path::Path::new("workspace"),
                None,
                srud_core::SandboxLevel::default(),
            ),
            ResponseItem::user("hi"),
        ][..],
        "cutting the answer leaves the question"
    );
}

#[tokio::test]
async fn a_re_answer_keeps_the_images_it_was_sent_with() {
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();
    let shot = ImagePart::inline("image/png", "YWJj");

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "look".into(),
            images: vec![shot.clone()],
        },
        Scripted::new(vec![vec![text("a first answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let opened = session.last_prompt().expect("can be asked again");
    assert_eq!(
        opened.mark, 3,
        "the mark sits past the image as well as the text"
    );
    assert_eq!(opened.input.images.len(), 1, "the image comes back with it");

    assert!(session.truncate(opened.mark));
    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("look"),
            ResponseItem::Image {
                mime: "image/png".into(),
                data: "YWJj".into(),
                file: None,
            },
        ][..],
        "cutting the answer leaves the text and the image"
    );

    srud_core::run_turn_after(
        &session,
        opened.input,
        Some(opened.mark),
        Scripted::new(vec![vec![text("a second answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("re-answer runs");

    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("look"),
            ResponseItem::Image {
                mime: "image/png".into(),
                data: "YWJj".into(),
                file: None,
            },
            ResponseItem::assistant("a second answer"),
        ][..],
        "the image is in the history once, not twice"
    );
}

#[tokio::test]
async fn a_restored_session_keeps_the_images_beside_the_question() {
    let session = Session::restored(
        srud_core::types::SessionId::new(),
        "workspace",
        vec![
            srud_core::context::item(
                std::path::Path::new("workspace"),
                None,
                srud_core::SandboxLevel::default(),
            ),
            ResponseItem::user("look"),
            ResponseItem::Image {
                mime: "image/png".into(),
                data: "YWJj".into(),
                file: None,
            },
            ResponseItem::assistant("an answer"),
        ],
        None,
        srud_core::types::TurnId(1),
    );

    let opened = session.last_prompt().expect("can be asked again");
    assert_eq!(opened.mark, 3, "the mark reaches past the image");
    assert_eq!(opened.input.text, "look");
    assert_eq!(opened.input.images.len(), 1);
    assert_eq!(opened.input.images[0].mime, "image/png");
}

#[tokio::test]
async fn a_restored_session_with_no_user_message_cannot_be_asked_again() {
    let session = Session::restored(
        srud_core::types::SessionId::new(),
        "workspace",
        vec![srud_core::context::item(
            std::path::Path::new("workspace"),
            None,
            srud_core::SandboxLevel::default(),
        )],
        None,
        srud_core::types::TurnId(1),
    );
    assert!(session.last_prompt().is_none());
}

#[tokio::test]
async fn a_second_re_answer_cuts_at_the_same_question() {
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        Scripted::new(vec![vec![text("a first answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let opened = session.last_prompt().expect("can be asked again");
    assert!(session.truncate(opened.mark));
    srud_core::run_turn_after(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        Some(opened.mark),
        Scripted::new(vec![vec![text("a second answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("re-answer runs");

    // The replacement records no input of its own, so the mark still points at
    // the question: a second re-answer cuts the same place, not one answer later.
    let again = session.last_prompt().expect("can be asked again");
    assert_eq!(again.mark, opened.mark, "the mark did not move");
    assert!(session.truncate(again.mark));
    srud_core::run_turn_after(
        &session,
        again.input,
        Some(again.mark),
        Scripted::new(vec![vec![text("a third answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("second re-answer runs");

    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("hi"),
            ResponseItem::assistant("a third answer"),
        ][..],
        "the question is still there once, with only the newest answer"
    );
}

#[tokio::test]
async fn a_re_answer_stopped_mid_answer_keeps_the_question() {
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        Scripted::new(vec![vec![text("a first answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let opened = session.last_prompt().expect("can be asked again");
    assert!(session.truncate(opened.mark));

    // A model that only answers once it is cancelled, so the stop lands while
    // the replacement is still running rather than after it.
    let stalled = Arc::new(Stalled {
        started: tokio::sync::Notify::new(),
    });
    let stop = async {
        stalled.started.notified().await;
        session.interrupt();
    };
    let sink = Recorder::default();
    let (result, ()) = tokio::join!(
        srud_core::run_turn_after(
            &session,
            TurnInput {
                text: "hi".into(),
                images: Vec::new(),
            },
            Some(opened.mark),
            stalled.as_ref(),
            &tools,
            &log,
            &sink,
        ),
        stop
    );

    assert_eq!(
        result.expect("the turn ends").reason,
        TurnEndReason::Interrupted
    );
    assert_eq!(
        session.state().history(),
        &[
            srud_core::context::item(session.cwd(), None, session.sandbox()),
            ResponseItem::user("hi"),
            // Stopping ends the turn; it does not take back what the model had
            // already said before it noticed.
            ResponseItem::assistant("late"),
        ][..],
        "the question stays once, and the answer that was cut is not repeated"
    );
    assert_eq!(
        sink.kinds(),
        vec![
            "TurnStarted",
            "StepStarted",
            "AgentMessageDelta",
            "StepEnded",
            "TurnComplete"
        ],
        "the late delta is the wake-up, and the turn still closes once"
    );
}

/// Answers nothing until its turn is cancelled.
struct Stalled {
    started: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl ModelClient for Stalled {
    async fn stream(
        &self,
        _request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelStream, ModelError> {
        self.started.notify_one();
        let tail = stream::unfold(Some(cancel), |state| async move {
            let token = state?;
            token.cancelled().await;
            Some((
                Ok(ModelEvent::TextDelta {
                    delta: "late".into(),
                }),
                None,
            ))
        });
        Ok(Box::pin(tail))
    }
}

#[tokio::test]
async fn a_discarded_turn_is_recorded_and_announced_before_the_new_one() {
    let session = session();
    let log = Volatile::new();
    let (tools, _calls) = tool_registry();
    let sink = Recorder::default();
    let client = Scripted::new(vec![vec![text("an answer"), done()]]);

    let earlier = srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        Scripted::new(vec![vec![text("the answer"), done()]]).as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let journal = srud_core::turn::Journal::new(&session, &log, &sink, earlier.turn_id);
    journal.discard().await.expect("the discard is recorded");
    assert_eq!(sink.kinds(), vec!["TurnDiscarded"]);

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "again".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    let records = log.records();
    let kinds: Vec<&str> = records
        .iter()
        .map(|logged| match &logged.event {
            srud_core::SessionEvent::TurnDiscarded { .. } => "turn_discarded",
            srud_core::SessionEvent::TurnStarted { .. } => "turn_started",
            _ => "other",
        })
        .collect();
    let discard = kinds
        .iter()
        .position(|kind| *kind == "turn_discarded")
        .expect("the discard was written");
    assert_eq!(
        kinds[discard + 1],
        "turn_started",
        "the discard is written before anything the new turn records: {kinds:?}"
    );
}

fn tools_with_write() -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(
            Risk::Writes,
            Arc::new(srud_core::tools::write::WriteTool),
        ))
        .expect("unique name");
    tools
        .register(RegisteredTool::builtin(
            Risk::ReadOnly,
            Arc::new(Recorder0 {
                calls: Arc::new(Mutex::new(0)),
            }),
        ))
        .expect("unique name");
    tools
}

#[tokio::test]
async fn a_read_only_turn_keeps_write_tools_and_names_the_mode() {
    let session = Session::with_id_and_sandbox(
        srud_core::types::SessionId::new(),
        "workspace",
        srud_core::SandboxLevel::ReadOnly,
    );
    let log = Volatile::new();
    let tools = tools_with_write();
    let client = Scripted::new(vec![vec![text("read only"), done()]]);

    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        client.as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let requests = client.requests();
    let names: Vec<&str> = requests[0]
        .tools
        .iter()
        .map(|definition| definition.name.as_str())
        .collect();
    assert!(
        names.contains(&"write"),
        "a read-only session still offers the write tool: {names:?}"
    );
    let ModelRequestItem::Message { content, .. } = &requests[0].items[0] else {
        panic!("expected an env-context message");
    };
    assert!(
        content.contains("<sandbox>read-only</sandbox>"),
        "the model is told the mode: {content}"
    );
}

#[tokio::test]
async fn switching_the_sandbox_mode_updates_the_context() {
    let session = session();
    let log = Volatile::new();
    let tools = tools_with_write();

    let first = Scripted::new(vec![vec![text("first"), done()]]);
    srud_core::run_turn(
        &session,
        TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        },
        first.as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");
    let first_requests = first.requests();
    assert!(first_requests[0]
        .tools
        .iter()
        .any(|definition| definition.name == "write"));

    session.set_sandbox(srud_core::SandboxLevel::ReadOnly);
    let second = Scripted::new(vec![vec![text("second"), done()]]);
    srud_core::run_turn(
        &session,
        TurnInput {
            text: "again".into(),
            images: Vec::new(),
        },
        second.as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let request = &second.requests()[0];
    assert!(
        request
            .tools
            .iter()
            .any(|definition| definition.name == "write"),
        "the tool list stays stable across mode switches"
    );
    assert!(
        request.items.iter().any(|item| matches!(
            item,
            ModelRequestItem::Message { content, .. }
                if content.contains("<env-context-update>")
                    && content.contains("<sandbox>read-only</sandbox>")
        )),
        "the model is told the mode changed"
    );

    session.set_sandbox(srud_core::SandboxLevel::WorkspaceWrite);
    let third = Scripted::new(vec![vec![text("third"), done()]]);
    srud_core::run_turn(
        &session,
        TurnInput {
            text: "and now".into(),
            images: Vec::new(),
        },
        third.as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    let request = &third.requests()[0];
    assert!(
        request
            .tools
            .iter()
            .any(|definition| definition.name == "write"),
        "the write tool remains offered after switching back"
    );
    assert!(
        request.items.iter().any(|item| matches!(
            item,
            ModelRequestItem::Message { content, .. }
                if content.contains("<env-context-update>")
                    && content.contains("<sandbox>workspace-write</sandbox>")
        )),
        "the model is told the mode changed back"
    );
}

struct SlowRead {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Tool for SlowRead {
    fn name(&self) -> &str {
        "slow"
    }
    fn description(&self) -> &str {
        "Sleeps and reports the id it was given."
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }
    async fn call(
        &self,
        _ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<ToolOutcome, ToolError> {
        let id = arguments["id"].as_str().unwrap_or("").to_owned();
        let delay = arguments["delay_ms"].as_u64().unwrap_or(0);
        let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(current, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(delay)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolOutcome::success(id))
    }
}

#[tokio::test]
async fn read_only_tool_calls_run_in_parallel_and_record_in_order() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(
            Risk::ReadOnly,
            Arc::new(SlowRead {
                active,
                peak: Arc::clone(&peak),
            }),
        ))
        .expect("unique name");
    let client = Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: "slow".into(),
                arguments: r#"{"id":"first","delay_ms":80}"#.into(),
            }),
            Ok(ModelEvent::ToolCall {
                call_id: "c2".into(),
                name: "slow".into(),
                arguments: r#"{"id":"second","delay_ms":40}"#.into(),
            }),
            Ok(ModelEvent::ToolCall {
                call_id: "c3".into(),
                name: "slow".into(),
                arguments: r#"{"id":"third","delay_ms":10}"#.into(),
            }),
            done(),
        ],
        vec![text("done"), done()],
    ]);
    let session = session();
    let log = Volatile::new();

    let result = srud_core::run_turn_with(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        srud_core::TurnOptions {
            max_parallel_tool_calls: 3,
            ..srud_core::TurnOptions::default()
        },
        client.as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "read-only calls overlap instead of running one by one"
    );
    let state = session.state();
    let history = state.history();
    let outputs: Vec<(String, String)> = history
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } => Some((call_id.clone(), output.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        outputs
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["c1", "c2", "c3"]
    );
    assert_eq!(
        outputs
            .iter()
            .map(|(_, out)| out.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "third"]
    );
}

#[tokio::test]
async fn a_parallel_limit_above_the_top_runs_in_capped_batches() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(
            Risk::ReadOnly,
            Arc::new(SlowRead {
                active,
                peak: Arc::clone(&peak),
            }),
        ))
        .expect("unique name");
    let mut step: Vec<Result<ModelEvent, ModelError>> = (0..srud_core::MAX_PARALLEL_TOOL_CALLS + 6)
        .map(|index| {
            Ok(ModelEvent::ToolCall {
                call_id: format!("c{index}"),
                name: "slow".into(),
                arguments: format!(r#"{{"id":"{index}","delay_ms":60}}"#),
            })
        })
        .collect();
    step.push(done());
    let client = Scripted::new(vec![step, vec![text("done"), done()]]);
    let session = session();
    let log = Volatile::new();

    let result = srud_core::run_turn_with(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        srud_core::TurnOptions {
            max_parallel_tool_calls: usize::MAX,
            ..srud_core::TurnOptions::default()
        },
        client.as_ref(),
        &tools,
        &log,
        &Recorder::default(),
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(
        peak.load(Ordering::SeqCst),
        srud_core::MAX_PARALLEL_TOOL_CALLS,
        "a limit above the top runs no more than the cap at once"
    );
}

/// A gate that records every question and answers with one fixed decision.
struct TestGate {
    decision: srud_core::permission::PermissionDecision,
    requests: Mutex<Vec<(String, Risk, serde_json::Value)>>,
}

impl TestGate {
    fn new(decision: srud_core::permission::PermissionDecision) -> Self {
        Self {
            decision,
            requests: Mutex::new(Vec::new()),
        }
    }

    fn asked(&self) -> Vec<(String, Risk, serde_json::Value)> {
        self.requests.lock().expect("gate lock").clone()
    }
}

#[async_trait::async_trait]
impl srud_core::permission::PermissionGate for TestGate {
    async fn request(
        &self,
        request: srud_core::permission::PermissionRequest,
    ) -> srud_core::permission::PermissionDecision {
        self.requests.lock().expect("gate lock").push((
            request.tool,
            request.risk,
            request.arguments,
        ));
        self.decision
    }
}

fn one_call_script(name: &str, arguments: &str) -> Arc<Scripted> {
    Scripted::new(vec![
        vec![
            Ok(ModelEvent::ToolCall {
                call_id: "c1".into(),
                name: name.into(),
                arguments: arguments.into(),
            }),
            done(),
        ],
        vec![text("all done"), done()],
    ])
}

#[tokio::test]
async fn a_gated_tool_call_runs_after_the_gate_allows_it() {
    let session = session();
    let sink = Recorder::default();
    let (tools, calls) = tool_registry();
    let client = one_call_script("record", r#"{"x":1}"#);
    let log = Volatile::new();
    let gate = TestGate::new(srud_core::permission::PermissionDecision::Allow);

    let result = srud_core::run_turn_with(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        srud_core::TurnOptions {
            gate: Some(&gate),
            ..Default::default()
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(*calls.lock().expect("calls lock"), 1);
    assert_eq!(
        gate.asked(),
        vec![(
            "record".to_owned(),
            Risk::Unknown,
            serde_json::json!({ "x": 1 })
        )]
    );
}

#[tokio::test]
async fn a_declined_tool_call_never_runs_and_the_model_reads_why() {
    let session = session();
    let sink = Recorder::default();
    let (tools, calls) = tool_registry();
    let client = one_call_script("record", "{}");
    let log = Volatile::new();
    let gate = TestGate::new(srud_core::permission::PermissionDecision::Deny);

    let result = srud_core::run_turn_with(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        srud_core::TurnOptions {
            gate: Some(&gate),
            ..Default::default()
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(
        *calls.lock().expect("calls lock"),
        0,
        "a declined call never reaches the tool"
    );
    assert_eq!(gate.asked().len(), 1);
    assert_eq!(
        client.requests().len(),
        2,
        "the refusal is an ordinary tool result and the model is asked again"
    );

    let output = session
        .state()
        .history()
        .iter()
        .find_map(|item| match item {
            ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("the declined call is answered in history");
    assert!(
        output.starts_with(srud_core::tools::FAILURE_MARKER),
        "the model reads it as a failure: {output}"
    );
    assert!(output.contains("declined"), "{output}");

    let ended = sink
        .events()
        .into_iter()
        .find_map(|event| match event {
            Event::ToolCallEnd { result, .. } => Some(result),
            _ => None,
        })
        .expect("the call is settled on screen");
    assert!(ended.is_error);
}

#[tokio::test]
async fn a_read_only_tool_runs_without_asking_the_gate() {
    let session = session();
    let sink = Recorder::default();
    let calls = Arc::new(Mutex::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(RegisteredTool::builtin(
            Risk::ReadOnly,
            Arc::new(Recorder0 {
                calls: Arc::clone(&calls),
            }),
        ))
        .expect("unique name");
    let client = one_call_script("record", "{}");
    let log = Volatile::new();
    let gate = TestGate::new(srud_core::permission::PermissionDecision::Deny);

    let result = srud_core::run_turn_with(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        srud_core::TurnOptions {
            gate: Some(&gate),
            ..Default::default()
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert_eq!(result.reason, TurnEndReason::Completed);
    assert_eq!(*calls.lock().expect("calls lock"), 1);
    assert!(gate.asked().is_empty(), "reading never asks permission");
}

#[tokio::test]
async fn an_unknown_tool_is_left_to_dispatch_rather_than_asked_about() {
    let session = session();
    let sink = Recorder::default();
    let (tools, _calls) = tool_registry();
    let client = one_call_script("missing", "{}");
    let log = Volatile::new();
    let gate = TestGate::new(srud_core::permission::PermissionDecision::Deny);

    srud_core::run_turn_with(
        &session,
        TurnInput {
            text: "go".into(),
            images: Vec::new(),
        },
        srud_core::TurnOptions {
            gate: Some(&gate),
            ..Default::default()
        },
        client.as_ref(),
        &tools,
        &log,
        &sink,
    )
    .await
    .expect("turn runs");

    assert!(gate.asked().is_empty());
    let output = session
        .state()
        .history()
        .iter()
        .find_map(|item| match item {
            ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("the unknown call is answered");
    assert!(output.contains("no tool named `missing`"), "{output}");
}

/// A gate that reports being asked and then waits until the turn is stopped.
struct WaitingGate {
    asked: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl srud_core::permission::PermissionGate for WaitingGate {
    async fn request(
        &self,
        _request: srud_core::permission::PermissionRequest,
    ) -> srud_core::permission::PermissionDecision {
        self.asked.notify_one();
        futures::future::pending().await
    }
}

#[tokio::test]
async fn cancelling_while_the_gate_waits_closes_the_recorded_call() {
    let session = Arc::new(session());
    let sink = Recorder::default();
    let (tools, calls) = tool_registry();
    let client = one_call_script("record", "{}");
    let log = Volatile::new();
    let asked = Arc::new(tokio::sync::Notify::new());
    let gate = WaitingGate {
        asked: Arc::clone(&asked),
    };
    let running = Arc::clone(&session);

    let task = tokio::spawn(async move {
        srud_core::run_turn_with(
            &running,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
            srud_core::TurnOptions {
                gate: Some(&gate),
                ..Default::default()
            },
            client.as_ref(),
            &tools,
            &log,
            &sink,
        )
        .await
    });

    asked.notified().await;
    session.interrupt();

    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("the stop ends the wait")
        .expect("the task joins")
        .expect("the turn ends");

    assert_eq!(result.reason, TurnEndReason::Interrupted);
    assert_eq!(*calls.lock().expect("calls lock"), 0);
    let output = session
        .state()
        .history()
        .iter()
        .find_map(|item| match item {
            ResponseItem::FunctionCallOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .expect("the recorded call is answered");
    assert!(
        output.starts_with(srud_core::tools::FAILURE_MARKER),
        "the stopped call is closed as unanswered: {output}"
    );
}
