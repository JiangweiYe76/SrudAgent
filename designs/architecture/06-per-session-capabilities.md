# 06 · Per-Session Capabilities

What can differ between sessions and how each value travels on the wire or into the model request. The guiding split: **selection** of a capability goes over standard ACP (`configOptions`, `modes`, `mcpServers`); **administration** and SrudAgent-specific data go over `_srud/unstable/*`; **skills and tool policy** are resolved inside the agent.

## 1. Summary

| Capability | Selected / supplied by | Wire surface | Persisted in log |
| --- | --- | --- | --- |
| Working directory | client at `session/new` | `cwd` param; `_meta.srud.cwd` result | `Session` record |
| Model | client, or catalog default at creation | `configOptions` id `model`; `session/set_config_option` | `Model` record |
| Thinking level | client | `configOptions` id `reasoning`; `session/set_config_option` | `Thinking` record |
| Sandbox mode | client | `modes`; `session/set_mode`; `current_mode_update` | `Sandbox` record |
| Approval | client | `configOptions` id `approval` (boolean, category `_approval`); `session/set_config_option` | `Approval` record |
| Tool policy | client or `tools.json` | `_meta.srud.toolPolicy` on new/load/resume | not persisted |
| Skills | filesystem, per workspace | `_srud/unstable/skills/*` for the UI; catalog in the system instruction | not persisted (catalog reflected in `System` record) |
| MCP servers | client on new/load/resume | `mcpServers` param; `_srud/unstable/session/mcp_status`; `_srud/unstable/mcp/*` for the catalog | not persisted |
| Background jobs | runtime | `_srud/unstable/job/updated`, `job/kill` | not persisted (job items are in history) |
| Title | agent (first prompt) or client | `session_info_update`; `_srud/unstable/session/set_title` | `Title` record |
| Instruction | agent | never on the wire as a field; stored in the log | `System` record |

## 2. Working directory

`session/new` takes `cwd`. The agent uses it when it is an existing absolute directory; an empty, missing, file, or relative path yields an agent workspace at `$SRUD_HOME/workspaces/<session-id>`. The directory actually used is returned as `_meta.srud.cwd`.

Forks share the source's directory (unless the source's directory no longer exists, in which case the fork gets its own workspace). `session/load` and `session/resume` compare the `cwd` param with the recorded directory: an existing directory that differs is refused with `INVALID_PARAMS`; an empty or unusable `cwd` is treated as "not chosen" and the recorded directory is used.

`session/list` filters by `cwd` when given; a relative path is refused with `INVALID_PARAMS`.

## 3. Model and thinking

Both are ACP config options (`crates/server/src/agent/model.rs`, `crates/server/src/providers/store.rs`).

- `session/new` records the catalog default (`providers.json` `default`) if it still resolves; otherwise the session starts with no model. A session with no model and no host-fixed client is refused on prompt with `INVALID_PARAMS` ("no model yet").
- `session/set_config_option` with `configId: "model"` resolves the value before recording it. An unknown reference is refused; the `Model` record is written; the stored thinking level is then re-projected onto the new model's levels.
- The `reasoning` option is offered only when the selected model declares thinking. Its options are the levels the model declares; `currentValue` is the projected level. Setting a level the model does not declare is refused.
- Changing the model in one session never changes the catalog default. The default is changed only by `_srud/unstable/provider/set_default`.
- The client is built per turn (`resolve_client`), so a switch takes effect on the next turn and a turn runs on the model chosen when it started. A model deleted while a session names it makes that session's prompts fail with `INVALID_PARAMS` rather than silently running on another model.

Details of the catalog, masking, and validation are in [08-provider-model-management.md](08-provider-model-management.md).

## 4. Sandbox mode

Carried as an ACP session mode, not a config option (`crates/server/src/agent/mode.rs`):

- advertised modes: `read-only`, `workspace-write` (default), and `full-access`;
- `session/set_mode` records a `Sandbox` log entry and broadcasts `current_mode_update`;
- the level is applied to the tool context (`SandboxPolicy`) and to file-writing tools' write-root checks;
- the tool list does not change with the sandbox mode: `write` and `edit` stay offered, and under `read-only` their execution is refused with a message naming the mode and asking the user to switch modes;
- the mode is reported to the model in `<env-context>` / `<env-context-update>`, so a read-only session can tell the user to switch modes.

See [sandbox/README.md](../sandbox/README.md).

Approval is a separate session config option (`crates/server/src/agent/permission.rs`): `id: "approval"`, category `_approval`, boolean, default `true`. `session/set_config_option` records an `Approval` log entry, updates the session, and broadcasts `config_option_update`. In `workspace-write` the gate asks before a gated tool call only while the option is `true`; `read-only` and `full-access` ignore it. A fork starts with the default (`true`) and records that choice, like the sandbox mode.

