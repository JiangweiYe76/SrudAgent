# 01 · System Overview

Layering, crate boundaries, process topology, transports, and where state lives.

## 1. Layers

```
┌──────────────────────────────────────────────────────────────┐
│ Client layer                                                 │
│   Desktop (Tauri v2 + React)                                 │
│   ACP v1 client over a custom transport (Tauri IPC)          │
│   Presents state and sends input; holds no runtime logic.    │
└───────────────────────────┬──────────────────────────────────┘
                            │ ACP v1 (JSON-RPC 2.0 envelopes)
                            │ transport: crates/protocol/src/transport/tauri.rs
                            ▼
┌──────────────────────────────────────────────────────────────┐
│ Agent layer — crates/server                                  │
│   initialize · session/* · session/prompt · session/update   │
│   _srud/unstable/* extensions · session registry · provider  │
│   catalog · MCP catalog                                      │
└───────────────────────────┬──────────────────────────────────┘
                            │ in-process calls across trait boundaries
                            ▼
┌──────────────────────────────────────────────────────────────┐
│ Runtime layer — crates/core                                  │
│   Session · turn loop · tool registry · prompt assembly ·    │
│   compaction · background jobs · session log · model client  │
│   interface                                                  │
└───────────────────────────┬──────────────────────────────────┘
                            │ HTTPS / SSE
                            ▼
┌──────────────────────────────────────────────────────────────┐
│ External                                                     │
│   Model API (OpenAI-compatible chat completions)             │
│   MCP servers (stdio, Streamable HTTP)                       │
│   Filesystem · shell processes (sandboxed)                   │
└──────────────────────────────────────────────────────────────┘
```

Design constraints:

- **The client layer is thin.** The desktop frontend talks to the agent only through ACP methods and notifications. It never calls the runtime directly.
- **The agent layer owns wire identity.** It maps opaque `sessionId` strings to core sessions, converts runtime events to `session/update` notifications, and attaches `_meta.srud`.
- **The runtime layer is client-agnostic.** `crates/core` produces `Event` values and records `SessionEvent` values; it has no notion of ACP, Tauri, or the desktop UI.
- **The protocol layer is the single type contract.** `crates/protocol` defines ACP types (re-exported from `agent-client-protocol-schema` where applicable), SrudAgent extensions, and transport envelopes.

## 2. Crates

| Crate | Responsibility | Key modules |
| --- | --- | --- |
| `crates/protocol` | ACP v1 types, `_srud/*` request/response types, `_meta.srud` payload, error codes, transport envelopes | `acp/capabilities.rs`, `acp/methods.rs`, `srud/methods.rs`, `srud/meta.rs`, `srud/turn_end.rs`, `error.rs`, `transport/tauri.rs`, `transport/stdio.rs` |
| `crates/core` | Session state, turn loop, prompt and context assembly, tool registry and built-in tools, compaction, background jobs, session log, model client trait, skills | `session.rs`, `session_event.rs`, `session_log.rs`, `session_store/`, `turn/`, `tools.rs`, `tools/`, `prompt.rs`, `context.rs`, `compact.rs`, `jobs.rs`, `skills.rs`, `client.rs`, `types.rs` |
| `crates/client` | OpenAI-compatible chat completions adapter with SSE streaming and thinking support | `openai.rs` |
| `crates/mcp` | MCP client: stdio and Streamable HTTP transports, tool discovery, tool calls | `lib.rs`, `transport.rs`, `tools.rs` |
| `crates/sandbox` | Sandbox level vocabulary and platform command wrapping | `lib.rs`, `platform.rs` |
| `crates/sandbox-launcher` | Windows restricted-token launcher binary used by the sandbox | `main.rs` |
| `crates/server` | ACP agent: method dispatch, session registry, restore/fork, provider catalog, MCP catalog and per-session MCP lifecycle, tool policy, skills advertising | `agent/`, `sessions/`, `providers/`, `convert/`, `config.rs`, `events.rs`, `mcp_config.rs`, `tools.rs`, `tools_config.rs` |
| `crates/desktop` | Tauri shell and React frontend | `src-tauri/src/lib.rs`, `src/lib/acp.ts`, `src/lib/sessionStore.ts`, `src/lib/session/`, `src/components/` |

Dependency direction:

```
desktop/src-tauri ──► server, core, client, protocol
server ──► core, mcp, protocol
core ──► sandbox
client ──► core (ModelClient trait types)
mcp ──► core (tool types)
```

`crates/protocol` has no dependency on the other workspace crates. `crates/core` does not depend on `crates/server`. There are no dependency cycles.

## 3. Process topology

### 3.1 Desktop (single process)

The desktop application embeds the agent as a library. One OS process hosts:

- the Tauri Rust shell (`crates/desktop/src-tauri`), which builds an `Agent` in `setup` and manages it as Tauri state;
- the React webview, which communicates with the shell through Tauri commands and events;
- the agent and runtime, running on the Tauri async runtime.

