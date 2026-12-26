# 05 · Protocol Contract

The wire contract between client and agent: JSON-RPC envelopes, ACP v1 methods, SrudAgent extension methods and notifications, `_meta.srud`, turn-end mapping, and error codes.

Types live in `crates/protocol/src/acp/` (re-exported ACP schema types), `crates/protocol/src/srud/{methods,meta,turn_end}.rs`, and `crates/protocol/src/error.rs`. The agent's method table is `MethodTable::builtin` in `crates/server/src/agent/methods.rs`.

## 1. Envelopes and handshake

All messages are JSON-RPC 2.0:

```json
{ "jsonrpc": "2.0", "id": 1, "method": "...", "params": { } }
{ "jsonrpc": "2.0", "id": 1, "result": { } }
{ "jsonrpc": "2.0", "id": 1, "error": { "code": -32602, "message": "...", "data": { } } }
{ "jsonrpc": "2.0", "method": "session/update", "params": { } }
```

`initialize` must be the first request. Any other request before it answers `INVALID_REQUEST` (`-32600`). Notifications received before `initialize` are ignored.

`initialize` params: `{ protocolVersion, clientCapabilities, clientInfo? }`. The handler parses the request and answers with `ProtocolVersion::LATEST` (`1`), regardless of the version asked for; the client decides whether to continue.

`agentCapabilities` returned:

- `loadSession: true`;
- `promptCapabilities: { image: true, audio: false, embeddedContext: false }`;
- `mcpCapabilities: { http: true, sse: false }` (stdio is the baseline and is not declared);
- `sessionCapabilities: { list: {}, delete: {}, close: {}, resume: {} }`;
- no `_meta` advertising SrudAgent extensions;
- `authMethods: []`.

The `_srud/unstable/*` methods are not advertised. A client either knows them by name or never calls them.

## 2. Standard ACP methods (client → agent)

| Method | Params | Result | Notes |
| --- | --- | --- | --- |
| `initialize` | `{ protocolVersion, clientCapabilities }` | `{ protocolVersion, agentCapabilities, agentInfo, authMethods }` | Mandatory first request. `agentInfo` is `srud-agent` plus the crate version. |
| `session/new` | `{ cwd, mcpServers, _meta? }` | `{ sessionId, configOptions?, modes?, _meta: { srud: { cwd } } }` | Creates the log and registers the session. `cwd` empty or unusable yields an agent workspace. `_meta.srud.toolPolicy` narrows the tool set for this session. MCP servers connect in the background. |
| `session/load` | `{ sessionId, cwd, mcpServers, _meta? }` | `{ configOptions?, modes?, _meta: { srud: { turns, history?, lastSeq?, compaction?, compactionAfterTurns? } } }` | Rebuilds from the log, repairs if needed, replays updates before responding. See §6. |
| `session/resume` | `{ sessionId, cwd, mcpServers, _meta? }` | `{ configOptions?, modes? }` | Rebuilds from the log without replaying. |
| `session/list` | `{ cwd?, cursor? }` | `{ sessions: SessionInfo[] }` | Lists live sessions first, then stored sessions newest first. Relative `cwd` or any `cursor` answers `INVALID_PARAMS`. |
| `session/prompt` | `{ sessionId, prompt: ContentBlock[] }` | `{ stopReason, _meta? }` | Resolves when the turn ends. See §5 for stop-reason mapping. |
| `session/cancel` | `{ sessionId }` | Notification (request form also accepted) | Cancels the active turn; the pending `session/prompt` resolves with `stopReason: "cancelled"`. |
| `session/close` | `{ sessionId }` | `{}` | Interrupts and waits for an active turn, then forgets the live session; the log remains. Idempotent for unknown sessions. |
| `session/delete` | `{ sessionId }` | `{}` | Refused with `SESSION_BUSY` while a turn is active. Removes the live entry, the log, attachments, and (when unshared) the agent-created workspace. Deleting an unknown session succeeds. |
| `session/set_config_option` | `{ sessionId, configId, value }` | `{ configOptions }` | Sets `model`, `reasoning`, or `approval`. See §7. `model`/`reasoning` on an agent constructed without a provider catalog answers `METHOD_NOT_FOUND`. |
| `session/set_mode` | `{ sessionId, modeId }` | `{}` | Sets `read-only`, `workspace-write`, or `full-access`; broadcasts `current_mode_update`. |

`session/new`, `session/load`, and `session/resume` accept `_meta.srud.toolPolicy = { deny?: string[], overridable?: string[] }`. Tool ids parse as `builtin/<name>`, `mcp:<server>/<name>`, or `plugin:<plugin>/<name>` (`ToolId::from_str` in `crates/core/src/tools.rs`); an invalid id answers `INVALID_PARAMS`. A session without a policy uses the agent's policy from `tools.json`.

