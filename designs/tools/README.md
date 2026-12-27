# Tools

How the model reaches the filesystem, the shell, background jobs, skills, and MCP servers. The contract and built-in implementations live in `crates/core/src/tools.rs` and `crates/core/src/tools/`; the agent assembles the standard set in `crates/server/src/tools.rs`; the policy file is read by `crates/server/src/tools_config.rs`.

## 1. Tool contract

A tool implements `Tool` (`crates/core/src/tools.rs`):

- `name()` — the model-visible name;
- `description()` — shown to the model;
- `parameters()` — JSON Schema for arguments. The schema is advisory: the runtime does not validate arguments against it;
- `validate(&arguments)` — optional pre-check run before any side effect; problems are returned together, each naming its path;
- `call(&ctx, arguments)` — runs the tool and returns `ToolOutcome` or a runtime `ToolError`.

Tools are pure functions of their arguments and `ToolContext`:

```rust
pub struct ToolContext {
    pub cwd: PathBuf,                 // working directory; relative paths resolve against it
    pub cancel: CancellationToken,    // the turn's cancellation token
    pub sandbox: SandboxPolicy,       // the turn's boundary
    pub jobs: JobBoard,               // background work of the session
}
```

`ToolOutcome` carries `output` (text for the model), `is_error`, `touched_paths`, and `images`. A tool that ran and failed returns `ToolOutcome::failure`; `ToolError` is reserved for runtime-level problems (`NotFound`, `InvalidArguments`).

Conventions:

- `failure_text(message, hint)` prefixes `[tool error]` and appends an optional hint paragraph. The prefix is the only way the model sees a failure, since providers carry tool output as a string.
- `stopped(hint)` is the failure returned when the turn is cancelled mid-call.
- `resolve(ctx, path)` anchors relative paths to `ctx.cwd`.
- `denied_write(ctx, path)` refuses writes the bounded sandbox does not allow. A read-only session gets a message naming the mode and asking the user to switch modes; a workspace-write session gets the writable-roots message.
- `LenientBool` accepts `"true"`/`"false"` strings at deserialization while the schema still declares `boolean`.

## 2. Registry, sources, and policy

`ToolRegistry` stores tools by model-visible name in sorted order. `register` refuses duplicates; `definitions()` returns schema entries sorted by name; `dispatch` looks up the tool, runs `validate`, then `call`. The offered set does not change with the sandbox mode; write tools stay visible and are refused at execution time. Within a step, consecutive `Risk::ReadOnly` calls may run concurrently up to `max_parallel_tool_calls`; all other risks run serially.

Each registration records a `ToolSource` and a `Risk`:

- sources: `Builtin`, `Mcp(server)`, `Plugin(plugin)` (no plugin source exists in this build);
- risks: `ReadOnly`, `Writes`, `Executes`, `Network`, `Unknown`.

`ToolId` names a tool by source and local name and serializes as:

- `builtin/<name>`
- `mcp:<server>/<name>`
- `plugin:<plugin>/<name>`

`ToolPolicy` has `deny: Vec<ToolId>` and `overridable: Vec<ToolId>`. `ToolPolicy::select`:

1. drops denied ids (diagnostic `Denied`);
2. resolves name clashes by source precedence: builtin (0) beats plugin (1) beats MCP (2);
3. a lower-precedence source replaces a higher one only if the higher one's id is in `overridable`; equal precedence keeps the first (diagnostic `Shadowed`).

`crate::tools::rebuild(base, extra, policy)` applies the policy to the builtin set plus extra tools (MCP) and returns a fresh registry plus diagnostics. `standard_tools()` builds the builtin registry.

Policy sources:

- `$SRUD_HOME/tools.json` (`{ "deny": [...], "overridable": [...] }`): read at agent setup; a missing file means no restrictions; unknown keys and unparsable ids are parse errors;
- `_meta.srud.toolPolicy` on `session/new`, `session/load`, `session/resume`: merged over the agent policy for that session (see [06-per-session-capabilities.md](../architecture/06-per-session-capabilities.md)).

