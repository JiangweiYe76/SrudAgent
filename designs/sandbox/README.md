# Sandbox

How tool execution is bounded on the host. The sandbox crate (`crates/sandbox`) defines the policy vocabulary and wraps commands; the launcher crate (`crates/sandbox-launcher`) implements the Windows restricted-token boundary. The shell tool applies the wrapper; file-writing tools check the same policy in process.

## 1. Levels and policies

`SandboxLevel` (`crates/sandbox/src/lib.rs`) is the user-facing setting, serialized in the log and on the wire as kebab-case:

| Level | Policy | Meaning |
| --- | --- | --- |
| `read-only` | `Bounded(ReadOnly)` | Reads allowed; writes refused. |
| `workspace-write` (default) | `Bounded(WorkspaceWrite)` | Writes allowed under the workspace and temporary roots only. |
| `full-access` | `Unrestricted` | No OS boundary; commands run with the app's own access. |

All three levels are advertised as ACP session modes (`crates/server/src/agent/mode.rs`). The level is read once per turn and every tool call in the turn uses the same `SandboxPolicy`. The tool list does not change with the mode: `write` and `edit` stay offered, and under `read-only` their execution is refused with a message naming the mode and asking the user to switch modes. The current mode is reported in the model's `<env-context>` / `<env-context-update>` blocks, and the user can switch modes from the desktop selector at any time.

`BoundedPolicy::workspace_write(cwd)` builds the writable roots: the canonical `cwd`, `/tmp` when it exists, and the platform temp directory (`std::env::temp_dir()`). Existing paths are canonicalized and de-duplicated; missing candidates are skipped.

`BoundedPolicy::allows_write(path)` is the in-process check used by file tools:

- `ReadOnly` always returns false;
- the target is canonicalized through its nearest existing ancestor and the missing tail reattached, so a write cannot escape by naming a directory created later in the same call, and symlinks out of the roots are refused;
- the result must start with one of the roots.

## 2. Wrapping a command

`wrap_argv(argv, policy)` dispatches to the backend for the target platform:

- Linux → bubblewrap (`bwrap`);
- Windows → `srud-sandbox-launcher`;
- macOS and other targets → `SandboxUnavailable::UnsupportedPlatform`.

If a bounded policy cannot be wrapped (runner missing, unsupported platform), the error is returned and the caller must fail closed. Running the raw argv would silently turn a bounded request into full access.

`WrappedArgv` carries the exact argv to spawn plus an `Enforcement`:

- `Full` — every boundary the policy names is in effect (Linux);
- `Partial { missing }` — some boundaries cannot be enforced; each is named (Windows).

### 2.1 Linux

The Linux backend (`crates/sandbox/src/platform/linux.rs`) looks for `bwrap` at `/usr/bin/bwrap`, `/usr/local/bin/bwrap`, then `PATH`, and builds:

```
bwrap --ro-bind / / --dev /dev --proc /proc
      --new-session --die-with-parent --unshare-pid --unshare-ipc
      --cap-drop ALL
      --bind <root> <root>…        (one per writable root)
      -- <argv…>
```

Properties:

- the whole filesystem is mounted read-only, then each writable root is bind-mounted read-write;
- the command runs in a new session, dies with its parent, and has its own PID and IPC namespaces;
- all capabilities are dropped;
- **network access is not namespaced** (`--unshare-net` is not passed); it stays as the machine has it;
- enforcement is reported as `Full`.

### 2.2 Windows

The Windows backend (`crates/sandbox/src/platform/windows.rs`) finds the launcher binary by:

1. `SRUD_SANDBOX_LAUNCHER`, when set and pointing to a file;
2. beside the current executable, or one directory up (test binaries under `deps`);
3. `PATH`.

It wraps argv as:

```
srud-sandbox-launcher --mode <read-only|workspace-write>
                      [--root <path>]…
                      -- <argv…>
```

`read-only` carries no roots; `workspace-write` carries every root in order. Enforcement is `Partial`, naming two limits: reads are unrestricted, and hard-link aliases bypass path ACLs.

The launcher (`crates/sandbox-launcher/src/main.rs`, `src/win.rs`) parses this contract strictly:

- missing `--mode`, missing `--`, an empty inner command, an unknown mode, an unknown argument, `workspace-write` without roots, or `read-only` with roots are setup failures;
- it builds a write-restricted token, grants write access under each root to the SID derived for it, and spawns the inner command with `CreateProcessAsUserW`;
- the child's exit status is returned unchanged;
- any setup failure prints to stderr and exits `125` without running the command (fail-closed).

The launcher only runs on Windows; on other targets it exits with the setup failure code.

## 3. How tools use the policy

- **Shell tool**: wraps its argv with `wrap_argv` when the policy is bounded. A wrap failure returns a tool failure; the command does not run unwrapped. Under `full-access` the argv is spawned as written.
- **File-writing tools** (`write`, `edit`): check `BoundedPolicy::allows_write` before touching a file. Under `Unrestricted` every path is allowed.
- **Read-only tools** (`read`, `grep`, `read_image`): no policy check beyond what the OS grants.

The sandbox is not a separate privilege boundary for MCP servers or background jobs beyond this: MCP servers are spawned directly (not wrapped), and background shell jobs go through the same shell tool wrapping.

## 4. Not implemented

- Network isolation.
- macOS sandboxing (`seatbelt` or similar).
- Approval prompts before executing a command.
