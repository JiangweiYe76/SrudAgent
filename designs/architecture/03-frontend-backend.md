# 03 · Frontend–Backend Communication

How the desktop React webview talks to the Rust backend. The contract is ACP v1; the transport is Tauri IPC, a custom ACP transport that carries standard JSON-RPC 2.0 envelopes.

Relevant code: `crates/desktop/src-tauri/src/lib.rs`, `crates/desktop/src/lib/acp.ts`, `crates/desktop/src/lib/sessionStore.ts`, `crates/protocol/src/transport/tauri.rs`, `crates/server/src/agent/mod.rs`.

## 1. Transport surface

The Tauri shell exposes six commands. Two of them form the ACP transport; the rest are host capabilities outside the protocol.

| Command | Direction | Purpose |
| --- | --- | --- |
| `rpc_request` | webview → shell | Sends a JSON-RPC request `{ jsonrpc: "2.0", id, method, params }` and returns the JSON-RPC reply `{ jsonrpc, id, result?, error? }`. |
| `rpc_client_notify` | webview → shell | Sends a JSON-RPC notification `{ jsonrpc: "2.0", method, params }`. No reply. Used for `session/cancel`. |
| `rpc_notify` (event) | shell → webview | Emits every agent notification: `session/update`, SrudAgent status notifications, and compaction notifications. |
| `settings_load` / `settings_save` | webview ↔ shell | Reads and writes desktop settings (`settings.json`); saving also updates the agent's parallel tool call limit. Not part of ACP. |
| `read_image_file` | webview → shell | Reads an image file by path, with MIME detection and a byte limit, for clipboard and message image references. |
| `read_clipboard` | webview → shell | Reads the system clipboard (Linux via GTK; other platforms return `unreadable`). |

`rpc_request` and `rpc_client_notify` are thin wrappers over `Agent::handle` and `Agent::handle_notification` in `crates/server/src/agent/mod.rs`. Protocol failures are encoded inside the JSON-RPC reply; the Tauri `Result` only reports transport failure.

### 1.1 Request path

1. `acp.ts` assigns a monotonically increasing numeric `id` per request and invokes `rpc_request` with a `RpcRequest` payload.
2. The shell checks whether the method starts with `_srud/unstable/provider/`. If so, it answers directly from the shared `ProviderStore` (`handle_provider_command`); otherwise it calls `state.0.handle(payload)`.
3. `Agent::handle` requires `initialize` to have completed; any other request before it answers `INVALID_REQUEST`.
4. The method table (`MethodTable::builtin` in `crates/server/src/agent/methods.rs`) dispatches to the handler. Unknown methods answer `METHOD_NOT_FOUND`.
5. The reply is returned as `RpcReply`. `acp.ts` rejects with `RpcFailure` when `error` is present, preserving `code`, `message`, and `data`.

`session/prompt` resolves only when the turn ends. The `invoke` promise stays pending for the whole turn; `stopReason` (plus optional `_meta.srud.turnEndReason`) is the result.

### 1.2 Notification path

The shell owns two broadcast pumps, both started in `setup`:

- `spawn_notify_pump` subscribes to `Agent::subscribe()` (`session/update` notifications) and emits each as `rpc_notify`.
- `spawn_status_pump` subscribes to `Agent::subscribe_status()` (non-transcript notifications) and emits each as `rpc_notify`.

Both use a bounded broadcast channel (`CHANNEL_CAPACITY = 512` in `crates/server/src/events.rs`). A lagging subscriber loses the oldest notifications; the gap is detected by the client through `_meta.srud.seq` (see §3).

Notification envelopes on `rpc_notify`:

- `session/update`: `{ jsonrpc, method: "session/update", params: SessionNotification }` where `SessionNotification` carries `sessionId`, `update`, and `_meta` (with `_meta.srud.seq`, `_meta.srud.turnId`, `_meta.srud.stepIndex`, and usage/timing where applicable).
- SrudAgent status notifications: `{ jsonrpc, method: "_srud/unstable/...", params }`. These are not numbered and are not transcript items.

### 1.3 Why Tauri IPC is a valid ACP transport

ACP requires a custom transport to preserve JSON-RPC message format and lifecycle ordering, and asks that its connection setup be documented. Tauri IPC satisfies this:

- **Bidirectional**: `invoke` carries client-to-agent messages; `rpc_notify` carries agent-to-client notifications.
- **JSON-RPC envelopes**: every payload is a standard request, response, or notification object.
- **Lifecycle**: `initialize` → `session/new` or `session/load` → `session/prompt` → `session/update`* → response, in order.
- **Connection**: the connection begins when the webview loads and registers `onNotify`; it ends when the webview is destroyed. There is no reconnect handshake; a reloaded webview starts again with `initialize` and rebuilds sessions from `session/list` and `session/load`.

## 2. Connection lifecycle

### 2.1 Startup

`useSessionStore.init()` (`crates/desktop/src/lib/sessionStore.ts`) performs, once per app start:

1. `initialize` with `protocolVersion: 1` and empty `clientCapabilities`.
2. Register `onNotify` to dispatch incoming notifications.
3. `session/list` with `{}` to obtain live and stored sessions.
4. Map each listed session into a sidebar row; open the first one, which triggers `session/load`.

If `initialize` or `session/list` fails, the error is stored in `startupError` and shown on the startup surface. A session that fails to load records `loadError` on that row instead.

If `session/list` returns nothing, the store creates one local draft with no `backendId`. A draft becomes a backend session on its first prompt through `session/new`.

### 2.2 Opening a session

`select(id)` on a session with a `backendId` calls `startLoad(id, false)`:

