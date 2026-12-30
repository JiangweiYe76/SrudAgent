# MCP

Model Context Protocol integration: a client library in `crates/mcp`, a per-session connection lifecycle in `crates/server/src/agent/mcp.rs`, and a server catalog in `crates/server/src/mcp_config.rs` / `agent/mcp_admin.rs`.

## 1. Scope

- Transports: **stdio** (child process) and **Streamable HTTP**. SSE and ACP transports are not declared and are refused.
- Capabilities advertised: `mcpCapabilities: { http: true, sse: false }`. Stdio is the baseline and is not declared.
- A session's servers are supplied by the client on `session/new`, `session/load`, and `session/resume` (`mcpServers`). The agent connects them in the background.
- The catalog file `mcp.json` is where the desktop client keeps the list between sessions; it is not read implicitly by sessions.
- No OAuth flow, no sampling, no client-side elicitation or task polling.

## 2. Client library

`crates/mcp` wraps `rmcp`:

- `Transport` (`transport.rs`): `Stdio(ServerCommand)` or `Http(HttpEndpoint)`.
  - `ServerCommand` holds program, args, extra env, and an optional working directory. For a session, the working directory is the session's `cwd`, so relative paths resolve where the conversation works.
  - `HttpEndpoint` holds a URL and custom headers; header names and values are validated before the transport is built (`McpError::Endpoint`).
- `Client` (`client.rs`): `connect` performs the MCP handshake, `list_tools` follows pagination cursors, `tool_info` returns names and descriptions, `call_tool` runs one tool. Responses that require client input or task polling are reported as `McpError::Unsupported`. `instructions()` returns the server's handshake instructions when non-blank. Dropping the client closes the connection and stops a server it spawned.
- `connect_server` (`tools.rs`): connects, lists tools, and wraps each as an agent tool named `mcp__<server>__<tool>`.
  - Characters outside `[A-Za-z0-9_-]` in the server name become `_`; one underscore per character, so `my server` yields `mcp__my_server__…`.
  - The tools hold the connection alive. A server that declares no tools is closed immediately; its instructions, if any, are kept as text.
  - Calling a tool maps text blocks to output, images to `ImagePart` plus an `[image: mime]` marker, audio to `[audio: mime]`, resources to text or `[resource: uri]`, resource links to `uri (name)`, and unknown blocks to a placeholder. Empty content falls back to `structured_content`. A result with `isError: true` becomes a failed outcome (`[tool error] …`). Cancellation returns a failed outcome naming the tool. Transport errors become failed outcomes naming the server, so the turn continues.

## 3. Session lifecycle

`McpService` (`crates/server/src/agent/mcp.rs`):

1. **Start**: called by `session/new` before the response, and by `session/load` / `session/resume` through `attach_if_needed`.
   - Transports are resolved synchronously; an unsupported transport fails the request with `INVALID_PARAMS` (for `session/new`, the session is removed before the error returns).
   - The session is marked connecting and an initial status is broadcast with every server `connecting`.
   - Connections run in a spawned task: at most `MAX_CONCURRENT_CONNECTS = 4` at once, `START_TIMEOUT = 30s` per server.
2. **Status**: after each server settles, `_srud/unstable/session/mcp_status` is broadcast with the aggregate and per-server states. The aggregate is `connecting` while any server is still pending, `failed` when all failed, otherwise `ready`. Per-server errors carry the failure text.
3. **Attach**: when all connections settle:
   - tools from connected servers are wrapped as `RegisteredTool` with `ToolSource::Mcp(name)`; one whose declaration carries `annotations.readOnlyHint: true` gets `Risk::ReadOnly`, every other gets `Risk::Unknown`;
   - the session's tool policy (client-supplied, else the agent's `tools.json` policy) is applied by `crate::tools::rebuild`;
   - if two servers declare the same tool name, every server is marked failed and the session keeps no MCP tools;
   - if no server connected, the session is marked failed with the joined error list;
   - otherwise the rebuilt registry, server instructions, failures, and diagnostics are stored on the session.
