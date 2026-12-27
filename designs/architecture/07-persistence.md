# 07 · Persistence

How sessions, attachments, and configuration are stored on disk. The session log is the single authority for a session's conversation.

Code references: `crates/core/src/session_event.rs`, `crates/core/src/session_log.rs`, `crates/core/src/session_store/`, `crates/server/src/sessions/{mod,lifecycle,metadata,workspace,tracked,jobs}.rs`, `crates/server/src/config.rs`.

## 1. Layout

The configuration directory is `$SRUD_HOME` when that variable holds an absolute path; otherwise `.srudagent` under the user's home directory (`HOME` on unix, `USERPROFILE` on Windows). Blank and relative values count as unset. The directory is created at startup (`config::ensure`).

```
$SRUD_HOME/
├── sessions/
│   └── YYYY/MM/DD/
│       ├── session-<YYYYMMDDTHHMMSS>-<session-id>.jsonl
│       └── session-<YYYYMMDDTHHMMSS>-<session-id>.attachments/
│           └── <sha256>.<ext>
├── workspaces/
│   └── <session-id>/                  agent-created workspace
├── providers.json                     provider catalog (format version 1)
├── mcp.json                           MCP server catalog
├── tools.json                         tool policy
└── settings.json                      desktop settings (Tauri shell)
```

- Logs are filed under the local creation date of the session, not the date of each turn. The filename timestamp is local time; each record's `time` field is UTC.
- `session-id` in the filename is the only index. Finding a log walks `sessions/` and matches the `-<id>.jsonl` suffix; listing walks all logs and summarizes them.
- An agent-created workspace lives at `workspaces/<session-id>`. A client-supplied `cwd` is never removed by the agent. Forks share the source's directory; the workspace is removed only when the last session standing in it is deleted.
- Deleting a session removes its log, its attachments directory, and prunes empty date directories. The workspace is removed in a detached task only if it is the agent's workspace and no other session remains in it.

## 2. Log format

Each line is one JSON object:

```json
{ "time": "2026-12-20T08:15:30.123Z", "event": { "type": "…", … } }
```

`Logged` stamps `time` in UTC at write time. `event` is `SessionEvent`, serialized with a tag naming the variant. The log is append-only; records are never edited or removed.

The session record carries `version: 1` (`FORMAT_VERSION`). Reading a line that does not parse, or a variant this build does not know, skips that line and reports it in `ReadLog::skipped`; the rest of the log is still read. A session record with a newer version is carried on `Loaded.version` rather than refused.

### 2.1 Record types

| Record | Fields | Meaning |
| --- | --- | --- |
| `Session` | `session_id`, `cwd`, `version` | First record; names the session and its directory. |
| `System` | `content` | The system instruction as sent. Last one wins. |
| `Title` | `title: string \| null` | Display title. Last one wins; `null` clears it. |
| `Model` | `model: string \| null` | `providerId/modelId` reference. Last one wins. |
| `Thinking` | `level: string \| null` | Model-agnostic thinking level. Last one wins. |
| `Sandbox` | `mode: "read-only" \| "workspace-write" \| "full-access"` | Sandbox level. Last one wins; absent means `workspace-write`. |
| `Approval` | `ask: boolean` | Whether a non-read-only tool call asks first. Last one wins; absent means `true`. |
| `TurnStarted` | `turn_id` | A turn opened. |
| `StepStarted` | `turn_id`, `step` | A step opened. |
| `StepEnded` | `turn_id`, `step`, `timing?: { firstTokenMs?, decodeMs? }` | A step closed; timings are present only when tokens arrived. |
| `Item` | `turn_id`, `step?`, `message_id?`, `item: ResponseItem` | One history entry. |
| `TurnEnded` | `turn_id`, `reason: "completed" \| "interrupted" \| "blocked" \| "error"`, `error?` | Why a turn stopped. The first end for a turn wins on read. |
| `UsageRecorded` | `turn_id`, `step?`, `usage: { input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_output_tokens }` | Token counts for one request. |
| `TurnDiscarded` | `turn_id` | The turn's output stops counting; the message it answered is kept. |
| `Compaction` | `summary` | Everything before this record stops being model history; the summary stands in its place. |

