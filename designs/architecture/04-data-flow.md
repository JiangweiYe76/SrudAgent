# 04 · Data Flow

End-to-end flows: a prompt, streaming, tool execution, background jobs, cancellation, steering, regeneration, compaction, fork, restore, and shutdown.

Code references: `crates/server/src/agent/{mod,turn,runtime,session,restore,compact,jobs,wake}.rs`, `crates/server/src/convert/`, `crates/core/src/turn/`, `crates/desktop/src/lib/session/`.

## 1. A prompt

```
React                acp.ts / store          Tauri shell / Agent         core runtime            Model API
  │ sendTurn            │                          │                         │                      │
  │ (creates draft)     │ session/new ────────────►│ create session + log    │                      │
  │                     │◄─ {sessionId, options} ──│ start MCP connections   │                      │
  │                     │ session/prompt ─────────►│ bind sink, wait MCP     │                      │
  │                     │                          │ run_turn ──────────────►│ build_prompt ───────►│
  │                     │◄─ session/update ────────│◄─ Event stream ─────────│◄─ SSE stream ────────│
  │                     │   agent_message_chunk    │  (record first, emit)   │                      │
  │                     │◄─ session/update ────────│ tool_call / update      │ ToolRegistry ──► exec │
  │                     │                          │                         │ record output ──────►│
  │                     │◄─ session/update ────────│ usage_update (if window)│                      │
  │                     │◄─ {stopReason} ──────────│◄─ TurnResult ───────────│                      │
  │ renders end state   │                          │                         │                      │
```

Steps:

1. `sendTurn` creates a local `Turn` with a local id and appends it to the session immediately. The draft text and attachments are cleared once the turn is accepted.
2. If the session has no `backendId`, `session/new` creates it. The session is recorded in the log (session record, sandbox level, optional model and thinking records) before it is registered.
3. `session/prompt` parses the `prompt` blocks (`prompt_parts`: text, resource links as Markdown, images; audio and embedded resources are rejected with `INVALID_PARAMS`).
4. `handle_prompt` acquires the shared `prompt_gate` read lock, checks shutdown, resolves the session and its log, resolves the model client, and binds the turn sink. Binding fails with `SESSION_BUSY` if the session already has an active turn.
5. The first prompt names an untitled session from its text (up to 60 characters) and broadcasts a `session_info_update`.
6. The turn records and announces its opening: `TurnStarted`, a context block (first turn or changes), any steers left over from a previous turn, the user message and images. On the first turn the opening is recorded and announced before waiting up to 5 seconds for the session's MCP servers to finish connecting; the wait holds only the model request.
7. The turn loop settles the instruction once per session and runs steps until the model produces a final answer with no tool calls, the turn is interrupted, an error occurs, or steered input requires another step.
8. Each step streams text and reasoning deltas, tool-call names and arguments, then executes tools (consecutive read-only calls in parallel up to the configured limit, others serially). Tool results are recorded as `FunctionCallOutput` in call order and fed back to the model; they are not re-sent to the UI except as tool-call updates.
9. Every history item is written to the log before the event announcing it is emitted.
10. When the turn ends, `handle_prompt` maps the end reason to `PromptResponse` (`prompt_outcome`):
    - `Completed` → `stopReason: "end_turn"`;
    - `Interrupted` → `stopReason: "cancelled"`;
    - `Blocked` → `stopReason: "end_turn"` with `_meta.srud.turnEndReason: "blocked"`;
    - `Error` → JSON-RPC error `-32603` whose `message` and `data.detail` carry the model client's text.
11. The frontend closes the local turn with the mapped reason and releases any queued follow-up.

A second prompt while a turn is active is refused with `SESSION_BUSY` (`-32000`). The frontend does not send it: a submission while busy is queued as a follow-up and sent when the turn closes.

## 2. Streaming and updates

The turn loop emits `Event` values to a `TurnSink` (`crates/server/src/events.rs`). The sink:

- captures the `TurnId` from `TurnStarted`; events emitted before it (for example a steer announcement) are held until it arrives;
- tracks the current step index;
- converts each event through `convert::to_notification` (`crates/server/src/convert/mod.rs`);
- stamps `_meta.srud.seq` and broadcasts on the hub channel.

Mapping highlights:

