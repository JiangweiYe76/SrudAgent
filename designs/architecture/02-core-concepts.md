# 02 · Core Concepts

The domain vocabulary shared by the runtime, the agent, and the protocol mapping: sessions, turns, steps, history items, runtime events, and turn-end reasons.

Types referenced here are defined in `crates/core/src/types.rs` (`SessionId`, `TurnId`, `TurnInput`, `TurnEndReason`, `Event`, `ResponseItem`, `Role`), `crates/core/src/session_event.rs` (`SessionEvent`, `MessageId`, `StepTiming`), and `crates/core/src/session.rs` (`Session`, `SessionState`).

## 1. Session

A session is one conversation and the state around it. It has:

- a stable `SessionId` (UUID) assigned at creation; the wire uses the UUID string as `sessionId`;
- a working directory (`cwd`), either chosen by the client or created by the agent under `$SRUD_HOME/workspaces/<session-id>`;
- a recorded history of `ResponseItem`s (what the model is sent);
- a settled system instruction, rendered once from `Section` blocks (`crates/core/src/prompt.rs`) and kept for the session's lifetime;
- a selected model reference (`providerId/modelId`), an optional thinking level, and a sandbox level;
- an active-turn slot and a background-job registry;
- an optional title.

Sessions are owned in memory by `SessionManager` (`crates/server/src/sessions/mod.rs`) and persisted as an append-only log (see [07-persistence.md](07-persistence.md)). The registry is not persisted; a session is reconstructed from its log by `session/load` or `session/resume`.

`Session` (`crates/core/src/session.rs`) is the runtime handle. `SessionState` holds the mutable state behind it. The runtime exposes one active turn at a time per session: a second prompt while a turn is active is rejected, while `_srud/unstable/session/steer` appends input to the active turn.

## 2. Turn

A turn is one user submission and everything the agent does in response. On the wire, one turn corresponds to one `session/prompt` request; the request resolves when the turn ends.

- `TurnId(u32)` is a running number within the session, starting at 1 and resuming after the highest id present in the log (discarded turns still consume their number).
- A turn has a `TurnInput`: text plus optional images.
- A turn consists of one or more steps. Between steps the runtime may insert context blocks or steered user input into history.
- Every turn ends exactly once with a `TurnEndReason`:

| `TurnEndReason` | Meaning |
| --- | --- |
| `Completed` | The model produced a final answer with no pending tool calls. |
| `Interrupted` | The turn was cancelled via `session/cancel`, or closed by log repair after a crash. |
| `Blocked` | Work could not continue because a required approval was denied. A declined call is reported to the model as a failed tool result instead, so the variant exists in the domain and protocol mapping without a producer. |
| `Error` | The model request failed (transport error, refusal, etc.). |

Wire representation of turn end is defined in [05-protocol-contract.md](05-protocol-contract.md).

## 3. Step

A step is one model request and the tool batch it issues (`crates/core/src/turn/step.rs`). `step` is a one-based index within the turn.

A step:

1. builds a model request from the current history, the settled instruction, and the current tool definitions (`prompt::build_prompt`);
2. streams the model response: text deltas, reasoning deltas, tool-call names and argument deltas;
3. records the assistant message or reasoning, and each `FunctionCall`, in history and in the log;
4. executes the tool calls in the batch, recording each `FunctionCallOutput`; consecutive `Risk::ReadOnly` calls run concurrently up to the configured parallel limit, while writes, executions, network calls, and unknown-risk tools run one at a time;
5. reports token usage and timing when the provider supplied them.

A step ends when its tool batch completes. The turn loop then starts another step if the last step issued tool calls or if steered input arrived, or ends the turn if the model produced a final answer with no tool calls. Interruption and errors end the turn without another step.

## 4. History items

`ResponseItem` is what enters the model's history and what the log records:

| Variant | Purpose |
| --- | --- |
| `Message { role, content }` | User, assistant, or tool-role message. |
| `Image { mime, data, file }` | Image attached to a user submission, recorded beside the text. On disk, bytes are offloaded to an attachment file and `data` is empty. |
| `FunctionCall { call_id, name, arguments }` | A model tool call; `arguments` is raw JSON text. |
| `FunctionCallOutput { call_id, output, is_error, images }` | The result of a tool call, fed back to the model. `is_error` is recorded for replay and is not sent to the model; failures are marked in the text itself. |
| `Reasoning { content }` | Model reasoning returned separately by the provider. Recorded, never sent back to the model. |

Context blocks (`<env-context>`, `<env-context-update>`, `<compaction-summary>`, `<job-result>`) are ordinary `Message { role: User }` items whose content begins with the tag. `context::is_item` recognizes them; the model sees them as user messages, while clients render them as context rather than user input.

## 5. Runtime events