Prompt content blocks:

- `text`: appended to the prompt text;
- `resource_link`: rendered as `[name](uri)` in the prompt text;
- `image`: sent as an image part;
- `audio`, `resource`, and unknown blocks: rejected with `INVALID_PARAMS`.

## 3. Notifications (agent → client)

All notifications are sent through `rpc_notify`. The `session/update` notifications form the numbered transcript stream; the SrudAgent status notifications do not.

### 3.1 `session/update`

Envelope:

```json
{
  "jsonrpc": "2.0",
  "method": "session/update",
  "params": {
    "sessionId": "…",
    "update": { "sessionUpdate": "…", … },
    "_meta": { "srud": { "seq": 12, "turnId": "3", "stepIndex": 1 } }
  }
}
```

Variants emitted by this build:

| `sessionUpdate` | Fields used | Produced from |
| --- | --- | --- |
| `user_message_chunk` | `content` (text or image), `messageId?` | `Event::UserMessage`, `Event::ContextBlock`, replay of user messages and images |
| `agent_message_chunk` | `content` (text), `messageId?` | `Event::AgentMessageDelta`, replay of assistant messages |
| `agent_thought_chunk` | `content` (text), `messageId?` | `Event::AgentThoughtDelta`, replay of reasoning |
| `tool_call` | `toolCallId`, `title`, `name`, `kind`, `status?`, `rawInput?`, `locations?`, `content?` | `Event::ToolCallNamed` (pending, no input) and replay of `FunctionCall` (in progress, full input) |
| `tool_call_update` | `toolCallId`, `name?`, `kind?`, `title?`, `status?`, `rawInput?`, `locations?`, `content?`, `rawOutput?` | `Event::ToolCallBegin` (in progress, input), `Event::ToolCallEnd` (completed/failed, output and images), replay of `FunctionCallOutput` |
| `usage_update` | `used`, `size` | `Event::UsageRecorded` and replay of `UsageRecorded`, only when the session's model has a configured context window |
| `session_info_update` | `title?`, `updatedAt?` | Title changes (first prompt, rename, load/resume), and the empty variant carrying `_meta.srud.turnDiscarded` |
| `config_option_update` | `configOptions` | `session/set_config_option` |
| `current_mode_update` | `currentModeId` | `session/set_mode` |

Notes:

- `used` in `usage_update` is `input_tokens + output_tokens` of the step.
- A usage report without a configured context window is skipped entirely.
- Tool call `kind` is derived from the tool name: `read` → `read`, `edit`/`write` → `edit`, `shell` → `execute`, `grep` → `search`, anything else → `other`.
- `edit` calls carry ACP diff blocks (`type: "diff"`, `path`, `oldText`, `newText`) in `content`; the diff blocks are re-sent on the settling update.
- `tool_call_update.rawOutput` on completion is `{ "is_error": <bool> }`.
- Unknown variants are ignored by clients; `MaybeSessionUpdate` in `crates/protocol/src/srud/mod.rs` preserves them verbatim.

### 3.2 SrudAgent status notifications

These are not `session/update` notifications, are not numbered, and carry no transcript item.

| Method | Params | When |
| --- | --- | --- |
| `_srud/unstable/session/mcp_status` | `{ sessionId, state: "connecting"\|"ready"\|"failed", servers: [{ name, state, error? }] }` | On starting MCP connections and each time a server settles; republished when a session with existing connections is loaded or resumed. |
| `_srud/unstable/job/updated` | `{ sessionId, event: "started", job }`, `{ sessionId, event: "settled", job }`, or `{ sessionId, event: "removed", jobId }` | Background job lifecycle. |
| `_srud/unstable/turn/ended` | `{ sessionId, turnId, stopReason, error }` | End of an agent-initiated wake turn, which has no `session/prompt` reply. `error` is `null` when none. |
| `_srud/unstable/session/compaction_delta` | `{ sessionId, delta }` | One streamed chunk of a compaction summary. |
| `_srud/unstable/session/compacted` | `{ sessionId, summary, afterTurns }` | A compaction is durable. |

## 4. SrudAgent extension methods (client → agent)

