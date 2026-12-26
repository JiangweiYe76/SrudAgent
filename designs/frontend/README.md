# Frontend

The desktop client: a Tauri v2 shell hosting a React 19 + TypeScript webview. It speaks ACP v1 to the embedded agent over Tauri IPC (see [03-frontend-backend.md](../architecture/03-frontend-backend.md)) and holds no conversation authority — the session log on disk is authoritative.

Code lives in `crates/desktop/src/` (frontend) and `crates/desktop/src-tauri/` (shell). Build tooling: Vite 8, TypeScript, Tailwind CSS 4, Zustand 5, Radix UI primitives, sonner toasts, react-markdown with remark/rehype plugins, highlight.js, KaTeX, Mermaid.

## 1. Module layout

| Path | Responsibility |
| --- | --- |
| `src/main.tsx`, `src/App.tsx` | Application shell: sidebar, transcript, composer, header selectors, modals, transcript find. |
| `src/lib/acp.ts` | ACP client over Tauri IPC: `rpcRequest`, `rpcClientNotify`, `onNotify`, method wrappers, `RpcFailure`, protocol constants. |
| `src/lib/sessionStore.ts` | The main Zustand store: sessions, turns, drafts, actions. |
| `src/lib/session/` | Pure helpers used by the store: `update.ts` (apply one update), `lifecycle.ts` (load/reopen, turn close, follow-ups), `replay.ts` (sequence tracking, batching, repair), `parse.ts` (wire-to-view extraction), `events.ts` (MCP status, job updates), `compaction.ts`, `settings.ts` (selector updates), `factory.ts`, `selectors.ts`, `ids.ts`. |
| `src/lib/types.ts` | Frontend domain types: `Session`, `Turn`, `Step`, `ToolCall`, `Attachment`, option types, thinking levels. |
| `src/lib/providers.ts` | Zustand store mirroring the provider catalog from `_srud/unstable/provider/*`. |
| `src/lib/mcpServers.ts` | MCP server spec types, validation, catalog/session conversions. |
| `src/lib/skills.ts` | Calls `_srud/unstable/skills/list` and `/read`. |
| `src/lib/settings.ts` | Window settings (`settings.json` via `settings_load`/`settings_save`; `localStorage` fallback outside Tauri). |
| `src/lib/drafts.ts` | Per-session input drafts in `localStorage`. |
| `src/lib/theme.ts`, `shortcuts.ts`, `zoom.ts`, `webview.ts` | Theme, key bindings, zoom, webview quirks. |
| `src/lib/markdown*.ts`, `highlight*`, `links.ts`, `json.ts`, `images.ts`, `errors.ts`, `i18n.ts`, `workspace.ts`, `transcriptSearch.ts` | Rendering and presentation helpers. |
| `src/components/` | UI components (see §6). |
| `src-tauri/src/lib.rs` | Tauri commands, notification pumps, provider interception, startup, exit drain. |
| `src-tauri/src/settings.rs` | Reads and writes `settings.json` in the configuration directory. |

## 2. Stores

### 2.1 Session store

`useSessionStore` (`src/lib/sessionStore.ts`) holds:

- `sessions: Session[]` — each session has a local `id`, an optional `backendId`, a title, `turns`, `cwd`, model/thinking/sandbox option state, `usage`, `jobs`, `mcpStatus`, optional `compaction`/`compactionAfter`, and flags (`replaying`, `loadError`, `mcpStatus`).
- `activeId`, `startupError`, `reopeningCount`, `deletingIds`, `unreadIds`.
- `drafts` (text per input box) and `attachments` (images per input box; memory only).

Actions include `init`, `select`, `addSession`, `setWorkspace`, `sendTurn`, `queueFollowup`, `removeFollowup`, `steerFollowup`, `stopTurn`, `stopJob`, `regenerateTurn`, `compactSession`, `refreshOptions`, `setModel`, `setThinking`, `setSandboxMode`, `renameSession`, `forkSession`, `deleteSession`.

### 2.2 Provider store

`useProviderStore` (`src/lib/providers.ts`) mirrors the agent's catalog (`providers`, `defaultModel`, `catalogVersion`, `loaded`, `error`). Every write answers with the whole catalog, so all actions share one apply path. Refusals keep their structured `data` (`{ kind, params }`) so the panel can word them; unknown rules fall back to the agent's message. `catalogVersion` increments only when the catalog differs, letting an open session know its selectors are stale.

### 2.3 Settings and shortcuts

