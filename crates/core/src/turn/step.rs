use std::time::Instant;

use futures::StreamExt;

use crate::client::{ModelClient, ModelError, ModelEvent, ModelRequest, TokenUsage};
use crate::permission::{PermissionDecision, PermissionGate, PermissionRequest};
use crate::session_event::{MessageId, StepTiming};
use crate::session_log::RecordError;
use crate::session_store::unanswered_text;
use crate::tools::{failure_text, Risk, ToolContext, ToolError, ToolOutcome, ToolRegistry};
use crate::types::{Event, ResponseItem, Role, TurnEndReason};

use super::{Journal, TurnFailure};

/// How one model round-trip ended.
pub(super) enum StepOutcome {
    /// The model produced no tool calls, so nothing is outstanding.
    Finished,
    /// Tool output was recorded and another request is owed.
    NeedsFollowUp,
}

/// When the tokens of one step arrived, measured from the step's start.
///
/// Nothing else in the log says when an answer began: a record is stamped when
/// it is written, and a message is written only once its stream ends. The ends
/// of the stream are noted here as they happen and recorded with the step's
/// close.
pub(super) struct TokenTiming {
    started: Instant,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl TokenTiming {
    /// Starts the clock, before the request is built.
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            first: None,
            last: None,
        }
    }

    /// Notes one token of the answer: its text, its reasoning, or a tool's name.
    fn token(&mut self) {
        let now = Instant::now();
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// Notes a tool call, which arrives complete.
    ///
    /// It closes the step's output: a call carries arguments the model has
    /// finished producing, so the moment it arrives is the moment the last token
    /// of that output did. The call's name already opened the output when the
    /// stream named it.
    fn trail(&mut self) {
        if self.first.is_some() {
            self.last = Some(Instant::now());
        }
    }

    /// The two spans, or `None` when no token arrived at all.
    pub(super) fn finish(&self) -> Option<StepTiming> {
        let first = self.first?;
        let last = self.last?;
        Some(StepTiming {
            first_token_ms: millis(first.duration_since(self.started)),
            decode_ms: millis(last.duration_since(first)),
        })
    }
}

/// Milliseconds in a duration, saturating at the type's limit.
fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// What a step's tool calls run under.
#[derive(Clone, Copy)]
pub(super) struct StepPolicy<'a> {
    /// The boundary every tool call in the step runs under.
    pub(super) sandbox: &'a srud_sandbox::SandboxPolicy,
    /// How many read-only tool calls may run at the same time.
    pub(super) max_parallel_tool_calls: usize,
    /// Asked before a call that is not read-only.
    pub(super) gate: Option<&'a dyn PermissionGate>,
}