`Item.item` is a `ResponseItem`: `Message { role, content }`, `Image { mime, data, file }`, `FunctionCall { call_id, name, arguments }`, `FunctionCallOutput { call_id, output, is_error, images }`, or `Reasoning { content }`.

### 2.2 Attachments

Before an `Item` record is serialized, any image bytes in it are written to the attachments directory as `<sha256>.<ext>` and the record keeps only `file: "<sha256>.<ext>"` with `data` emptied. Two records of the same image share one file. Writes go to a temporary file in the directory and are renamed into place, so a reader never opens a partial attachment. If offloading fails, the image stays inline in the log line.

On read, `file` is resolved back to inline base64 `data`. A missing file or an unsafe name (containing `/`, `\`, or `..`) leaves the image unresolved. Unresolved images are omitted from model requests and from `FunctionCallOutput` images; text around them is kept. `session/delete` removes the attachments directory with the log.

## 3. Write ordering

Every record is written and flushed **before** the event announcing it is emitted (`SessionLogWriter::record` flushes the file; the turn loop awaits the log write before calling the sink). The `SessionLog` trait documents this as a requirement on every implementation: `record` returning means durable.

Consequences:

- A client never sees a message, tool call, or turn end that the log does not hold.
- A crash between the log write and the notification loses a rendering, not data; reloading replays from the log.
- A failed log write aborts the turn path with an error rather than silently continuing.

The log holds records, not notifications. The mapping from records to `session/update` is applied on replay (`crates/server/src/convert/replay.rs`).

## 4. Rebuilding a session

`session_store::load` rebuilds a session from its log treating it as stopped (repairs applied); `session_store::load_running` rebuilds a live session without repairs.

Rebuild produces `Loaded`:

- `session_id`, `cwd`, `version`;
- `title`, `model`, `thinking`, `instruction`, `sandbox`: last value of each session-scope record;
- `history`: the model-visible items, oldest first;
- `conversation`: the records a client replays, including context blocks, step boundaries, and usage;
- `compaction`, `compaction_after_turns`;
- `turn_ends`: `{ turn_id, reason, error? }` for every finished turn, including turns closed by repairs;
- `repairs`: records to append;
- `next_turn`: one past the highest turn id anywhere in the log, including discarded turns.

History filtering rules:

- Only records after the last `Compaction` contribute to `history`. Earlier records still appear in `conversation` for display.
- When a compaction exists, history opens with a fresh `<env-context>` block and a `<compaction-summary>` block carrying the summary.
- `TurnDiscarded` removes the turn's output from both history and conversation. The user message and images the turn answered are kept; the cut starts at the turn's first non-asked entry. A later turn's entries are unaffected.
- `Reasoning` items are part of history in memory but are filtered out when building a model request.
- `FunctionCallOutput.is_error` is kept in the log for replay and dropped at the model boundary; failures are marked in the output text with `[tool error]`.

### 4.1 Crash repair

When a stopped log has gaps, `load` derives repairs:

1. Every `FunctionCall` with no matching `FunctionCallOutput` in the kept records gets a failure output with `is_error: true` and the text `The <name> call did not finish. The session stopped before it returned.` (same wording as a tool call interrupted in-process).
2. Every turn that still has an entry in the kept history but no `TurnEnded` record gets `TurnEnded { reason: interrupted, error: null }`.

Repairs are appended to the log before the restored session is registered, so the log and the in-memory history agree. A restore of an already-live session rebuilds without writing repairs and without opening a second writer. Restores are serialized by a mutex so two callers cannot both derive and append the same repair.

## 5. Create, load, resume, fork

### 5.1 Create

`SessionManager::create_with_thinking`:

1. picks the directory (`usable_directory` or `workspace_for`);
2. opens the log (creating date directories);
3. writes `Session`, `Sandbox`, `Approval`, and, when present, `Model` and `Thinking` records;
4. registers the session in memory.

The model passed to create is the catalog default when it resolves; nothing is inferred from provider order.

### 5.2 Restore

`SessionManager::restore` takes the restore mutex, finds the log by id, and:

- if the session is live, rebuilds from its log with `load_running`;
- if not live, rebuilds with `load` (repairs) and appends any repairs through a new writer;
- checks the requested `cwd`: when it names an existing directory that differs from the recorded one, the restore fails with `Cwd`; an empty or unusable `cwd` is treated as "not chosen" and the recorded directory is used;
- registers the session, seeds lost jobs, and starts watching jobs.

### 5.3 Fork

`_srud/unstable/session/fork` refuses while the source has a turn in flight. It restores the source, creates a new session id and log, and writes:

1. a new `Session` record for the fork, naming the source's directory when it still exists (otherwise an agent workspace of its own);
2. every record from the source log except its `Session` header, in order — including model, thinking, compaction, and discard records;
3. repairs for anything open in that copy, if the source was stopped;
4. a `Title` record (the requested title, or `Fork of <source title>`, or `Fork` when the source had none);
5. a `Sandbox` record and an `Approval` record carrying the fork's own choice, both reset to their defaults at creation.

The source log is not modified. The fork shares the source's `cwd` and is independent from then on; its model and thinking level are inherited from the copied records.

### 5.4 Delete

`session/delete` refuses with `SESSION_BUSY` while a turn is active. Otherwise it drops the live entry (aborting any pending MCP task), finds the log, reads its origin if the session was not live, checks whether other sessions share the directory, deletes the log and attachments, prunes empty date directories, and schedules workspace removal when appropriate. Deleting an unknown session succeeds.

## 6. Configuration files

| File | Owner | Format and rules |
| --- | --- | --- |
| `providers.json` | `ProviderStore` (`crates/server/src/providers/`) | `{ "version": 1, "default"?: "provider/model", "providers": [{ id, name, baseUrl, apiKey, models: [{ id, name?, modalities?, contextWindow?, thinking? }] }] }`. A missing file is empty; a wrong version or invalid document is a parse error. Writes go through a temp file plus rename and are restricted to mode `0600` on unix. See [08](08-provider-model-management.md). |
| `mcp.json` | `McpStore` (`crates/server/src/agent/mcp_admin.rs`) | `{ "version": 1, "servers": [ ... ] }` with stdio or HTTP server specs. Writes use the same temp-plus-rename pattern. See [mcp/README.md](../mcp/README.md). |
| `tools.json` | `tools_config::load` | `{ "deny": [ToolId], "overridable": [ToolId] }`. Unknown keys are refused; missing file means no restrictions. Read at agent setup; not rewritten by the agent. See [tools/README.md](../tools/README.md). |
| `settings.json` | desktop Tauri shell (`crates/desktop/src-tauri/src/settings.rs`) | Desktop settings written through `settings_save`: appearance, shortcuts, and `maxParallelToolCalls`, which the shell forwards to the agent's runtime. |

## 7. Shutdown and unfinished turns

The desktop shell drains on `ExitRequested` for up to 5 seconds: it interrupts every live session's active turn, cancels background jobs, and waits until turn-held `prompt_gate` read locks release. If a turn is still writing when the timeout expires, the process exits anyway and the next `session/load` repairs the log (open turn → `Interrupted`, unanswered call → failure output). The same repair covers a crash or power loss.

## 8. Not persisted

- The live session registry (`SessionManager`) — rebuilt on demand.
- MCP connections and status — reconnected from the load/resume request.
- Background jobs — the log has their tool calls/results; lost jobs are seeded as placeholders on restore.
- Tool policy and skills — resolved from the request or filesystem each time.
- A search index — none exists; listing summarizes logs by walking the directory.
