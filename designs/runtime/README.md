# Runtime

The runtime in `crates/core` owns session history, the turn loop, prompt assembly, tool execution, background jobs, compaction, and the model client interface. It knows nothing about ACP or the desktop; `crates/server` adapts it to the wire.

## 1. Session and state

`Session` (`crates/core/src/session.rs`) holds:

- identity (`SessionId`) and working directory;
- `SessionState`: history, the settled system instruction, the `Section` blocks it was rendered from, and the model label last told to the model;
- the active-turn slot with its cancellation token;
- the opening mark and last input, for regeneration;
- a `JobBoard` for background work;
- a steering queue;
- the sandbox level;
- the next turn number.

Only the turn loop writes history. `Session::restored` seeds history from a log; `truncate` (regeneration) and `replace_history` (compaction) are the only other mutations. At most one turn runs per session: `begin_turn` returns `None` when a turn is active, and `interrupt` signals the active turn's token. `seal_turn` closes the turn to new steers only when the steering queue is empty.

## 2. Turn loop

`run_turn_with` (`crates/core/src/turn/lifecycle.rs`) is the entry point. It is two steps that a caller can also take separately — `open_turn` records and announces the opening, `StartedTurn::run` settles the instruction and runs the requests — so a turn whose blocks or tools are still being resolved (the server waiting for MCP startup) can put its opening on the wire first:

1. `open_turn` claims the session (`begin_turn`), allocates a `TurnId`, and creates a `Journal` bound to the session, log, and event sink.
2. Read the sandbox level once; every tool call in this turn uses the same `SandboxPolicy`.
3. Compare the current blocks (when the caller names them; a session whose blocks were never settled has nothing to diff), the last model label, the last sandbox mode, and the last context date to derive `ContextChange`s (time older than one hour, skills added/removed, MCP servers added/removed, model label changed, sandbox mode changed).
4. Record the opening:
   - normal turn: `TurnStarted`, an `<env-context>` block on the first turn or `<env-context-update>` when changes exist, any steers left over from a previous turn, the user message, then images; take the opening mark and remember the input;
   - regeneration: `TurnStarted` only (the message is already in history);
   - wake turn: `TurnStarted`, an update block when changes exist, then a `<job-result>` block from queued job notices; if there are no notices the turn closes immediately as `Completed` without a model request.
5. `StartedTurn::run` builds the instruction blocks: the runtime defaults (`Role`, `Working style`, `Context`), the `Skills` catalog discovered from `cwd`, and caller sections such as MCP server instructions. If the session has no settled instruction, record `System` and settle the rendered text. Otherwise keep the settled instruction unchanged.
6. Run `drive`.
7. Record `TurnEnded` and emit `TurnComplete` exactly once, even when the end record fails.

`drive` (`crates/core/src/turn/drive.rs`) repeats until the turn ends:

1. Check cancellation; if cancelled, end as `Interrupted`.
2. Drain steers and job notices into history at the boundary.
3. Open the next step (1-based) and build the request from current history, the registry's tool definitions, and the settled instruction.
4. Run the step.
5. Close the step with its timing.
6. `Finished`: if `seal_turn` succeeds, end as `Completed`; otherwise another step answers the steers that arrived. `NeedsFollowUp`: run another step. Failure: end with its reason.

There is no step limit or token budget in the runtime; a turn ends when the model stops calling tools, the user cancels, or an error occurs.

## 3. A step

`run_step` (`crates/core/src/turn/step.rs`):

- starts the model stream raced against cancellation (both the initial call and each next item);
- mints one `MessageId` for the assistant message and one for reasoning;
- emits `AgentMessageDelta` / `AgentThoughtDelta` as chunks arrive and accumulates the text;
- emits `ToolCallNamed` as soon as a tool name arrives, before its arguments are complete;
- collects complete `ToolCall` events and the last `Usage` report;
- on `Done`, records reasoning first (if any) and then the assistant message (if any), so replay order matches arrival order;
- if there were no tool calls, closes any announced-but-incomplete calls as failed and returns `Finished`;
- otherwise records every `FunctionCall` in order (before usage), records usage, and executes the calls:
  - consecutive `Risk::ReadOnly` calls run in batches of at most `max_parallel_tool_calls` (default 10, clamped to 1–64); writes, executions, network calls, and unknown-risk tools run alone;
  - results are recorded in the original call order, each `FunctionCallOutput` emitting `ToolCallEnd` with the outcome;
  - a tool that ran and failed returns `ToolOutcome::failure` (text prefixed with `[tool error]`);
  - an unknown tool or rejected arguments become a failed outcome without running anything;
- returns `NeedsFollowUp`.

Interruption and error paths:

- On cancellation during the stream, the partial message and reasoning are flushed, announced-but-unrecorded calls are closed with failure events, usage is flushed, and the step returns `Interrupted`.
- On cancellation or a log failure while executing tools, the remaining recorded calls receive failure outputs (`The <name> call did not finish. The session stopped before it returned.`) so history stays sendable to the model.
- On a stream error or truncation, the same flush and close steps run and the turn ends with `Error` carrying the client's message (collapsed to one line, at most 600 bytes).

Timing: `TokenTiming` measures `first_token_ms` from step start to the first token (text, reasoning, or tool name) and `decode_ms` from first token to the last token or complete tool call. It is recorded on `StepEnded` and sent with usage.