/// Runs one request/response round-trip, executing any tools it asked for.
pub(super) async fn run_step(
    journal: &Journal<'_>,
    client: &dyn ModelClient,
    tools: &ToolRegistry,
    cancel: &tokio_util::sync::CancellationToken,
    request: ModelRequest,
    policy: StepPolicy<'_>,
    timing: &mut TokenTiming,
) -> Result<StepOutcome, TurnFailure> {
    let sandbox = policy.sandbox;
    let max_parallel_tool_calls = policy.max_parallel_tool_calls;
    // The wait for the provider's first byte is raced too: a connection that
    // never answers would otherwise hold the stop until the request times out,
    // and no timeout is set.
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TurnFailure::silent(TurnEndReason::Interrupted)),
        started = client.stream(request, cancel.clone()) => match started {
            Ok(stream) => stream,
            // The request never started: a rejected key, an exhausted quota, or a
            // provider that refused it. Its words are the only thing that tells
            // those apart.
            Err(error) => return Err(TurnFailure::reported(&error)),
        },
    };

    // One id per message, minted before the first chunk of it. Every chunk of this
    // message repeats it, so a consumer can tell where one message ends and the
    // next begins — which it cannot do from the text alone, since a delta carries
    // no boundary.
    let message_id = MessageId::new();
    // Reasoning is a separate message: it arrives as its own stream and a client
    // renders it apart from the answer, so sharing an id would group two things
    // the consumer already distinguishes.
    let thought_id = MessageId::new();

    // Accumulated so one recorded item closes the assistant message however
    // many chunks it arrived in.
    let mut message = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<PendingToolCall> = Vec::new();
    // Every call the model named, whole or not. A call reaches the client as soon
    // as its name does, which is before the arguments are complete, so a step that
    // ends early has calls on screen that never made it into the log.
    let mut announced: Vec<(String, String)> = Vec::new();
    // The last report wins: a provider that repeats usage across chunks should
    // be read at its final word, the same as any other aggregate.
    let mut usage: Option<TokenUsage> = None;

    loop {
        if cancel.is_cancelled() {
            // The calls named so far reached the client as pending ones, and none
            // will be recorded: a step stopped mid-stream never gets to the
            // recording it does after the stream ends. They are closed here so the
            // client does not keep showing a call that the log never took.
            close_announced(journal, &announced);
            // The partial message is flushed either way — a turn that was cut off
            // still said something, and the log should hold it. A refused flush
            // does not change why the turn is ending, and reporting it here would
            // report the interruption as something else.
            let _ = flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await;
            flush_usage(journal, usage, timing.finish()).await;
            return Err(TurnFailure::silent(TurnEndReason::Interrupted));
        }

        // The token is raced against the next chunk rather than the chunk being
        // awaited alone: a provider that has gone quiet without closing the stream
        // leaves `next` pending, and a stop pressed then would wait for the
        // provider to speak again — which reads as a stop button that does nothing.
        // The stream is polled first, so a chunk that has already arrived is kept:
        // stopping ends the turn, it does not take back what was already said.
        let next = tokio::select! {
            biased;
            next = stream.next() => next,
            () = cancel.cancelled() => continue,
        };

        let Some(item) = next else {
            // The provider went away without signalling completion. The calls it
            // named are as unrecorded as they are after a stop, and a client left
            // with them pending reads the turn as still running.
            close_announced(journal, &announced);
            let _ = flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await;
            flush_usage(journal, usage, timing.finish()).await;
            return Err(TurnFailure::reported(&ModelError::Truncated));
        };

        let event = match item {
            Ok(event) => event,
            Err(error) => {
                close_announced(journal, &announced);
                let _ =
                    flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await;
                flush_usage(journal, usage, timing.finish()).await;
                return Err(TurnFailure::reported(&error));
            }
        };

        match event {
            ModelEvent::TextDelta { delta } => {
                timing.token();
                message.push_str(&delta);
                journal.sink().emit(Event::AgentMessageDelta {
                    message_id: Some(message_id.clone()),
                    delta,
                });
            }
            ModelEvent::ThoughtDelta { delta } => {
                timing.token();
                reasoning.push_str(&delta);
                journal.sink().emit(Event::AgentThoughtDelta {
                    message_id: Some(thought_id.clone()),
                    delta,
                });
            }
            ModelEvent::ToolCallNamed { call_id, name } => {
                // A tool's name is the first token of a call: it arrives before
                // the arguments do, so a step that only calls a tool still has a
                // moment to start from.
                timing.token();
                if !announced.iter().any(|(known, _)| known == &call_id) {
                    announced.push((call_id.clone(), name.clone()));
                }
                journal.sink().emit(Event::ToolCallNamed { call_id, name });
            }
            ModelEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                timing.trail();
                tool_calls.push(PendingToolCall {
                    call_id,
                    name,
                    arguments,
                });
            }
            ModelEvent::Usage(reported) => usage = Some(reported),
            ModelEvent::Done => break,
        }
    }

    // Not ignored here, unlike the interrupted and errored paths above: this is the
    // turn's own output, and a log that refused it means the model answered into
    // nothing. Continuing would leave the turn looking answered on the wire and
    // unfinished in the log.
    if let Err(err) = flush_assistant(journal, &message_id, &thought_id, &message, &reasoning).await
    {
        // Nothing was recorded, so nothing is answered in the log; the calls the
        // client was shown still have to be closed, or the turn ends with them
        // drawn as running.
        close_announced(journal, &announced);
        return Err(TurnFailure::reported(&err));
    }

    if tool_calls.is_empty() {
        // A name the model never followed with a whole call reached the client but
        // never the log, so nothing else would ever settle it.
        close_announced(journal, &announced);
        flush_usage(journal, usage, timing.finish()).await;
        return Ok(StepOutcome::Finished);
    }

    // Record every call this response produced before its cost, so the log
    // reads in the order the step happened: model output, then billing, then
    // execution.
    let mut recorded = Vec::with_capacity(tool_calls.len());
    for call in tool_calls {
        let arguments: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or(serde_json::Value::Null);
        if let Err(err) = record_tool_call(journal, &call, &arguments).await {
            // The calls before this one are in the history without an output, and
            // the names still announced will never be recorded. The first shape is
            // what a provider refuses, the second is what a client draws forever,
            // so both are closed before the turn reports the failure.
            record_unanswered(journal, recorded.into_iter().map(|(call, _)| call)).await;
            close_announced(journal, &announced);
            return Err(TurnFailure::reported(&err));
        }
        // The log has it now: closing it here would answer a call that is about to
        // run. What stays in `announced` is therefore exactly what the log lacks.
        announced.retain(|(known, _)| known != &call.call_id);
        recorded.push((call, arguments));
    }
    // Names the model never completed are still on screen and will never be
    // recorded, since only a whole call reaches the log.
    close_announced(journal, &announced);
    flush_usage(journal, usage, timing.finish()).await;

    let limit = max_parallel_tool_calls.clamp(1, super::MAX_PARALLEL_TOOL_CALLS);
    let mut unrun = recorded.into_iter().peekable();
    while let Some((call, arguments)) = unrun.next() {
        if cancel.is_cancelled() {
            // Neither this call nor the ones behind it will run, and all of them
            // are already in the history. A provider refuses a request that
            // carries a call with no output, so a stop has to close the log the
            // same way a crash repair does — otherwise the next turn cannot be
            // sent at all.
            record_unanswered(
                journal,
                std::iter::once(call).chain(unrun.map(|(call, _)| call)),
            )
            .await;
            return Err(TurnFailure::silent(TurnEndReason::Interrupted));
        }
        // A gate only answers for a call that is not read-only, so a declined
        // or cancelled answer concerns this call alone; the batch that follows
        // holds read-only calls and never asks.
        let denied = match gate_decision(tools, &call, &arguments, policy.gate, cancel).await {
            GateOutcome::Allowed => None,
            GateOutcome::Declined => Some(declined_outcome()),
            GateOutcome::Cancelled => {
                // Closed like a stop between calls: the call and the ones
                // behind it are already in the history and none of them ran.
                record_unanswered(
                    journal,
                    std::iter::once(call).chain(unrun.map(|(call, _)| call)),
                )
                .await;
                return Err(TurnFailure::silent(TurnEndReason::Interrupted));
            }
        };

        let outcomes = if let Some(outcome) = denied {
            vec![(call, outcome)]
        } else {
            // Only consecutive read-only calls share a batch: they observe the
            // session without changing it, so running them together cannot make
            // one call's output depend on another's timing. Everything else runs
            // alone.
            let mut batch = vec![(call, arguments)];
            if is_concurrency_safe(tools, &batch[0].0.name) {
                while batch.len() < limit {
                    let Some((next, _)) = unrun.peek() else {
                        break;
                    };
                    if !is_concurrency_safe(tools, &next.name) {
                        break;
                    }
                    batch.push(unrun.next().expect("peeked call"));
                }
            }

            if batch.len() == 1 {
                let (call, arguments) = batch.pop().expect("one call");
                let outcome = execute_tool_call(
                    journal.session().cwd().to_path_buf(),
                    journal.session().jobs().clone(),
                    tools,
                    &call,
                    arguments,
                    cancel.clone(),
                    sandbox,
                )
                .await;
                vec![(call, outcome)]
            } else {
                futures::future::join_all(batch.into_iter().map(|(call, arguments)| {
                    let cwd = journal.session().cwd().to_path_buf();
                    let jobs = journal.session().jobs().clone();
                    let cancel = cancel.clone();
                    async move {
                        let outcome =
                            execute_tool_call(cwd, jobs, tools, &call, arguments, cancel, sandbox)
                                .await;
                        (call, outcome)
                    }
                }))
                .await
            }
        };

        let mut outcomes = outcomes.into_iter();
        while let Some((call, outcome)) = outcomes.next() {
            // Kept for the retry below: `record_result` takes the call's id and
            // name, and a refused record must still reach `record_unanswered`.
            let retry = PendingToolCall {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: String::new(),
            };
            if let Err(err) = journal
                .record_result(call.call_id, call.name, outcome)
                .await
            {
                // A log that would not take this result will not take the ones
                // behind it either, but recording them is still the only chance
                // the history has of staying sendable, so it is attempted rather
                // than assumed. This call is among them: its own output is the one
                // that was refused.
                record_unanswered(
                    journal,
                    std::iter::once(retry)
                        .chain(outcomes.map(|(call, _)| call))
                        .chain(unrun.map(|(call, _)| call)),
                )
                .await;
                return Err(TurnFailure::reported(&err));
            }
        }
    }

    Ok(StepOutcome::NeedsFollowUp)
}