`settings.ts` reads `settings.json` once before first render (`loadSettings`) and writes through a serialized queue (`saveAppearance`, `saveShortcuts`, `saveMaxParallelToolCalls`). The document holds `appearance: { theme: 'light' | 'dark' | 'system', zoom }`, `shortcuts: Record<actionId, binding>`, and `maxParallelToolCalls` (default 10, clamped to 1–64). Missing or invalid fields normalize to defaults. Without a Tauri host, the same document lives in `localStorage` (`srud.settings`).

## 3. A session on screen

A frontend `Session` contains `Turn`s; a `Turn` contains `Step`s; a `Step` contains assistant text, optional reasoning text, and `ToolCall`s. A turn also carries the user input, images, steered inputs, context blocks, background job results, end reason, and error.

Mapping from wire to view (`session/update.ts`, `session/parse.ts`):

| Update | Effect |
| --- | --- |
| `user_message_chunk` (text) | Fills the turn's `userInput` when empty; a different later text becomes a steered input. Text inside a known context tag becomes a context block card. |
| `user_message_chunk` (image) | Appends to the turn's `images`. |
| `agent_message_chunk` | Appends text to the current step's assistant message, grouped by `messageId`. |
| `agent_thought_chunk` | Appends text to the step's reasoning block. |
| `tool_call` | Creates or updates a tool call in the current step (`toolCallId` keyed); pending status until `in_progress`. |
| `tool_call_update` | Merges status, input, output text, images, and diffs into the existing tool call. |
| `usage_update` | Sets session `used`/`size`; adds the `_meta.srud.usage` breakdown to cumulative totals and accumulates timing for averages. |
| `session_info_update` | Sets or clears the title; an update carrying `_meta.srud.turnDiscarded` instead strips that turn's output (keeping the user message and images). |
| `config_option_update` | Replaces the session's model, thinking, and approval options and selections. |
| `current_mode_update` | Updates the sandbox mode selection. |

Turn placement uses `_meta.srud.turnId` as the authority: an update names its turn, so replay and live updates converge on the same structure. An update without a turn id lands in the newest turn this client opened but the agent has not named yet. Steps are grouped by `_meta.srud.stepIndex`; updates without an index fall back to arrival order.

A turn created by `sendTurn` exists locally before the request leaves, so the UI shows the user message and a loading state immediately. The first update adopts the agent's `turnId` into it. A turn is "busy" while it has no end reason.

## 4. Sending and controlling a turn

- **New session**: `sendTurn` on a session without a backend id creates one with `session/new` (workspace `cwd`, current MCP catalog), applies the session's model/thinking/approval selections through `session/set_config_option`, then sends `session/prompt`.
- **Busy input**: text submitted while a turn is running is queued as a follow-up (`queueFollowup`); images cannot be queued. A queued item can be removed or steered into the running turn (`steerFollowup` → `_srud/unstable/session/steer`).
- **Stop**: `stopTurn` sends `session/cancel` as a notification. The pending `session/prompt` resolves with `cancelled`.
- **Regenerate**: available only on the last finished turn; `regenerateTurn` calls `_srud/unstable/session/regenerate` and reuses the same on-screen turn for the replacement answer, clearing its output first.
- **Compact**: `compactSession` shows a streaming compaction card (`compaction_delta`), then commits on `compacted`; a failure restores the previous view. Earlier turns stay visible.
- **Rename**: `renameSession` calls `_srud/unstable/session/set_title` and updates the title from the reply.
- **Fork**: `forkSession` calls `_srud/unstable/session/fork`, then opens the returned session id with `session/load`.
- **Delete**: `deleteSession` keeps the row in `deletingIds` until the agent confirms; a refusal leaves the row and shows an error.
- **Sandbox**: switching to `full-access` passes through `FullAccessModal`; every mode calls `session/set_mode`.
- **Approval**: `setApproval` calls `session/set_config_option` with the boolean approval option; the toggle (`ApprovalToggle`) sits above the composer only in `workspace-write`, and a draft choice is applied when the first prompt creates the session.
- **Workspace**: a draft may choose a directory through the native dialog (`WorkspaceSelect`); the choice is fixed once the session is created.

## 5. Replay, sequencing, and recovery

`session/replay.ts` keeps a per-session sequence tracker:

- `trackSeq(backendId, seq)` accepts only a sequence greater than the last applied one; a smaller or equal value is a duplicate and is dropped.
- A skip records a gap and schedules `repair`, which reloads the session with `session/load` (at most `MAX_REPAIRS = 3` per open; after that a toast reports the failure).
- Repair is deferred while a turn is running or a load is in flight, and runs once the turn closes or the load settles.
- During `session/load` (`startLoad`), streamed updates are buffered (`isReplaying`); when the reply arrives the buffered stream is flushed and the transcript is replaced from `_meta.srud.history`, the replayed turn ends (`_meta.srud.turns`), and compaction state (`_meta.srud.compaction`, `compactionAfterTurns`) are applied. `lastSeq` seeds the counter.
- A `SESSION_NOT_FOUND` (`-32002`) reply removes the session row; other load failures set `loadError` on the row.

Production batches updates per animation frame (`enqueueUpdate`); tests apply them synchronously.

## 6. UI surface

| Component | Role |
| --- | --- |
| `Sidebar` | Session list, new chat, search, unread dot, per-row menu (rename, fork, delete). |
| `MessageList` | Transcript: user bubbles, context cards, reasoning, assistant Markdown, tool calls, diffs, images, compaction marker, background job notices; owns scroll and find highlighting. |
| `ChatInput` | Composer with drafts, attachments, queued follow-ups, send/steer/stop, paste and context-menu actions, model/thinking/workspace/sandbox selectors in the surrounding chrome. |
| `ModelSelect`, `ThinkingSelect`, `WorkspaceSelect`, `SandboxModeSelect`, `ApprovalToggle` | Header selectors and the composer approval switch bound to session config options and modes. |
| `ProvidersPanel`, `ProviderDetail`, `ModelForm` | Provider catalog editor (add/edit/delete providers and models, set default, masked keys). |
| `McpPanel`, `McpDetail`, `McpServerDetail`, `McpTools`, `McpImport`, `McpModal` | MCP server catalog editor, tool discovery test, import from pasted JSON. |
| `SkillsModal` | Lists workspace skills, conflicts, and a skill's details. |
| `JobsModal` | Background jobs with stop action. |
| `UsageModal` | Context usage, token breakdown, cache hit rate, timing averages. |
| `SettingsModal`, `ShortcutsPanel` | Appearance, zoom, key bindings. |
| `TranscriptFindBar` | In-conversation search with match count and scope toggles. |
| `FullAccessModal`, `DeleteSessionModal`, `RenameSessionModal` | Confirmations and rename dialog. |
| `ErrorNotice`, `ErrorPanel`, `TurnErrorNotice` | Startup errors, session load errors, and per-turn errors. |
| `Markdown`, `MarkdownLazy`, `CodeBlockBar`, `DiffBlock`, `JsonBlock`, `Mermaid`, `ImagePreview` | Rendering helpers for assistant content. |
| `ContextMenu`, `MessageContextMenu` | Right-click actions on the transcript and messages. |

Modals are built on Radix Dialog primitives in `components/ui/`. Styling is Tailwind CSS with a small shared component layer (`ui/button.tsx`, `ui/modal.tsx`, etc.). Text is localized through `lib/i18n.ts`.

## 7. Shell behavior

`crates/desktop/src-tauri/src/lib.rs`:

- builds the shared `ProviderStore` and `McpStore` from the configuration directory;
- constructs the `Agent` with builtin tools, the provider catalog, the MCP store, and a `ChatFactory` model factory;
- intercepts `_srud/unstable/provider/*` requests and answers them from the store;
- forwards other requests to `Agent::handle` and notifications to `Agent::handle_notification`;
- pumps `Agent::subscribe()`, `Agent::subscribe_status()` and `Agent::subscribe_requests()` to the webview as `rpc_notify`;
- answers reverse requests through `rpc_respond`;
- implements `read_image_file`, `read_clipboard`, `settings_load`, `settings_save`;
- drains on exit (`ExitRequested`) with a 5-second budget (see [04-data-flow.md](../architecture/04-data-flow.md#11-shutdown)).

A mock mode (`VITE_SRUD_MOCK=1`) serves `mockSessions` without a backend for UI preview.

## 8. What the frontend does not do

- No local conversation storage: only drafts, images, and window settings live in webview storage; transcripts come from the agent on every open.
- No direct filesystem or process access: workspace picking uses the Tauri dialog plugin; file reads for images go through `read_image_file`.
- No protocol type generation: ACP and SrudAgent types are hand-written in `src/lib/acp.ts`, `types.ts`, and `mcpServers.ts`.
