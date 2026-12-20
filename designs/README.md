# SrudAgent Design

Design documents for SrudAgent: the current architecture, protocol contracts, and subsystem designs. Every document describes what the code in this repository implements today; historical decisions, evaluations, and future plans are kept out.

## Scope

The implemented system consists of:

- An ACP v1 agent in `crates/server`, built on the runtime in `crates/core`.
- A Tauri v2 desktop client in `crates/desktop` (React + TypeScript frontend, Rust shell).
- A model adapter in `crates/client`, an MCP client in `crates/mcp`, and a sandbox layer in `crates/sandbox` / `crates/sandbox-launcher`.
- Shared protocol types in `crates/protocol`.

Not implemented in this repository: a standalone CLI, a WebSocket transport, a stdio transport server, approval prompts (`session/request_permission`), multi-agent orchestration, a plugin system, and persistent SQLite indexing. Where a document mentions one of these, it states explicitly that the capability is absent.

`designs_local/` holds Chinese working drafts and research notes. It is reference material, not the specification; where the two disagree, these documents and the code are authoritative.

## Document map

| Document | Contents |
| --- | --- |
| [architecture/README.md](architecture/README.md) | Index of the architecture documents |
| [architecture/01-system-overview.md](architecture/01-system-overview.md) | Layering, crate map, process topology, transports, state ownership |
| [architecture/02-core-concepts.md](architecture/02-core-concepts.md) | Session, turn, step, history items, events, turn-end reasons |
| [architecture/03-frontend-backend.md](architecture/03-frontend-backend.md) | ACP over Tauri IPC: commands, events, connection lifecycle |
| [architecture/04-data-flow.md](architecture/04-data-flow.md) | End-to-end flow of a prompt, streaming, tools, cancel, resume, compaction |
| [architecture/05-protocol-contract.md](architecture/05-protocol-contract.md) | Methods, notifications, `_meta.srud`, turn-end mapping, error codes |
| [architecture/06-per-session-capabilities.md](architecture/06-per-session-capabilities.md) | How model, thinking, sandbox mode, skills, MCP, and tool policy vary per session |
| [architecture/07-persistence.md](architecture/07-persistence.md) | Session log format, append ordering, repair on load, attachments, files |
| [architecture/08-provider-model-management.md](architecture/08-provider-model-management.md) | Provider catalog, credentials, model selection, thinking levels |
| [runtime/README.md](runtime/README.md) | Turn loop, prompt assembly, context blocks, compaction, background jobs, model client |
| [frontend/README.md](frontend/README.md) | Desktop client state, session store, streaming updates, UI surface |
| [mcp/README.md](mcp/README.md) | MCP client, transports, server catalog, per-session connections |
| [sandbox/README.md](sandbox/README.md) | Sandbox levels, command wrapping on Linux and Windows |
| [skills/README.md](skills/README.md) | Skill discovery, catalog, progressive loading, `skill` tool |
| [tools/README.md](tools/README.md) | Built-in tools, registry, tool policy, output limits |

## Conventions

- Paths such as `crates/server/src/agent/methods.rs` are relative to the repository root.
- References to code use the file path and the symbol name; line numbers are intentionally omitted.
- `_srud/*` method names are spelled in full. `_srud/unstable/...` marks methods that are specific to SrudAgent and not part of ACP.
- Wire field names are camelCase; Rust field names are snake_case. Both are shown where the mapping matters.