In `workspace-write`, a tool whose risk is not `ReadOnly` waits for the server's `PermissionGate` while the session's approval option (`approval`, default `true`) is on; a declined call is recorded as a failed tool result and the model continues. With the option off, gated tools run without asking. Read-only tools never ask, and the `read-only` and `full-access` modes run under the sandbox alone.

## 3. Built-in tools

The standard set (`BuiltinSource::tools`) has nine tools:

| Tool | Risk | Parameters | Summary |
| --- | --- | --- | --- |
| `read` | ReadOnly | `path`, `offset?`, `limit?` | Read a window of a text file. |
| `read_image` | ReadOnly | `path` | Return an image file as an image result. |
| `edit` | Writes | `path`, `edits[]`, `replace_all?` | Exact-text replacements in one file. |
| `write` | Writes | `path`, `content` | Replace a file's entire contents. |
| `shell` | Executes | `command`, `run_in_background?` | Run one shell command. |
| `job_output` | ReadOnly | `job_id`, `wait?`, `timeout_ms?` | Read background job output. |
| `job_kill` | Executes | `job_id` | Request cancellation of a background job. |
| `grep` | ReadOnly | `pattern`, `path?`, `include?`, `limit?` | Regex search over file contents. |
| `skill` | ReadOnly | `name` | Load a skill's instructions. |

### 3.1 `read`

- Reads lines from `offset` (1-indexed, default 1), up to `limit` lines.
- Returns JSON: `{ path, start_line_number, end_line_number, content, truncated }`.
- Lines are returned whole or not at all; the budget is `MAX_BYTES = 64 KiB`. A line longer than the budget fails with a hint to ask for a range before it.
- `truncated` is a fact about the file (whether another line exists), not a guess.
- Cancellation during the scan returns `stopped`; nothing is written.
- Non-UTF-8 content, missing lines, directories, and non-regular files are failures with hints.
- `offset: 0` and `limit: 0` are refused by `validate`.

### 3.2 `read_image`

- Accepts png, jpeg, gif, webp identified by file signature (`media_type`), regardless of extension.
- Rejects files over `MAX_BYTES = 20 MiB`, non-files, and unsupported formats.
- Returns a short text summary plus one inline `ImagePart`; the model receives the image alongside the text.

### 3.3 `write`

- Checks `denied_write` before any side effect.
- Refuses directories and non-regular files (devices, sockets, pipes).
- Checks cancellation before creating directories and again before writing the file.
- Creates missing parent directories; writes `content` as the complete file.
- Returns JSON `{ path, bytes_written, created }` and reports `touched_paths`.
- Failure hints distinguish permission, missing parent, file-where-directory-expected, and directory cases.

### 3.4 `edit`

- Parameters: `path`, `edits: [{ old_string, new_string }]` (at least one), `replace_all` (default false, lenient boolean).
- Each `old_string` must be non-empty and matched against the file as it is now; edits are planned independently and must not overlap.
- An `old_string` appearing more than once is refused unless `replace_all` is true; refusals report up to two matching line numbers.
- A missing `old_string` quotes the first 20 lines / 2 KiB of the file in the failure.
- Line endings are converted to the file's uniform ending before matching; a no-op edit after conversion is refused.
- Checks `denied_write` and cancellation before reading and before writing.
- Returns JSON `{ path, replacements, diff }`; `touched_paths` reports the file. `edit` never creates a file.

### 3.5 `grep`