1. Marks the session as replaying (`beginReopen`) and increments `reopeningCount`.
2. Clears the sequence baseline for the session.
3. Sends `session/load` with `{ sessionId, cwd, mcpServers }`, where `mcpServers` is the current catalog from `_srud/unstable/mcp/list`.
4. While the request is in flight, streamed `session/update` notifications for the session are buffered.
5. When the reply arrives:
   - stores the replayed turn ends (`_meta.srud.turns`);
   - flushes buffered streamed updates, then replaces the transcript with the response copy (`_meta.srud.history`);
   - applies compaction state (`_meta.srud.compaction`, `compactionAfterTurns`);
   - seeds the sequence counter from `_meta.srud.lastSeq`;
   - applies the model, thinking, approval, and sandbox selectors from the response;
   - closes replayed turns named in `turns`; a turn absent from `turns` stays open.
6. A `SESSION_NOT_FOUND` (`-32002`) reply removes the row; any other failure stores `loadError`.

The desktop client always uses `session/load`, not `session/resume`. `session/resume` is implemented by the agent for clients that already hold the conversation; the desktop rebuilds from the log on every open.

### 2.3 Creating a session

The first prompt in a draft calls `session/new` with `{ cwd, mcpServers }`:

- `cwd` is the directory chosen in the workspace picker, or the empty string. The agent treats an empty or unusable path as "not chosen" and creates a workspace under `$SRUD_HOME/workspaces/<session-id>`.
- `mcpServers` is the current MCP catalog from `_srud/unstable/mcp/list`.

The reply carries `sessionId`, `configOptions` (model, thinking, and approval options), `modes` (sandbox modes), and `_meta.srud.cwd` (the directory the session actually works in). The store then applies the draft's model/thinking/approval choices through `session/set_config_option` if they differ from the defaults, and sends `session/prompt`.

### 2.4 Deleting and closing

- `session/delete` removes the row only after the agent confirms; a failure keeps the row. Drafts are removed locally.
- `session/close` is implemented by the agent (interrupts and forgets the live session, keeping its log) but the desktop does not call it.

## 3. Sequencing and loss recovery

Every `session/update` notification for a session is stamped with `_meta.srud.seq`: a per-session counter starting at 1, shared by turn updates, title updates, config-option updates, and replayed updates (`SeqCounter` in `crates/server/src/events.rs`).

The frontend (`crates/desktop/src/lib/session/replay.ts`):

- keeps the last applied sequence per backend session;
- ignores an update whose sequence is less than or equal to the last applied one (for example a replayed notification that arrives after the `session/load` response copy);
- applies an update whose sequence skips ahead, and schedules a repair;
- defers repair while a turn is running or while a load is in flight; repair runs after the turn closes or the load settles;
- repairs by calling `session/load` again, up to `MAX_REPAIRS = 3` per open; after that it shows an error toast instead of retrying.

Status notifications (`_srud/unstable/...`) and `session/update` notifications share `rpc_notify`; the frontend dispatches on `method`. `session/update` is the only notification that carries `sessionId` inside `params` and a sequence number.

## 4. Streamed updates in the frontend

`onNotify` (`sessionStore.ts`) routes by method:

| Method | Handler |
| --- | --- |
| `session/update` | Sequence check, then `applyUpdate` (batched per animation frame outside tests) |
| `_srud/unstable/session/mcp_status` | `applyMcpStatus` |
| `_srud/unstable/job/updated` | `applyJobUpdate` |
| `_srud/unstable/turn/ended` | `applyTurnEnded` |
| `_srud/unstable/session/compaction_delta` | `applyCompactionDelta` |
| `_srud/unstable/session/compacted` | `applyCompacted` |

Updates are applied in arrival order. Production batches state writes per animation frame (`enqueueUpdate`) to avoid re-rendering per chunk; tests apply synchronously.

## 5. Reverse requests

- In `workspace-write`, the agent sends `session/request_permission` before a tool call whose risk is not read-only. Read-only tools never ask, and neither do the `read-only` and `full-access` modes: the sandbox is the boundary there.
- A reverse request travels on `rpc_notify` like a notification, distinguished by its `id`; the frontend answers through the `rpc_respond` command with `{ outcome: { outcome: "selected", optionId } }` or `{ outcome: { outcome: "cancelled" } }`.
- `PermissionDialog` renders the waiting request as a card above the composer, and only for the session on screen: another session's request waits in the store until that session is opened again. The card's option buttons answer it; stopping a turn answers that session's waiting request with `cancelled` before `session/cancel`. The card takes focus when it appears and returns it to the element that held it before once the request is settled; while focused, `Enter` answers `allow_once` and `Escape` answers `reject_once`, and `Enter` on one of the buttons is left to the button itself.
- "Always" choices are remembered per session: by tool name for fixed tools, by program plus plain subcommand for shell, and not offered for commands that chain, pipe, redirect, or expand, or whose program is a wrapper such as `env` or `sudo`.

## 6. Notification dispatch rules

- **Multiplexing**: every `session/update` and status notification carries `sessionId`; the frontend routes to the matching session by `backendId`.
- **Ordering**: the agent emits notifications from one hub per session; the client consumes them in arrival order.
- **Chunk identity**: assistant and reasoning chunks carry `messageId`; the frontend groups chunks by it.
- **Turn identity**: every turn-produced update carries `_meta.srud.turnId`; the frontend files updates under that turn.
- **Step identity**: updates inside a step carry `_meta.srud.stepIndex` (1-based).
- **Unknown variants**: ignored.
- **No client-side timeout**: an in-flight `session/prompt` has no timeout; cancellation is an explicit `session/cancel` notification.