4. **Instructions**: connected servers' non-empty instructions become one `MCP servers` prompt section (`## <server>` per server) added to the turn's profile.
5. **Startup wait**: `await_startup` waits up to `STARTUP_WAIT = 5s` for the initial connection round, once per session. A turn that opens a session records and announces its opening before the wait, so the env-context block and input reach the client at once; the wait only holds the model request, and a server still connecting when it ends is simply absent from that turn.
6. **Re-open**: a live session whose phase is `connecting` or `ready` keeps its connections; `attach_if_needed` only republishes the last status. A session whose servers all failed is retried with the list from the new request.
7. **Tools per turn**: the turn resolves the session's MCP registry (falling back to the agent's builtin registry) when the turn starts, so a `session/load` during a turn does not change the tool set mid-turn.
8. **Cleanup**: `session/delete` and `session/close` drop the live session and abort a pending connect task; dropping the stored tools drops the connections and stops spawned servers.

Connections are not written to the session log. A restored session reconnects only from the `mcpServers` list in its `session/load` or `session/resume` request.

## 4. Catalog file

`$SRUD_HOME/mcp.json` (`crates/server/src/mcp_config.rs`):

```json
{
  "version": 1,
  "servers": [
    { "name": "docs", "command": "npx", "args": ["-y", "docs-mcp"], "env": { "TOKEN": "…" } },
    { "name": "remote", "url": "https://example.test/mcp", "headers": { "Authorization": "Bearer …" } }
  ]
}
```

Rules:

- No transport tag in the file: a server with `command` is started; one with `url` is dialed. Both or neither is refused.
- `version` may be omitted; a version other than `1` is refused.
- Unknown fields are refused (`deny_unknown_fields`), so a typo fails the load instead of silently dropping a field.
- `name` matches `[A-Za-z0-9_-]+`, is non-blank, and is unique case-insensitively.
- A stdio server needs a non-blank `command`; an HTTP server needs an `http://` or `https://` URL.
- `env` and `headers` are objects; blank entry names and duplicate entry names are refused.
- Order is preserved as written. Writes go through a temp file and rename; a failed write changes nothing in memory.
- A missing file means no servers. A malformed file is a parse error on load; the desktop falls back to an empty store (`McpStore::empty`) and replaces the file only on the next save.

The store caches the list in memory. `reload` re-reads the file so hand edits are visible when the panel opens; `list` always reloads. `upsert` replaces a server with the same name case-insensitively. `import` validates the whole batch before writing, treats an existing name as a replacement, and refuses duplicates within the batch.

## 5. Catalog methods

| Method | Params | Result |
| --- | --- | --- |
| `_srud/unstable/mcp/list` | `{}` | `{ servers: McpServerSpec[] }` |
| `_srud/unstable/mcp/set` | `{ server: McpServerSpec }` | `{ servers }` |
| `_srud/unstable/mcp/delete` | `{ name }` | `{ servers }` |
| `_srud/unstable/mcp/import` | `{ servers: McpServerSpec[] }` | `{ servers, added, replaced }` |
| `_srud/unstable/mcp/tools` | `{ server: McpServerSpec }` | `{ tools: [{ name, description }] }` |

`McpServerSpec` on the wire is tagged: `{ transport: "stdio", name, command, args, env: [{ name, value }] }` or `{ transport: "http", name, url, headers: [{ name, value }] }`. The catalog file converts between the tagged wire shape and its untagged storage shape.

`mcp/tools` is a probe: it connects from the request's spec without saving it, lists the tools, and drops the connection. It times out after `PROBE_TIMEOUT = 30s` and answers `INTERNAL_ERROR` with the failure text.

Errors:

- validation failures and unknown names → `INVALID_PARAMS` with `data: { kind, params }`, where `kind` is one of `blank-name`, `bad-name`, `no-transport`, `two-transports`, `blank-command`, `bad-url`, `blank-entry-name`, `duplicate-entry`, `duplicate-name`, `unknown-server`;
- config-directory, I/O, and parse failures → `INTERNAL_ERROR`;
- when the agent was not given a store, all five methods answer `METHOD_NOT_FOUND`.

## 6. Relationship to the frontend

The desktop keeps the catalog in React state loaded through `src/lib/mcpServers.ts` and sends the full server list on every `session/new` and `session/load`. The MCP panel edits `mcp.json` through `_srud/unstable/mcp/*`, validates specs locally with the same rules, offers an import dialog, and shows per-session connection status from `_srud/unstable/session/mcp_status` and discovered tools from `_srud/unstable/mcp/tools`.