## 4. Recording

`Journal` (`crates/core/src/turn/journal.rs`) is the only path from a history entry to an event:

1. write and flush the log record;
2. push the item into `SessionState`;
3. emit the event.

A refused write aborts the step and ends the turn as `Error`; nothing unrecorded is announced. Streamed deltas are the exception: they are fragments, emitted immediately through `sink()`, and only the assembled message is recorded.

Recorded items are tagged with the current step index when one is open. `StepStarted`/`StepEnded` wrap every step; `TurnStarted`/`TurnEnded` wrap every turn.

## 5. Prompt assembly and context blocks

`build_prompt` (`crates/core/src/prompt.rs`) converts history into a `ModelRequest`:

- messages and images pass through (unresolved images are omitted);
- `FunctionCall` and `FunctionCallOutput` pass through (unresolved result images are omitted with a note);
- `Reasoning` is never sent back.

Context blocks are ordinary user messages distinguished by their opening tag (`context::is_item`):

| Block | Written when | Content |
| --- | --- | --- |
| `<env-context>` | First turn | `<cwd>`, `<model>` when known, `<sandbox>` mode id, `<date>` in local time `YYYY-MM-DD HH:MM` |
| `<env-context-update>` | A later turn when something the instruction describes changed | Changed `<date>`, `<model>`, `<sandbox>`, `<skill-added>`/`<skill-removed>`, `<server-added>`/`<server-removed>` |
| `<compaction-summary>` | Compaction, and rebuild from a compacted log | The summary verbatim |
| `<job-result>` | Step boundary or wake turn | Finished job entries with id, kind, status, label, and detail |

Values inside tags are escaped (`&`, `<`, `>`).

The system instruction is assembled from titled `Section`s and rendered as `# <title>\n\n<body>`; empty sections are dropped. Default sections are `Role`, `Working style`, and `Context`. The `Skills` section is added when model-visible skills exist; MCP server instructions follow as `MCP servers`. Caller sections come last.

## 6. Compaction

`compact` (`crates/core/src/compact.rs`) runs outside a turn:

- refuses while a turn is active (`Busy`) or history is empty (`EmptyHistory`);
- sends the current request (history, tools, settled instruction) plus the fixed `SUMMARY_INSTRUCTION` asking for `Goal`, `Decisions`, `Files and commands`, and `Open questions` sections;
- streams text deltas to a `CompactionSink` and ignores tool calls and reasoning;
- rejects an empty summary;
- records `SessionEvent::Compaction { summary }` before changing anything;
- replaces history with a fresh `<env-context>` block and a `<compaction-summary>` block, and forgets the cached last prompt (regeneration cannot cross a compaction).

A log rebuilt after a compaction keeps the earlier records for display but builds model history only from the summary onward.

## 7. Background jobs

`JobBoard` (`crates/core/src/jobs.rs`) is per session:

- `start` mints `job-N` ids, creates a cancellation token, and an output buffer retaining the last 256 KiB by default;
- producers append stdout/stderr and report `JobEnd::completed`, `failed`, or `killed`; the first terminal report wins;
- output reads are cursor-based: each read returns what arrived since the previous read and flags `lossy` when unread bytes were dropped; `tail` reads the retained end without moving the cursor;
- `mark_background` records that a call returned while the job kept running; on settlement such a job queues one completion notice and emits `JobEvent::Settled`;
- `kill` / `kill_with` signal the token and record the reason; the terminal state still arrives through `finish`;
- `restore` places a finished placeholder for a job from a previous process, preserving its id and queueing its notice;
- `wait` blocks until settlement, timeout, or cancellation without changing the job;
- subscribers receive `Started`, `Settled`, and `Removed` events on a bounded channel (capacity 64).

The runtime drains notices into `<job-result>` context blocks at step boundaries. The agent additionally starts a wake turn when a background job settles while the session is idle.

## 8. Model client seam

`ModelClient` (`crates/core/src/client.rs`) is the only model interface the loop sees:

- `stream(ModelRequest, CancellationToken) -> ModelStream`;
- `ModelEvent`: `TextDelta`, `ThoughtDelta`, `ToolCallNamed`, `ToolCall`, `Usage(TokenUsage)`, `Done`;
- `ModelError`: `Rejected`, `Transport`, `Truncated`, `Config`;
- `TokenUsage`: input, output, cached input, cache-write input, reasoning output tokens.

Adapters in `crates/client/src/openai/` translate provider SDK streams into `ModelEvent`. Two endpoints are implemented: `ChatClient` (`POST /chat/completions`) and `ResponsesClient` (`POST /responses`). The desktop uses `ChatClient`. `ClientConfig` carries the API key, base URL, model id, optional thinking request, and whether the model accepts images; for text-only models images are replaced with a note before the request is sent.

## 9. Concurrency rules

- One turn per session; `begin_turn` enforces it.
- Tools in one step execute sequentially in the order the model issued them.
- Each step's `FunctionCall` records are written before execution starts, and each result immediately after its call, so a crash leaves at most one unanswered call per step.
- A session's cancellation token is shared by the model stream and all tool contexts in the turn.
- A job's cancellation token is independent of the turn: a background job outlives the turn that started it and is cancelled only by `job_kill`, `session/close`/shutdown paths, or the session being dropped.