- `AgentMessageDelta` → `agent_message_chunk` with `messageId`;
- `AgentThoughtDelta` → `agent_thought_chunk` with `messageId`;
- `ToolCallNamed` → `tool_call` with `name`, `title`, `kind`, and default `pending` status;
- `ToolCallBegin` → `tool_call_update` carrying `rawInput`, `status: "in_progress"`, locations, and edit diffs;
- `ToolCallEnd` → `tool_call_update` with `status: "completed"` or `"failed"`, output text, result images, and any diffs from the call's arguments;
- `UsageRecorded` → `usage_update` only when the session's model has a configured context window; otherwise skipped;
- `ContextBlock` and `UserMessage` → `user_message_chunk`.

The full contract is in [05-protocol-contract.md](05-protocol-contract.md).

## 3. Tool execution

The runtime executes a step's tool calls through `ToolRegistry` (`crates/core/src/tools.rs`), after applying the session's `ToolPolicy`. Built-in tools and MCP tools share one registry; details are in [tools/README.md](../tools/README.md).

- A tool call is recorded as a `FunctionCall` item before execution begins, so a crash leaves the call in the log and repair can close it.
- The output is recorded as `FunctionCallOutput` before the `ToolCallEnd` event is emitted.
- If the turn is interrupted while a tool call is in flight, the runtime records a failure result for the unanswered call; the log repair uses the same text for a crash.
- A shell tool may start a background job instead of waiting. The job is tracked by `Session::jobs()`; the tool returns immediately with the job id.

## 4. Background jobs

Background jobs (`crates/core/src/jobs.rs`, `crates/server/src/agent/jobs.rs`, `crates/server/src/agent/wake.rs`):

1. A job starts from a tool call (`shell` background mode). `JobEvent::Started` is broadcast as `_srud/unstable/job/updated` with `event: "started"`.
2. While the job runs, the session can continue or end its turn.
3. When the job settles, `JobEvent::Settled` is broadcast as `_srud/unstable/job/updated` with `event: "settled"` and the terminal job status.
4. The settled job leaves a completion notice on the session. If the session is idle, the agent starts a wake turn (`Wake::run`) with empty input and `wake: true`; if the session is busy, the next step drains the notice.
5. A wake turn records a `<job-result>` context block and runs a normal turn. Because there is no `session/prompt` request to close it, the agent sends `_srud/unstable/turn/ended` with `{ sessionId, turnId, stopReason, error }` when it finishes and something was recorded.
6. `_srud/unstable/job/kill` asks a running job to stop. It returns `cancellation-requested` or `already-finished`; the terminal state arrives later on `_srud/unstable/job/updated`.

Jobs are not persisted. A session restored from a log seeds placeholder records for jobs the log names but that are no longer running (`seed_lost_jobs` in `crates/server/src/sessions/jobs.rs`).

## 5. Cancellation

`session/cancel` is a notification with `{ sessionId }`.

1. `handle_cancel` calls `session.interrupt()`, which cancels the active turn's token.
2. The turn loop stops the model stream or tool execution, records the turn end as `Interrupted`, and returns.
3. The in-flight `session/prompt` resolves with `stopReason: "cancelled"`.
4. The log records a partial assistant message if any text arrived before cancellation.

`session/cancel` is also accepted as a request (the method table registers it), but ACP defines it as a notification and the desktop sends it through `rpc_client_notify`.

## 6. Steering

`_srud/unstable/session/steer` with `{ sessionId, prompt: [text] }`:

- requires an active turn, otherwise `SESSION_BUSY`;
- accepts text only, otherwise `INVALID_PARAMS`;
- appends the text to the session's steering queue and emits `UserMessage` through the active sink, so the client renders it in order;
- the running turn consumes steered input at its next step boundary and records it in history.

The original `session/prompt` remains the single termination signal.

## 7. Regeneration

`_srud/unstable/session/regenerate` with `{ sessionId, turnId }`:

1. Refuses while shutting down; resolves the session and the last prompt mark (`Session::last_prompt`).
2. Interrupts and waits for any running turn (up to 30 seconds); failure returns `SESSION_BUSY`.
3. Binds the turn gate and verifies that `turnId` is the latest non-discarded turn in the log; otherwise `INVALID_PARAMS`.
4. If the turn wrote history, records `TurnDiscarded { turn_id }` and truncates in-memory history back to the mark. The user message and its images stay.
5. Broadcasts a `session/update` carrying `_meta.srud.turnDiscarded` under the discarded turn's id.
6. Runs a new turn with the original input and `opening: Some(mark)`; the new turn gets a new `TurnId` and the response resolves when it ends, like `session/prompt`.