- Uses ripgrep's engine as a library (`grep-regex`, `grep-searcher`, `ignore`), not an external binary.
- Parameters: `pattern` (required, single-line regex), `path` (defaults to `cwd`), `include` (one glob, no leading `!`), `limit` (default `250`, `0` means no limit).
- Skips VCS directories (`.git`, `.svn`, `.hg`, `.bzr`, `.jj`, `.sl`) and respects ignore files through `ignore::WalkBuilder`.
- Each match is one line `path:line: text` with paths relative to `cwd`; lines are shortened at `MAX_LINE_CHARS = 500` characters with `…`.
- Returns JSON `{ content, num_files, num_matches }`, plus `truncated: true` when matches were left out by the limit and `partial: true` when the walk could not cover everything it was pointed at.
- UNC paths are refused before resolution (Windows credential leak guard).
- Runs on a blocking thread; cancellation stops the walk and returns `stopped`.
- `validate` rejects empty or multi-line patterns, bad globs, and non-integer limits.

### 3.6 `shell`

- Parameters: `command`, `run_in_background` (default false).
- Interpreter: `/bin/sh -c` on unix. On Windows: `pwsh -NoProfile -Command`, then `powershell -NoProfile -Command`, then `cmd /C` (never Git Bash or the WSL launcher).
- Runs in `ctx.cwd` with stdin null, stdout/stderr piped, and `kill_on_drop`.
- Environment is cleared and only a minimal set is restored: `PATH`, `HOME` on unix; `PATH`, `SystemRoot`, `COMSPEC`, `PATHEXT`, `TEMP`, `TMP`, `USERPROFILE` on Windows.
- Under a bounded sandbox the argv is wrapped with `wrap_argv`; a wrap failure is a tool failure and nothing runs.
- Every command is registered on the session's `JobBoard`.
- `run_in_background: true` returns immediately with `{ status: "running", job_id, output, lossy }`. At most `MAX_RUNNING_JOBS = 10` jobs may be running; a further background call is refused.
- Foreground commands have a default timeout of 120 seconds. On timeout, `promote_on_timeout` (default true) moves the command to the background and returns the same running reply; otherwise the command is killed after a 2-second grace and the call fails.
- Cancellation kills the job, waits up to the grace period, removes it, and returns `stopped`.
- Captures at most `MAX_CAPTURE_BYTES = 1 MiB` per stream while continuing to drain; the model sees at most `MAX_OUTPUT_BYTES = 32 KiB` per stream, clipped from the front so the tail (where failures appear) is kept.
- Foreground reply JSON: `{ stdout, stderr, exit_code, truncated }`. A non-zero exit is a successful tool outcome, not a tool failure.

### 3.7 `job_output`

- Parameters: `job_id`, `wait` (default false), `timeout_ms` (default 30 000, capped at 600 000).
- Returns output produced since the previous read; each read is clipped to the last `MAX_READ_BYTES = 32 KiB` on a character boundary.
- With `wait`, blocks until the job settles, the timeout passes (job keeps running), or the turn is cancelled.
- Reply JSON: `{ job, output, truncated, lossy }`.
- Reading a settled job discards its pending completion notice so the turn loop does not repeat it as a `<job-result>` context block.
- Unknown or malformed ids are tool failures.

### 3.8 `job_kill`

- Parameters: `job_id`.
- Discards the job's completion notice and signals cancellation.
- Reply JSON: `{ outcome: "cancellation-requested" | "already-finished", job }`.
- The terminal state arrives when the process exits (`job/updated` notification).

### 3.9 `skill`

Loads a skill body by name. See [skills/README.md](../skills/README.md).

## 4. MCP tools

MCP tools are registered with `ToolSource::Mcp(server)` under names `mcp__<server>__<tool>`. A tool whose server declaration carries `annotations.readOnlyHint: true` is registered as `Risk::ReadOnly`; every other MCP tool is `Risk::Unknown` and therefore still asks in `workspace-write`. They share the registry and policy with builtins. Details of naming, result mapping, and connection lifetime are in [mcp/README.md](../mcp/README.md).

## 5. Not implemented

- Plugin-provided tools (`ToolSource::Plugin` exists in the type model; no plugin host loads them).
- A per-tool timeout other than the shell tool's.
