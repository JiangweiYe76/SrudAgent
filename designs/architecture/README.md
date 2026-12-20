# Architecture

How SrudAgent is layered, how its processes and crates fit together, and how a conversation travels from the desktop UI through the agent runtime to the model and back.

## Reading order

1. [01-system-overview.md](01-system-overview.md) — layers, crates, processes, transports, where state lives.
2. [02-core-concepts.md](02-core-concepts.md) — session, turn, step, history items, runtime events, turn-end reasons. Read this before anything else that uses those terms.
3. [03-frontend-backend.md](03-frontend-backend.md) — ACP v1 over Tauri IPC, the command and event surface, connection lifecycle.
4. [04-data-flow.md](04-data-flow.md) — a prompt from submission to completion, including streaming, tools, cancellation, background jobs, compaction, and restore.
5. [05-protocol-contract.md](05-protocol-contract.md) — method table, `session/update` variants, SrudAgent extension methods and notifications, `_meta.srud`, error codes.
6. [06-per-session-capabilities.md](06-per-session-capabilities.md) — what varies per session and how each value is carried on the wire.
7. [07-persistence.md](07-persistence.md) — the session log as the single source of truth, its record types, write ordering, repair, and attachments.
8. [08-provider-model-management.md](08-provider-model-management.md) — providers, credentials, model selection, thinking configuration.

Subsystem designs live in sibling directories: [runtime](../runtime/README.md), [frontend](../frontend/README.md), [mcp](../mcp/README.md), [sandbox](../sandbox/README.md), [skills](../skills/README.md), and [tools](../tools/README.md).