Only the latest turn can be regenerated; older turns are refused.

## 8. Compaction

`_srud/unstable/session/compact` with `{ sessionId }`:

1. Refuses while shutting down or while a turn is running (`SESSION_BUSY`); takes the `prompt_gate` write lock without waiting.
2. Resolves the session's model client and tools.
3. Sends one model request containing the current history, tools, and settled instruction, followed by the fixed `SUMMARY_INSTRUCTION`; streams the answer as `_srud/unstable/session/compaction_delta` notifications.
4. Rejects an empty history (`INVALID_PARAMS`) or empty summary (`INTERNAL_ERROR`).
5. Records `SessionEvent::Compaction { summary }` before changing history.
6. Replaces in-memory history with a fresh `<env-context>` block and a `<compaction-summary>` block containing the summary; forgets the cached last prompt.
7. Broadcasts `_srud/unstable/session/compacted` with `{ sessionId, summary, afterTurns }` and returns the same pair.

Compaction is not a turn: it has no turn id, no steps, and no usage record.

## 9. Session fork

`_srud/unstable/session/fork` with `{ sessionId, title? }`:

- refuses if the source session has a turn in flight (`INVALID_REQUEST`);
- loads the source log, creates a new session with a new log, writes a new `Session` header for the fork, copies the source's remaining records in order, appends repairs for anything open, then a `Title` record (requested, else `Fork of <source title>`, else `Fork`), a default `Sandbox` record, and a default `Approval` record; returns the new `sessionId`;
- the source is unchanged; the fork shares the source's workspace (unless the directory no longer exists), and deleting one does not remove the directory while another session stands in it.

## 10. Load, resume, and repair

`session/load` (`crates/server/src/agent/restore.rs`):

1. `SessionManager::restore` finds the log by session id in its filename, reads it, rebuilds `Loaded` via `session_store::load` (repairing open turns and unanswered tool calls if the log is treated as stopped), and writes the repair records before registering the session.
2. A session already live is rebuilt from its log without writing repairs.
3. When the caller's `cwd` names an existing directory that differs from the recorded one, load fails with `INVALID_PARAMS`; an empty or unusable `cwd` is treated as "not chosen".
4. The session's tool policy is prepared from `_meta.srud.toolPolicy` when supplied; MCP servers are attached from the request's `mcpServers` if not already connected; job watching starts.
5. Every recorded item is converted to its `session/update` form by `replay_notification`, sent on the stream and collected into `_meta.srud.history`. Each update takes the next sequence number; `lastSeq` records the last one.
6. A title update is broadcast.
7. The response carries `configOptions`, `modes`, and `_meta.srud` with `turns`, `history`, `lastSeq`, `compaction`, and `compactionAfterTurns`.

`session/resume` does the same restore, policy, MCP, and job setup, but replays nothing and returns only `configOptions` and `modes` (plus a title broadcast).

Crash repair on load is described in [07-persistence.md](07-persistence.md).

## 11. Shutdown

The desktop shell intercepts `RunEvent::ExitRequested` (`crates/desktop/src-tauri/src/lib.rs`):

1. First request: sets state to draining, calls `api.prevent_exit()`, and spawns `agent.shutdown(Duration::from_secs(5))`.
2. A second close request while draining is prevented; it cannot cut the wait short.
3. `Agent::shutdown`:
   - marks the agent as shutting down, so new prompts, steers, regenerations, compactions, and job kills are refused;
   - loops until the timeout: interrupts every live session's active turn, cancels background jobs, then checks that `prompt_gate.try_write()` succeeds and no job is still running;
   - re-signals each iteration because a turn that had already passed its entry check can claim its session or start a job after the first signal;
   - returns whether everything settled within the timeout.
4. After the drain task returns (settled or not), the shell sets state to ready and calls `app.exit(0)`.
5. A turn that did not finish is repaired on the next `session/load` by the log rebuild (open turns become `Interrupted`, unanswered calls get failure outputs).