/// Whether a tool observes the session without changing it.
fn is_concurrency_safe(tools: &ToolRegistry, name: &str) -> bool {
    tools
        .get(name)
        .is_some_and(|registered| registered.descriptor().risk == Risk::ReadOnly)
}

/// Closes calls a step announced but will not record.
///
/// An announcement is what puts a call on screen, and only a whole call is
/// recorded, so a name the step never follows with one leaves a row nothing would
/// ever settle — whether the step stops mid-stream or goes on to run the calls it
/// does have. Closed as a failure saying nothing came back.
///
/// Must only be given calls the log does not hold: a recorded call is closed by
/// its own result, and closing it here as well would answer it twice.
fn close_announced(journal: &Journal<'_>, announced: &[(String, String)]) {
    for (call_id, name) in announced {
        journal.sink().emit(Event::ToolCallEnd {
            call_id: call_id.clone(),
            name: name.clone(),
            result: ToolOutcome::failure(unanswered_text(name)),
        });
    }
}

/// Answers every recorded call the step will not run.
///
/// The call whose own result was refused is included: nothing of a refused record
/// reached the log, so answering it again is what keeps it from being the one bare
/// `FunctionCall` left behind.
///
/// Best-effort: the turn is already ending, and a log that refuses these records
/// is the reason it is. When the records do land, every `FunctionCall` in the
/// history keeps its `FunctionCallOutput`, so the next request is built from a
/// conversation the provider will accept.
async fn record_unanswered(
    journal: &Journal<'_>,
    calls: impl IntoIterator<Item = PendingToolCall>,
) {
    for call in calls {
        let outcome = ToolOutcome::failure(unanswered_text(&call.name));
        let _ = journal
            .record_result(call.call_id, call.name, outcome)
            .await;
    }
}