| Method | Params | Result | Notes |
| --- | --- | --- | --- |
| `_srud/unstable/session/fork` | `{ sessionId, title? }` | `{ sessionId }` | Copies the source log into a new session sharing the same directory. Refused while a turn is active (`INVALID_REQUEST`). |
| `_srud/unstable/session/steer` | `{ sessionId, prompt: ContentBlock[] }` | `{}` | Injects text into an active turn. Text only (`INVALID_PARAMS` for images); requires an active turn (`SESSION_BUSY`). |
| `_srud/unstable/session/regenerate` | `{ sessionId, turnId }` | `{ stopReason, _meta? }` | Discards the latest finished turn's output and answers its input again. Resolves when the replacement turn ends. |
| `_srud/unstable/session/set_title` | `{ sessionId, title }` | `{ title? }` | Empty or whitespace-only clears the title. Broadcasts `session_info_update`. |
| `_srud/unstable/session/config_options` | `{ sessionId }` | `{ configOptions }` | Current selectors for the session. |
| `_srud/unstable/session/compact` | `{ sessionId }` | `{ summary, afterTurns }` | Summarizes and replaces history. Refused while a turn is active (`SESSION_BUSY`). |
| `_srud/unstable/job/kill` | `{ sessionId, jobId }` | `{ outcome: "cancellation-requested"\|"already-finished" }` | Requests cancellation of a background job. |
| `_srud/unstable/skills/list` | `{ cwd? }` | `{ skills: SkillInfo[], conflicts? }` | Lists discovered skills for the workspace. |
| `_srud/unstable/skills/read` | `{ cwd?, name }` | `{ skill: SkillDetail }` | Reads one skill's frontmatter, body, and supporting files. |
| `_srud/unstable/provider/list` | `{}` | `{ providers: ProviderView[], default? }` | Provider catalog with masked keys. |
| `_srud/unstable/provider/set` | `{ provider: ProviderInput }` | catalog | Adds or replaces a provider. |
| `_srud/unstable/provider/delete` | `{ providerId }` | catalog | Removes a provider; clears `default` if it named one of its models. |
| `_srud/unstable/provider/set_default` | `{ model }` | catalog | Sets the model new sessions start from. |
| `_srud/unstable/mcp/list` | `{}` | `{ servers: McpServerSpec[] }` | Reloads `mcp.json` and returns its servers. |
| `_srud/unstable/mcp/set` | `{ server: McpServerSpec }` | `{ servers }` | Adds or replaces by name. |
| `_srud/unstable/mcp/delete` | `{ name }` | `{ servers }` | Removes by name. |
| `_srud/unstable/mcp/import` | `{ servers: McpServerSpec[] }` | `{ servers, added, replaced }` | Atomic multi-server write. |
| `_srud/unstable/mcp/tools` | `{ server: McpServerSpec }` | `{ tools: [{ name, description }] }` | Connects, lists tools, and disconnects. |

`_srud/unstable/session/rollout/read` is defined in `crates/protocol/src/srud/methods.rs` but has no handler; it answers `METHOD_NOT_FOUND`.

Provider methods are intercepted by the Tauri shell (`handle_provider_command` in `crates/desktop/src-tauri/src/lib.rs`) and answered from the shared `ProviderStore`; the agent also registers handlers for hosts that call `Agent::handle` directly.

## 5. Turn-end mapping

| Domain reason | `session/prompt` result | Extra signal |
| --- | --- | --- |
| `Completed` | `stopReason: "end_turn"` | — |
| `Interrupted` | `stopReason: "cancelled"` | — |
| `Blocked` | `stopReason: "end_turn"` | `_meta.srud.turnEndReason: "blocked"` |
| `Error` | JSON-RPC error `-32603` | `message` is the model client's text; `data.detail` repeats it |

A turn recorded in a log is reported on `session/load` in `_meta.srud.turns` as `{ turnId, endReason: "completed"|"interrupted"|"blocked"|"error", error? }`. A turn missing from the list is still running.

`_srud/unstable/turn/ended` uses the same `stopReason` vocabulary: `end_turn` (completed or error, with `error` present), `cancelled`, or `blocked`.

## 6. `session/load` response metadata

`_meta.srud` on the `session/load` result:

| Field | Meaning |
| --- | --- |
| `turns` | `[{ turnId, endReason, error? }]` for every finished turn. |
| `history` | The replayed conversation as an array of `SessionNotification` params, in order. Each entry has a sequence number. Omitted when empty. |
| `lastSeq` | Sequence number of the last entry in `history`. |
| `compaction` | The summary that replaced earlier history, when a compaction happened. |
| `compactionAfterTurns` | Number of replayed turns before the compaction. |

The same updates are also emitted on the `session/update` stream before the response. A client should take the response copy as authoritative: the stream is bounded and may drop updates under load.

## 7. Config options and modes

`configOptions` on `session/new`, `session/load`, `session/resume`, `session/set_config_option`, and `_srud/unstable/session/config_options`:

- **Model option**: `id: "model"`, `category: "model"`, `type: "select"`, `currentValue` (empty when no model is chosen), `options` as provider groups `{ group, name, options: [{ value: "providerId/modelId", name }] }`. A current value that no longer resolves is appended in an `unavailable` group.
- **Thinking option**: `id: "reasoning"`, `category: "thought_level"`, `type: "select"`, ungrouped options with values `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. Present only when the selected model declares thinking; the current value is the projected level for that model.
- **Approval option**: `id: "approval"`, `category: "_approval"`, `type: "boolean"`, `currentValue` `true` (ask before a gated tool call) or `false` (run without asking). Default `true`. Always offered; independent of the provider catalog.

When no providers are configured, the model and thinking options are omitted and the approval option is still returned; a session with nothing at all to offer omits `configOptions` (or returns an empty list on the read method). `session/set_config_option` with an unknown `configId` answers `INVALID_PARAMS`; `model` and `reasoning` on an agent without a provider catalog answer `METHOD_NOT_FOUND`.

`modes` on the same responses: `{ currentModeId, availableModes: [{ id: "read-only", name, description }, { id: "workspace-write", name, description }, { id: "full-access", name, description }] }`. The default is `workspace-write`. `session/set_mode` with an unknown mode answers `INVALID_PARAMS`.

## 8. `_meta.srud`

All SrudAgent-specific metadata lives under `_meta.srud`. Reserved root keys `traceparent`, `tracestate`, and `baggage` are never written. Fields are camelCase and optional.

| Field | On | Meaning |
| --- | --- | --- |
| `cwd` | `session/new` response | The directory the session ended up in. |
| `toolPolicy` | `session/new`, `session/load`, `session/resume` request | `{ deny?, overridable? }`. |
| `seq` | Every `session/update` | Per-session sequence number, starting at 1 without gaps. |
| `turnId` | Updates produced inside a turn | Domain turn id as a string. |
| `stepIndex` | Updates inside a step | One-based step index. |
| `usage` | Usage updates | `{ inputTokens, outputTokens, cachedInputTokens, cacheWriteInputTokens, reasoningOutputTokens }`. |
| `timing` | Usage updates | `{ firstTokenMs, decodeMs }`. |
| `turns` | `session/load` response | Finished turn list (§6). |
| `turnDiscarded` | Empty `session_info_update` | The id of the turn whose output is being taken back. |
| `history` | `session/load` response | Replayed `SessionNotification` params. |
| `lastSeq` | `session/load` response | Last replayed sequence number. |
| `compaction` | `session/load` response | Summary in effect. |
| `compactionAfterTurns` | `session/load` response | Turns before the compaction. |
| `turnEndReason` | `session/prompt` response | `"blocked"` when the standard stop reason cannot carry the reason. |
| `failureKind` | Reserved in the schema | Not currently emitted. |
| `interrupted`, `limit`, `refusal` | Reserved in the schema | Not currently emitted. |

## 9. Error codes

| Code | Constant | Used for |
| --- | --- | --- |
| `-32700` | `PARSE_ERROR` | Malformed JSON payload. |
| `-32600` | `INVALID_REQUEST` | Wrong envelope shape; request before `initialize`; forking a session with an active turn. |
| `-32601` | `METHOD_NOT_FOUND` | Unknown method, including `_srud/*` methods this build does not implement. |
| `-32602` | `INVALID_PARAMS` | Malformed or rejected params: unsupported content blocks, relative `session/list` cwd, invalid cursor, mismatched `cwd` on load/resume, unknown config option, unknown or unadvertised mode, missing model, model no longer configured, unknown skill, invalid provider/MCP configuration, regenerating a non-latest turn, compacting empty history, invalid tool policy id, etc. |
| `-32603` | `INTERNAL_ERROR` | Turn ended with `Error` (with `data.detail`); shutdown refusals; log write failures; failed compaction; failed fork; failed provider/MCP I/O. |
| `-32002` | `SESSION_NOT_FOUND` | Unknown session id; `data.sessionId` carries the requested id. |
| `-32003` | `TURN_NOT_FOUND` | Defined for `session/cancel` targeting a non-active turn; not currently returned. |
| `-32004` | `SESSION_BUSY` | Session already has an active turn; steer without one; delete/close while a turn is active; compaction during a turn. |
| `-32005` | `CONFIG_ERROR` | Defined for an invalid model/mode/policy combination; not currently returned (those refusals use `INVALID_PARAMS`). |

Provider and MCP refusals that stem from a validation rule include `data: { kind, params }`, where `kind` names the rule and `params` carries the values for client-side wording. The `message` is the fallback sentence.