`Event` (`crates/core/src/types.rs`) is what the turn loop emits to an `EventSink`. Events are emitted in order and are not replayed by the runtime; the agent converts them into `session/update` notifications or other SrudAgent notifications.

| Event | Meaning |
| --- | --- |
| `TurnStarted { turn_id }` | A turn began. |
| `StepStarted { turn_id, step }` | A step began. |
| `StepEnded { turn_id, step }` | A step ended. |
| `UserMessage { content }` | The user's input echoed for rendering. |
| `ContextBlock { content }` | A runtime-written context block echoed where it was recorded. |
| `AgentMessageDelta { message_id, delta }` | A chunk of assistant text; all chunks of one message share a `MessageId`. |
| `AgentThoughtDelta { message_id, delta }` | A chunk of reasoning text. |
| `ToolCallNamed { call_id, name }` | The model has named a tool; arguments are still streaming. Not recorded in the log. |
| `ToolCallBegin { call_id, name, arguments }` | A tool call is about to run with complete arguments. |
| `ToolCallEnd { call_id, name, result }` | A tool call finished, whether it ran, failed, or never produced a complete call. |
| `UsageRecorded { step, usage, timing }` | Token counts and timing for one step's request. |
| `TurnDiscarded { turn_id }` | A turn's output was discarded for regeneration. |
| `TurnComplete { turn_id, reason }` | The turn ended. Exactly one closes every turn. |

## 6. Session log records

`SessionEvent` (`crates/core/src/session_event.rs`) is what the append-only session log holds. Each line is `{ "time": <RFC 3339 UTC, milliseconds>, "event": <SessionEvent> }`.

| Variant | Scope | Meaning |
| --- | --- | --- |
| `Session { session_id, cwd, version }` | Session | First record; carries the log format version (`FORMAT_VERSION = 1`). |
| `System { content }` | Session | The rendered system instruction as sent. The last record wins. |
| `Title { title }` | Session | Display title; `None` clears it. |
| `Model { model }` | Session | Selected model reference; `None` clears it. Not validated against the provider catalog on read. |
| `Thinking { level }` | Session | Selected thinking level (model-agnostic); `None` clears it. |
| `Sandbox { mode }` | Session | Sandbox level in effect. Absent means the default level. |
| `Approval { ask }` | Session | Whether non-read-only tool calls ask first. Absent means `true`. |
| `TurnStarted { turn_id }` | Turn | A turn began. |
| `StepStarted { turn_id, step }` | Turn | A step began. |
| `StepEnded { turn_id, step, timing? }` | Turn | A step ended, with first-token and decode timings when tokens arrived. |
| `Item { turn_id, step?, message_id?, item }` | Turn | One history entry. Recorded before the event announcing it. |
| `TurnEnded { turn_id, reason, error? }` | Turn | Why a turn stopped. `error` carries the model client's message for `Error`. |
| `UsageRecorded { turn_id, step?, usage }` | Turn | Token counts for one request. |
| `TurnDiscarded { turn_id }` | Turn | The turn's output stops counting; the message it answered is kept. |
| `Compaction { summary }` | Session | Everything before this record stops being model history; the summary stands in its place. |

The log only grows. Later records override earlier ones for session-scope values (title, model, thinking, sandbox, instruction); `TurnDiscarded` and `Compaction` take effect by record rather than by deleting lines. Rebuild rules are in [07-persistence.md](07-persistence.md).

## 7. Mapping to the wire

| Domain concept | Wire representation |
| --- | --- |
| Session | `sessionId` in ACP params and notifications |
| Turn | One `session/prompt` request/response pair; `turnId` rides in `_meta.srud.turnId` on updates |
| Step | `stepIndex` in `_meta.srud` (diagnostic; not a protocol concept) |
| `TurnStarted` / `StepStarted` / `StepEnded` | No dedicated update; implied by the prompt lifecycle and carried as `_meta.srud` where needed |
| `AgentMessageDelta` | `agent_message_chunk` (`session/update`) |
| `AgentThoughtDelta` | `agent_thought_chunk` (`session/update`) |
| `ToolCallNamed` | `tool_call` update with arguments still incomplete (or not emitted; see [05](05-protocol-contract.md)) |
| `ToolCallBegin` | `tool_call` update |
| `ToolCallEnd` | `tool_call_update` update |
| `UsageRecorded` | `usage_update` with the breakdown in `_meta.srud.usage` and `_meta.srud.timing` |
| `TurnComplete` | The `session/prompt` response (`stopReason` plus optional `_meta.srud.turnEndReason`), or a JSON-RPC error for `Error` |
| `TurnDiscarded` | A `session/update` with `_meta.srud.turnDiscarded` |
| Compaction | `_srud/unstable/session/compacted` notification, plus `_srud/unstable/session/compaction_delta` while streaming |

The exact mapping, including which update variants are emitted in which situation, is specified in [05-protocol-contract.md](05-protocol-contract.md).