/// Records the step's token counts, if the provider reported any.
///
/// Best-effort: a refused record costs the diagnostics of one request, not the
/// turn — the counts describe a request that already happened, and the
/// conversation is already durable by the time this runs.
async fn flush_usage(journal: &Journal<'_>, usage: Option<TokenUsage>, timing: Option<StepTiming>) {
    if let Some(usage) = usage {
        let _ = journal.record_usage(usage, timing).await;
    }
}

/// A tool call the model asked for, not yet executed.
struct PendingToolCall {
    call_id: String,
    name: String,
    arguments: String,
}

/// Records the assistant's reasoning and message, if either was produced.
///
/// **Reasoning first**, because that is the order they arrived in: a model thinks,
/// then answers, and a log that records the answer first describes a conversation
/// that did not happen.
///
/// The order is not cosmetic. `session/load` replays a log by walking it, and the
/// consumer opens a step from whichever chunk arrives first — so a log with the
/// answer before the thinking renders the reply above the reasoning that produced
/// it.
///
/// Reasoning is also never sent back to the model (`prompt::is_model_visible`), so
/// its position here cannot affect what the model sees on the next request. There
/// was nothing to preserve by recording it late.
///
/// # Errors
///
/// Fails if either record is refused. The caller treats that as the turn failing:
/// half an answer recorded is not an answer.
async fn flush_assistant(
    journal: &Journal<'_>,
    message_id: &MessageId,
    thought_id: &MessageId,
    message: &str,
    reasoning: &str,
) -> Result<(), RecordError> {
    if !reasoning.is_empty() {
        journal
            .record(
                Some(thought_id.clone()),
                ResponseItem::Reasoning {
                    content: reasoning.to_owned(),
                },
                None,
            )
            .await?;
    }
    if !message.is_empty() {
        journal
            .record(
                Some(message_id.clone()),
                ResponseItem::Message {
                    role: Role::Assistant,
                    content: message.to_owned(),
                },
                None,
            )
            .await?;
    }
    Ok(())
}