## 5. Tool policy

The tool policy decides which offered tools survive and how name clashes resolve (`ToolPolicy` in `crates/core/src/tools.rs`).

Sources, in precedence order: builtin, plugin (no plugin source exists in this build), MCP. Builtin wins a name clash unless the policy lists the builtin id in `overridable`.

Where the policy comes from:

1. `_meta.srud.toolPolicy = { deny?: string[], overridable?: string[] }` on `session/new`, `session/load`, or `session/resume`. Ids parse as `builtin/<name>`, `mcp:<server>/<name>`, or `plugin:<plugin>/<name>`; an invalid id refuses the request with `INVALID_PARAMS`.
2. Otherwise the agent's policy loaded from `$SRUD_HOME/tools.json` (`tools_config::load`). A missing file means no restrictions; an unknown key or invalid id is a parse error at load time.

The policy is applied when the session's registry is built: once for builtins at session setup, and again when MCP tools arrive. MCP connections use the session's policy when it was supplied, otherwise the agent's fallback policy. The policy is not written to the session log; a restored session gets it again from the load/resume request or from `tools.json`.

See [tools/README.md](../tools/README.md).

## 6. Skills

Skills are discovered from the filesystem, not selected over the wire:

- roots, nearest first: `<cwd>/.srud/skills`, `<cwd>/.agents/skills`, `$SRUD_HOME/skills` (or `~/.srudagent/skills`), `~/.agents/skills`;
- at prompt time the agent renders the model-visible catalog (one `name: description` line per skill) into the `Skills` section of the session instruction;
- the model loads a body on demand through the builtin `skill` tool;
- the desktop UI lists and reads skills through `_srud/unstable/skills/list` and `_srud/unstable/skills/read`.

When the catalog changes between turns (a skill added or removed), the runtime inserts an `<env-context-update>` context block rather than rewriting the settled system instruction. See [skills/README.md](../skills/README.md).

## 7. MCP servers

Per-session MCP connections are supplied by the client on `session/new`, `session/load`, and `session/resume` as the ACP `mcpServers` array.

- The desktop builds that array from the catalog it manages through `_srud/unstable/mcp/*` (stored in `$SRUD_HOME/mcp.json`).
- `session/new` registers the session and returns; connections run in the background (at most 4 concurrently, 30-second start timeout each). The first turn records its opening before waiting up to 5 seconds for them, so its model request carries the tools the session started with.
- Status is published as `_srud/unstable/session/mcp_status`; the aggregate is `ready` if at least one server connected, `failed` if none did, `connecting` while any is pending.
- A server that connected contributes tools named `mcp__<server>__<tool>` and optional usage instructions under the `MCP servers` instruction section.
- A session that already has connections keeps them; a session whose servers all failed is retried on load/resume. A re-attach republishes the last status.
- Connections are not recorded in the session log. A restored session reconnects only from the `mcpServers` list in the load/resume request; without it the session runs with builtin tools only.

See [mcp/README.md](../mcp/README.md).

## 8. Background jobs

Jobs belong to the session's `JobBoard` (`crates/core/src/jobs.rs`) and are not persisted. The log does contain the tool calls and results that started or read them. On restore, the agent scans the log for job ids the session referenced but that are no longer running and seeds placeholder records (`seed_lost_jobs` in `crates/server/src/sessions/jobs.rs`) so the client can still show them as lost rather than missing.

## 9. Title

The first prompt of an untitled session sets the title to the first 60 characters of its text (normalised to one line) and broadcasts `session_info_update`. `_srud/unstable/session/set_title` sets or clears it; a blank title clears it. The title is recorded as a `Title` log entry.

## 10. Instruction and context updates

A session renders its system instruction once and records it as a `System` log entry. Later environment changes are not written into the instruction. Instead, before a user message the runtime compares the settled instruction with what it would render now (`prompt::context_changes`) and inserts an `<env-context-update>` block when:

- the date is more than an hour old;
- the selected model's label changed;
- the sandbox mode changed;
- a skill was added or removed;
- an MCP server's instructions were added or removed.

The first turn always opens with an `<env-context>` block naming the working directory, model, sandbox mode, and local date/time. Both blocks are ordinary user-role messages tagged with their element name and are rendered by the desktop as context, not as user input.

## 11. Memory

There is no per-session memory feature. Nothing is stored beyond the session log, the workspace files, and the configuration files listed in [01-system-overview.md](01-system-overview.md).