Shell commands and MCP stdio servers run in child processes. The runtime itself is one process.

```
desktop process
├── webview (React)
│     ↕ invoke / event (Tauri IPC)
├── Tauri Rust shell
│     ├── Agent (crates/server)
│     └── runtime (crates/core)
├── child: shell tool processes (sandboxed)
└── child: MCP stdio servers
```

### 3.2 Other topologies

A standalone server process, a CLI client, and a WebSocket transport are not implemented. The transport module `crates/protocol/src/transport/stdio.rs` defines JSON-RPC line framing over stdio, but no binary currently drives it. The agent's dispatch surface (`Agent::handle` and `Agent::handle_notification`) is transport-independent, so a different host could call it with the same JSON-RPC envelopes.

## 4. Transports

ACP is transport-agnostic; a custom transport must preserve JSON-RPC envelopes and lifecycle ordering. SrudAgent implements one transport today.

| Transport | Status | Direction | Framing |
| --- | --- | --- | --- |
| Tauri IPC | Implemented, used by desktop | Bidirectional | `rpc_request` command (client → agent request), `rpc_client_notify` command (client → agent notification), `rpc_notify` event (agent → client notification) |
| stdio | Types defined, no driver | Bidirectional | Newline-delimited JSON-RPC (`crates/protocol/src/transport/stdio.rs`) |
| WebSocket | Not implemented | — | — |

Tauri IPC is a custom ACP transport: it carries standard JSON-RPC 2.0 request, response, and notification envelopes and preserves the `initialize` → `session/new` → `session/prompt` → `session/update`* → response lifecycle. Details are in [03-frontend-backend.md](03-frontend-backend.md).

## 5. State and storage

State ownership follows one rule: **the session log is the authority for a session's conversation; everything else is derived or configuration.**

```
$SRUD_HOME/                         (SRUD_HOME overrides the default config directory)
├── sessions/YYYY/MM/DD/session-<timestamp>-<session-id>.jsonl
│   └── <log name>.attachments/     image files referenced by the log
├── workspaces/<session-id>/        default workspace for sessions without a chosen cwd
├── providers.json                  provider catalog and default model
├── mcp.json                        MCP server catalog
├── tools.json                      built-in tool policy (optional)
└── settings.json                   desktop settings (written by the Tauri shell)
```

- **Session log**: append-only JSONL, written before the corresponding notification is emitted. Reload and repair rules are in [07-persistence.md](07-persistence.md).
- **In-memory session registry**: `SessionManager` in `crates/server/src/sessions/mod.rs`. It holds live sessions and their log writers. It is emptied on process exit and rebuilt on demand from logs via `session/load` or `session/resume`.
- **Provider catalog**: `ProviderStore` in `crates/server/src/providers/store.rs`, shared between the Tauri shell (settings panel commands) and the agent (model resolution). See [08-provider-model-management.md](08-provider-model-management.md).
- **MCP catalog**: `McpStore` in `crates/server/src/agent/mcp_admin.rs`, stored in `mcp.json`. See [mcp/README.md](../mcp/README.md).
- **Tool policy**: `tools.json`, loaded through `load_tool_policy` in `crates/server/src/tools_config.rs`. See [tools/README.md](../tools/README.md).
- **Skills**: discovered from the filesystem at session start; not persisted. See [skills/README.md](../skills/README.md).

There is no SQLite index and no event buffer. Listing sessions walks the log directory and summarizes logs; loading a session reads its log.

## 6. Capability summary

Implemented in the current build:

- ACP v1 handshake, `session/new`, `session/load`, `session/resume`, `session/list`, `session/close`, `session/delete`, `session/prompt`, `session/cancel`, `session/set_config_option`, `session/set_mode`, `session/update` streaming.
- SrudAgent extensions: session fork, steer, regenerate, compact, rename, config-option refresh, background job updates and kill, MCP catalog management, provider management, skills catalog, session MCP status, compaction notifications, turn-ended notification for agent-initiated turns.
- Model selection, thinking level, and the per-session approval switch via ACP `configOptions`; sandbox mode via ACP `modes`.
- Streaming text and reasoning, tool calls with streaming arguments, token usage and timing, background shell jobs.
- Session persistence, crash repair on load, image attachments, session fork, history compaction.
- MCP tools over stdio and Streamable HTTP; per-session MCP connections; MCP catalog management.
- Filesystem skills with progressive loading through the `skill` tool.
- Approval prompts: in `workspace-write`, a non-read-only tool call waits for `session/request_permission` while the session's `approval` option is on (the default), answered through `rpc_respond`. MCP tools the server marks `readOnlyHint: true` are registered as read-only and skip the prompt.

Not implemented:

- stdio transport driver and CLI client.
- SQLite index or search.
- Multi-agent, plugin system, WebSocket transport.