/// Records one tool call this step will run.
///
/// Recorded before the step's usage and before the tool runs: a log cut short
/// by a crash still says what the model asked for, and an unanswered call is
/// the one shape a model API will reject on resume.
///
/// # Errors
///
/// Fails if the call could not be recorded.
async fn record_tool_call(
    journal: &Journal<'_>,
    call: &PendingToolCall,
    arguments: &serde_json::Value,
) -> Result<(), RecordError> {
    journal
        .record(
            None,
            ResponseItem::FunctionCall {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
            Some(Event::ToolCallBegin {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: arguments.clone(),
            }),
        )
        .await
}

/// What the gate said about one call, or that the turn was stopped while waiting.
enum GateOutcome {
    /// No gate, a read-only tool, or an approval.
    Allowed,
    /// The gate declined the call.
    Declined,
    /// The turn was cancelled while the question was open.
    Cancelled,
}

/// Asks the gate about a call whose risk is not `ReadOnly`.
///
/// A tool the registry does not hold is left to dispatch, which refuses it with
/// its own message. Read-only tools never ask: reading is what the sandbox
/// already allows without changing anything.
async fn gate_decision(
    tools: &ToolRegistry,
    call: &PendingToolCall,
    arguments: &serde_json::Value,
    gate: Option<&dyn PermissionGate>,
    cancel: &tokio_util::sync::CancellationToken,
) -> GateOutcome {
    let Some(gate) = gate else {
        return GateOutcome::Allowed;
    };
    let Some(registered) = tools.get(&call.name) else {
        return GateOutcome::Allowed;
    };
    let risk = registered.descriptor().risk;
    if risk == Risk::ReadOnly {
        return GateOutcome::Allowed;
    }
    let request = PermissionRequest {
        call_id: call.call_id.clone(),
        tool: call.name.clone(),
        arguments: arguments.clone(),
        risk,
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => GateOutcome::Cancelled,
        decision = gate.request(request) => match decision {
            PermissionDecision::Allow => GateOutcome::Allowed,
            PermissionDecision::Deny => GateOutcome::Declined,
        },
    }
}

/// The result recorded for a call the gate declined.
fn declined_outcome() -> ToolOutcome {
    ToolOutcome::failure(failure_text(
        "The user declined this tool call.",
        Some(
            "Nothing was run. Do not retry the same call unless the user asks for it; \
             explain what you wanted to do or continue another way.",
        ),
    ))
}

/// Executes one tool call whose request is already recorded.
async fn execute_tool_call(
    cwd: std::path::PathBuf,
    jobs: crate::jobs::JobBoard,
    tools: &ToolRegistry,
    call: &PendingToolCall,
    arguments: serde_json::Value,
    cancel: tokio_util::sync::CancellationToken,
    sandbox: &srud_sandbox::SandboxPolicy,
) -> ToolOutcome {
    let ctx = ToolContext {
        cwd,
        cancel,
        sandbox: sandbox.clone(),
        jobs,
    };
    match tools.dispatch(&call.name, &ctx, arguments).await {
        Ok(outcome) => outcome,
        Err(ToolError::NotFound(name)) => ToolOutcome::failure(failure_text(
            format!("There is no tool named `{name}`."),
            Some("Call one of the tools listed above. Nothing was run."),
        )),
        Err(err) => ToolOutcome::failure(failure_text(
            format!("The arguments were rejected before anything ran: {err}"),
            Some("Nothing was run. Fix the arguments and call the tool again."),
        )),
    }
}
