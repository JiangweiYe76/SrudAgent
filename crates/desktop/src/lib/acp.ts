// ACP client over Tauri IPC: JSON-RPC requests go through the `rpc_request`
// command, agent notifications arrive on the `rpc_notify` event. Calls fail
// outside Tauri (plain `vite dev` in a browser), where the app has no backend.
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type {
  ApprovalOptions,
  ModelChoice,
  ModelGroup,
  ModelOptions,
  SandboxModeOptions,
  ThinkingConfig,
  ThinkingLevel,
  ThinkingOptions,
  TurnEndReason,
} from './types';
import { THINKING_LEVELS } from './types';
import {
  asSessionServers,
  type McpCatalog,
  type McpServerSpec,
  type McpToolInfo,
} from './mcpServers';

export type Json = Record<string, unknown>;

interface RpcError {
  code: number;
  message: string;
  /** What the agent attached beyond the sentence; see `RpcFailure.data`. */
  data?: unknown;
}

interface RpcReply {
  jsonrpc: string;
  id: number;
  result?: Json;
  error?: RpcError;
}

// A request the agent refused, with the JSON-RPC code kept apart from the
// message. Some refusals are a client to act on rather than a fault to show —
// asking for a session the agent no longer has is one — and telling them apart
// needs the code, not the sentence.
export class RpcFailure extends Error {
  readonly code: number;
  /** The agent's own words, without the code prefix this class adds. */
  readonly detail: string;
  /**
   * What the agent attached beside the sentence. A refusal it expects the
   * client to word itself carries the rule and the values that wording places.
   */
  readonly data: unknown;

  constructor(code: number, message: string, data?: unknown) {
    super(`${code}: ${message}`);
    this.code = code;
    this.detail = message;
    this.data = data;
    this.name = 'RpcFailure';
  }
}

/** A JSON-RPC id: the one the agent attaches to a request it starts. */
export type RequestId = number | string;

interface RpcNotifyEnvelope {
  jsonrpc: string;
  id?: RequestId;
  method?: string;
  params?: Json;
}

// A notification's method and params, or a request's id when the agent is
// asking rather than telling. The method is what tells a `session/update`
// from one of SrudAgent's own notifications.
type NotifyHandler = (method: string, params: Json, id?: RequestId) => void;

let seq = 0;
let listening = false;
let handler: NotifyHandler | null = null;

export function isTauri(): boolean {
  return '__TAURI_INTERNALS__' in window;
}

// The ACP code for a resource the agent does not have. Not a fault: a client
// asking for a session that is gone is out of date rather than broken, and the
// two are told apart by what the caller should do about it.
export const SESSION_NOT_FOUND = -32002;

// The agent's notification for a session's MCP connection state. Not a
// `session/update`: it carries no transcript item and is never numbered.
export const SRUD_SESSION_MCP_STATUS = '_srud/unstable/session/mcp_status';

// The agent's notification for a background job starting, settling or leaving.
export const SRUD_JOB_UPDATED = '_srud/unstable/job/updated';

// The agent's request method for stopping a background job.
export const SRUD_JOB_KILL = '_srud/unstable/job/kill';

// The agent's notification that a turn it started on its own has ended. Such a
// turn — one answering a background job — has no `session/prompt` reply to
// close it with on the client.
export const SRUD_TURN_ENDED = '_srud/unstable/turn/ended';

// The agent's notification for a compaction. Like the MCP status it is a
// session-level statement rather than a transcript item.
export const SRUD_SESSION_COMPACTED = '_srud/unstable/session/compacted';

// One chunk of a compaction summary, while the model is still writing it.
export const SRUD_SESSION_COMPACTION_DELTA =
  '_srud/unstable/session/compaction_delta';

// Registers the callback for agent notifications.
export function onNotify(cb: NotifyHandler): void {
  handler = cb;
}

async function ensureListening(): Promise<void> {
  if (listening) return;
  listening = true;
  await listen<RpcNotifyEnvelope>('rpc_notify', (event) => {
    const msg = event.payload;
    if (!msg.method || !handler) {
      // Diagnostic for the emit→listen bridge: an arriving payload without a
      // method, or arriving before onNotify registered its handler, is
      // silently dropped otherwise.
      console.warn('rpc_notify dropped', JSON.stringify(msg).slice(0, 200));
      return;
    }
    handler(msg.method, (msg.params ?? {}) as Json, msg.id);
  });
}

export async function rpcRequest(method: string, params: Json): Promise<Json> {
  await ensureListening();
  const id = ++seq;
  const reply = await invoke<RpcReply>('rpc_request', {
    payload: { jsonrpc: '2.0', id, method, params },
  });
  if (reply.error)
    throw new RpcFailure(
      reply.error.code,
      reply.error.message,
      reply.error.data,
    );
  return (reply.result ?? {}) as Json;
}

// Answers a request the agent started. The turn that asked waits until this
// arrives; the payload is the method's own result object.
export async function rpcRespond(id: RequestId, result: Json): Promise<void> {
  await ensureListening();
  await invoke('rpc_respond', { payload: { id, result } });
}

// Sends a JSON-RPC notification. Notifications have no reply; the agent
// answers whatever they affect on the original request instead.
export async function sendNotification(
  method: string,
  params: Json,
): Promise<void> {
  await ensureListening();
  await invoke('rpc_client_notify', {
    payload: { jsonrpc: '2.0', method, params },
  });
}

export async function initialize(): Promise<Json> {
  return rpcRequest('initialize', {
    protocolVersion: 1,
    clientCapabilities: {},
  });
}

// Creates a session. `cwd` is where the user wants it to work; an empty string
// means they have not chosen one, and the agent gives the session a workspace of
// its own under its configuration directory. A path that is not an existing
// directory means the same thing to the agent.
//
// ACP has no "not chosen" here — its `session/new` requires an absolute working
// directory and requires the agent to use it:
// https://agentclientprotocol.com/protocol/session-setup#working-directory
// Sending the empty string is SrudAgent's way of saying otherwise.
export async function newSession(
  cwd: string,
  servers?: McpServerSpec[],
): Promise<NewSession> {
  // A session that names no server is one with the agent's own set; a list
  // that is empty is one with none. The first is what a user opening a new
  // conversation gets, the second is what a client that has chosen nothing
  // sends.
  const result = await rpcRequest('session/new', {
    cwd,
    mcpServers: asSessionServers(servers ?? (await listMcpServers())),
  });
  const srud = (result._meta as { srud?: { cwd?: unknown } } | undefined)?.srud;
  return {
    sessionId: String(result.sessionId),
    cwd: typeof srud?.cwd === 'string' ? srud.cwd : '',
    ...parseSessionOptions(result.configOptions),
    sandboxMode: parseSandboxModeState(result.modes),
  };
}

// A session the agent created, and the selectors it came with.
export interface NewSession extends SessionOptions {
  sessionId: string;
  /** The directory the session ended up in, named by the user or made by the agent. */
  cwd: string;
  sandboxMode: SandboxModeOptions | null;
}

// Deletes a session and everything the agent holds for it. Standard ACP, so no
// SrudAgent extension is involved.
export async function deleteSession(sessionId: string): Promise<void> {
  await rpcRequest('session/delete', { sessionId });
}

// An image sent with a prompt, as its MIME type and base64 bytes.
export interface PromptImage {
  mime: string;
  data: string;
}

// A blocked turn reports `end_turn` like a completed one; the Srud-specific
// reason travels in `_meta`, so the stop reason alone is not enough.
function turnEndReasonOf(result: Json): string {
  const meta = result._meta as Json | undefined;
  const srud = meta?.srud as Json | undefined;
  const reason = srud?.turnEndReason;
  return typeof reason === 'string'
    ? reason
    : String(result.stopReason ?? 'end_turn');
}

export async function sendPrompt(
  sessionId: string,
  text: string,
  images: PromptImage[] = [],
): Promise<string> {
  const result = await rpcRequest('session/prompt', {
    sessionId,
    prompt: [
      ...images.map((image) => ({
        type: 'image',
        mimeType: image.mime,
        data: image.data,
      })),
      ...(text ? [{ type: 'text', text }] : []),
    ],
  });
  return turnEndReasonOf(result);
}

// Injects `text` into a turn that is already running. The agent appends it to
// the active turn's context and announces it as a user message; the in-flight
// `session/prompt` stays the single termination signal.
export async function steerTurn(
  sessionId: string,
  text: string,
): Promise<void> {
  await rpcRequest('_srud/unstable/session/steer', {
    sessionId,
    prompt: [{ type: 'text', text }],
  });
}

// Discards a finished turn's output and asks the model again. The message the
// turn answered, and any images beside it, are what the new turn opens with; the
// new answer arrives over `session/update` under a turn id of its own.
//
// `turnId` is the agent's id for the turn being replaced, and is named rather
// than implied: the agent re-runs the session's latest turn, and only what the
// client has on screen can say which turn that is. The call answers when the new
// turn ends, like `session/prompt`.
export async function regenerateTurn(
  sessionId: string,
  turnId: string,
): Promise<string> {
  const result = await rpcRequest('_srud/unstable/session/regenerate', {
    sessionId,
    turnId,
  });
  return String(result.stopReason ?? 'end_turn');
}

// Replaces the session's history with a summary of it, so later turns run in a
// smaller context. The agent asks its own model for the summary, records it,
// then answers with the text that now stands in for the history and how many
// turns came before it. The same pair arrives on a
// `_srud/unstable/session/compacted` notification, which is what keeps another
// window — or a lost reply — in step.
export async function compactSession(
  sessionId: string,
): Promise<{ summary: string; afterTurns: number }> {
  const result = await rpcRequest('_srud/unstable/session/compact', {
    sessionId,
  });
  return {
    summary: String(result.summary ?? ''),
    afterTurns: typeof result.afterTurns === 'number' ? result.afterTurns : 0,
  };
}

// Hands a client the session's whole conversation as `session/update`
// notifications, arriving before the response. Each update names the turn it
// belongs to; how each turn ended, and the whole conversation itself when the
// agent sends it, come back on the response.
//
// `cwd` is how ACP has a client confirm the session's directory. It comes from
// `session/list`, which reports the directory of every session it names; an empty
// one means "not chosen", the same word `session/new` accepts, for a client that
// has none of its own.
export interface LoadedTurnEnd {
  turnId: string;
  endReason: TurnEndReason;
  /** The failure the model client reported, when the turn ended with one. */
  error?: string;
}

// The selectors the session was left on, how each replayed turn ended, and the
// replayed conversation itself.
export interface LoadedSession extends SessionOptions {
  sandboxMode: SandboxModeOptions | null;
  // Every turn the session has finished. A turn this leaves out is one still
  // running.
  turns: LoadedTurnEnd[];
  // The replayed updates in order, each shaped like the `session/update` params
  // the stream would have carried. Empty when the agent sends none, and then the
  // streamed copy is the only one there is.
  history: Json[];
  // The sequence number of the last replayed update, or null when `history`
  // names none. Anything numbered above it happened after the replay.
  lastSeq: number | null;
  // The summary the history was compacted into, when a compaction happened.
  // The turns before it are still replayed.
  compaction: string | null;
  // How many replayed turns come before the compaction.
  compactionAfterTurns: number | null;
}

function isTurnEndReason(value: unknown): value is TurnEndReason {
  return (
    value === 'completed' ||
    value === 'interrupted' ||
    value === 'blocked' ||
    value === 'error'
  );
}

// The `_meta.srud` payload a reply carries, if any.
function srudOf(meta: unknown): Json | undefined {
  return (meta as Json | undefined)?.srud as Json | undefined;
}

// The turn ends the response reports. An entry that cannot be read is left out,
// which leaves that turn open: a client shows a session as running when it cannot
// tell.
function parseTurnEnds(meta: unknown): LoadedTurnEnd[] {
  const turns = srudOf(meta)?.turns;
  if (!Array.isArray(turns)) return [];
  return turns.flatMap((entry) => {
    const turn = entry as Json | undefined;
    const turnId = turn?.turnId;
    const endReason = turn?.endReason;
    if (typeof turnId !== 'string' || !isTurnEndReason(endReason)) return [];
    const error = typeof turn?.error === 'string' ? turn.error : undefined;
    return [{ turnId, endReason, ...(error ? { error } : {}) }];
  });
}

// The replayed conversation the response carries, in the order it happened. An
// entry that is not shaped like a `SessionUpdate` notification is left out
// rather than handed to the transcript applier.
function parseHistory(meta: unknown): Json[] {
  const history = srudOf(meta)?.history;
  if (!Array.isArray(history)) return [];
  return history.filter((entry) => {
    const params = entry as Json | undefined;
    return (
      typeof params?.sessionId === 'string' &&
      typeof params?.update === 'object'
    );
  }) as Json[];
}

// The last sequence number the replay assigned, when the agent reports one.
function parseLastSeq(meta: unknown): number | null {
  const value = srudOf(meta)?.lastSeq;
  return typeof value === 'number' && Number.isInteger(value) && value > 0
    ? value
    : null;
}

export async function loadSession(
  sessionId: string,
  cwd = '',
): Promise<LoadedSession> {
  // The log records what was spawned but not how to spawn it again, so a
  // load is given the same servers as a new session would be.
  const result = await rpcRequest('session/load', {
    sessionId,
    cwd,
    mcpServers: asSessionServers(await listMcpServers()),
  });
  return {
    ...parseSessionOptions(result.configOptions),
    sandboxMode: parseSandboxModeState(result.modes),
    turns: parseTurnEnds(result._meta),
    history: parseHistory(result._meta),
    lastSeq: parseLastSeq(result._meta),
    compaction: parseCompaction(result._meta),
    compactionAfterTurns: parseCompactionAfterTurns(result._meta),
  };
}

// The summary a compaction left in place of the history, when the reply names
// one.
function parseCompaction(meta: unknown): string | null {
  const value = srudOf(meta)?.compaction;
  return typeof value === 'string' ? value : null;
}

// How many replayed turns come before the compaction, when the reply names one.
function parseCompactionAfterTurns(meta: unknown): number | null {
  const value = srudOf(meta)?.compactionAfterTurns;
  return typeof value === 'number' && Number.isInteger(value) && value >= 0
    ? value
    : null;
}

// Renames a session. ACP lets the agent name a session but defines no
// client-to-agent method for renaming one, so this is a SrudAgent extension.
export async function setSessionTitle(
  sessionId: string,
  title: string,
): Promise<void> {
  await rpcRequest('_srud/unstable/session/set_title', { sessionId, title });
}

// Copies a session's history into a session of its own. ACP has no fork, so
// this too is a SrudAgent extension. The agent names the fork when the request
// names none; the reply is the new session's id.
export async function forkSession(
  sessionId: string,
  title?: string,
): Promise<string> {
  const result = await rpcRequest('_srud/unstable/session/fork', {
    sessionId,
    ...(title === undefined ? {} : { title }),
  });
  return String(result.sessionId);
}

// Every session the agent knows about, the live ones first and then the stored
// ones newest first. A session outlives the run that created it, so this is how a
// client learns what it could load after a restart.
//
// `updatedAt` is when the session was last active, or null for one the agent is
// holding in memory — a session still in this run is dated by the client, which
// heard of it, rather than by a log that has not been read.
export interface ListedSession {
  sessionId: string;
  cwd: string;
  title: string | null;
  updatedAt: number | null;
}

export async function listSessions(): Promise<ListedSession[]> {
  const result = await rpcRequest('session/list', {});
  const sessions = result.sessions as Json[] | undefined;
  if (!Array.isArray(sessions)) return [];
  return sessions.flatMap((info) => {
    const sessionId = info.sessionId;
    if (typeof sessionId !== 'string') return [];
    const updated = info.updatedAt;
    return [
      {
        sessionId,
        cwd: typeof info.cwd === 'string' ? info.cwd : '',
        title: typeof info.title === 'string' ? info.title : null,
        updatedAt:
          typeof updated === 'string' ? Date.parse(updated) || null : null,
      },
    ];
  });
}

// Asks the agent to interrupt the session's active turn. `session/cancel` is a
// notification: it has no reply of its own, and the in-flight `session/prompt`
// is what resolves, with `stopReason: "cancelled"`.
export async function cancelTurn(sessionId: string): Promise<void> {
  await sendNotification('session/cancel', { sessionId });
}

// Asks the agent to stop a background job. Only the cancellation is delivered;
// the terminal state arrives on `_srud/unstable/job/updated` once the job's
// producer exits, so a caller cannot treat this reply as the job having ended.
export async function killJob(
  sessionId: string,
  jobId: string,
): Promise<'cancellation-requested' | 'already-finished'> {
  const result = await rpcRequest(SRUD_JOB_KILL, { sessionId, jobId });
  return result.outcome === 'already-finished'
    ? 'already-finished'
    : 'cancellation-requested';
}

// An image the host read from a path the clipboard named, base64-encoded.
export interface ClipboardImage {
  mime: string;
  data: string;
}

// Reads an image file by path. Some Linux clipboards copy a file path rather
// than the picture itself, and a webview cannot open the file behind that path.
// `limit` is the largest file worth sending, so an oversized one is refused
// before it is read. `base` resolves a relative path — which only a message can
// name — against the directory the session works in.
export async function readImageFile(
  path: string,
  limit: number,
  base?: string | null,
): Promise<ClipboardImage> {
  return invoke<ClipboardImage>('read_image_file', {
    path,
    limit,
    base: base ?? null,
  });
}

// What the system clipboard holds, when the webview cannot see it.
export type ClipboardContent =
  | { kind: 'image'; mime: string; data: string }
  | { kind: 'text'; text: string }
  | { kind: 'none' };

// Reads the system clipboard from the host. Some platforms hand a pasted file
// to the page as nothing at all, and the default paste then writes the path it
// was copied from into the box; the host can read the clipboard itself.
export async function readClipboard(limit: number): Promise<ClipboardContent> {
  return invoke<ClipboardContent>('read_clipboard', { limit });
}

// ---------------------------------------------------------------------------
// Choosing the model a session runs on
// ---------------------------------------------------------------------------

// SrudAgent's id for the session config option that selects a model. ACP
// reserves the category `model` for this, but not the id, so a selector from
// another agent is switched with the id it advertises.
export const MODEL_OPTION_ID = 'model';

// SrudAgent's id for the session config option that selects a thinking level.
// ACP reserves the category `thought_level` for this, but not the id.
export const THINKING_OPTION_ID = 'reasoning';

// SrudAgent's id for the session config option that switches approval on and
// off. The category `_approval` is SrudAgent's own custom category.
export const APPROVAL_OPTION_ID = 'approval';

// The group SrudAgent puts a session's current model in when the provider behind
// it is no longer configured. Shown so the selection can be read, and not
// offered as a choice: picking what the session already runs on would change
// nothing.
export const UNAVAILABLE_GROUP = 'unavailable';

function isJson(value: unknown): value is Json {
  return typeof value === 'object' && value !== null;
}

function choicesOf(value: unknown): ModelChoice[] {
  if (!Array.isArray(value)) return [];
  return value.flatMap((entry) => {
    if (!isJson(entry) || typeof entry.value !== 'string') return [];
    return [
      {
        value: entry.value,
        name: typeof entry.name === 'string' ? entry.name : entry.value,
      },
    ];
  });
}

// The model selector out of a response's `configOptions`, or null when the agent
// offered none — a host with one fixed model client has nothing to choose
// between.
//
// ACP types the set of values as an untagged union of a flat list and a list of
// groups, so the shape is decided by what the entries are rather than by a tag:
// a group is an entry with a `group` key.
export function parseModelOptions(configOptions: unknown): ModelOptions | null {
  if (!Array.isArray(configOptions)) return null;
  // SrudAgent's id, or the category ACP reserves: an agent may name the option
  // differently and still mark it as the model selector.
  const option = configOptions.find(
    (entry) =>
      isJson(entry) &&
      (entry.id === MODEL_OPTION_ID || entry.category === 'model'),
  );
  if (!isJson(option)) return null;

  const raw = Array.isArray(option.options) ? option.options : [];
  const groups: ModelGroup[] = raw.some(
    (entry) => isJson(entry) && typeof entry.group === 'string',
  )
    ? raw.flatMap((entry) => {
        if (!isJson(entry) || typeof entry.group !== 'string') return [];
        return [
          {
            id: entry.group,
            name: typeof entry.name === 'string' ? entry.name : entry.group,
            choices: choicesOf(entry.options),
          },
        ];
      })
    : [{ id: '', name: '', choices: choicesOf(raw) }];

  const currentValue =
    typeof option.currentValue === 'string' ? option.currentValue : '';
  // A selection nothing offers is kept as its own entry, so the trigger has
  // something to show. The agent does this too, and this only fires for one that
  // did not.
  if (
    currentValue &&
    !groups.some((g) => g.choices.some((c) => c.value === currentValue))
  ) {
    groups.push({
      id: UNAVAILABLE_GROUP,
      name: '',
      choices: [{ value: currentValue, name: currentValue }],
    });
  }

  const configId = typeof option.id === 'string' ? option.id : MODEL_OPTION_ID;
  return { configId, currentValue, groups };
}

// The thinking selector out of a response's `configOptions`, or null when the
// selected model declares no thinking control. Its values are canonical levels;
// the model's wire values never reach the client.
export function parseThinkingOptions(
  configOptions: unknown,
): ThinkingOptions | null {
  if (!Array.isArray(configOptions)) return null;
  const option = configOptions.find(
    (entry) =>
      isJson(entry) &&
      (entry.id === THINKING_OPTION_ID || entry.category === 'thought_level'),
  );
  if (!isJson(option)) return null;

  const choices = choicesOf(option.options);
  if (choices.length === 0) return null;
  return {
    configId: typeof option.id === 'string' ? option.id : THINKING_OPTION_ID,
    currentValue:
      typeof option.currentValue === 'string' ? option.currentValue : '',
    choices,
  };
}

// The approval switch out of a response's `configOptions`, or null when the
// agent offered none.
export function parseApprovalOptions(
  configOptions: unknown,
): ApprovalOptions | null {
  if (!Array.isArray(configOptions)) return null;
  const option = configOptions.find(
    (entry) =>
      isJson(entry) &&
      entry.type === 'boolean' &&
      (entry.id === APPROVAL_OPTION_ID || entry.category === '_approval'),
  );
  if (!isJson(option) || typeof option.currentValue !== 'boolean') return null;
  return {
    configId: typeof option.id === 'string' ? option.id : APPROVAL_OPTION_ID,
    currentValue: option.currentValue,
  };
}

// The sandbox mode state out of a response's `modes`, or null when the agent
// advertises none.
export function parseSandboxModeState(
  modes: unknown,
): SandboxModeOptions | null {
  const state = modes as Json | undefined;
  if (!state || typeof state.currentModeId !== 'string') return null;
  const raw = Array.isArray(state.availableModes) ? state.availableModes : [];
  const choices: ModelChoice[] = raw.flatMap((entry) => {
    if (!isJson(entry) || typeof entry.id !== 'string') return [];
    return [
      {
        value: entry.id,
        name: typeof entry.name === 'string' ? entry.name : entry.id,
      },
    ];
  });
  return {
    currentValue: state.currentModeId,
    choices,
  };
}

// Switches a session's sandbox mode. Standard ACP, so a third-party client can
// do this too; which modes exist is the agent's decision.
export async function setSessionMode(
  sessionId: string,
  modeId: string,
): Promise<void> {
  await rpcRequest('session/set_mode', { sessionId, modeId });
}

// Everything a response's `configOptions` may carry that this client renders.
export interface SessionOptions {
  model: ModelOptions | null;
  thinking: ThinkingOptions | null;
  approval: ApprovalOptions | null;
}

export function parseSessionOptions(configOptions: unknown): SessionOptions {
  return {
    model: parseModelOptions(configOptions),
    thinking: parseThinkingOptions(configOptions),
    approval: parseApprovalOptions(configOptions),
  };
}

// Switches the model a session runs on. ACP's own method, so a third-party
// client can do this too; only the value's spelling is SrudAgent's.
//
// `configId` is the agent's own name for the option, as returned with the
// selector: ACP reserves the `model` category but not the id, so a client that
// assumed `model` would fail against an agent that named it something else.
//
// Returns the whole selector back, rather than an acknowledgement, so the UI
// renders the result of its own change without asking again.
export async function setSessionModel(
  sessionId: string,
  configId: string,
  model: string,
): Promise<SessionOptions> {
  return setSessionOption(sessionId, configId, model);
}

// Switches the thinking level a session sends. The reply carries both selectors,
// because a switch can project the stored level onto a new model's vocabulary.
export async function setSessionThinking(
  sessionId: string,
  configId: string,
  level: string,
): Promise<SessionOptions> {
  return setSessionOption(sessionId, configId, level);
}

// Switches whether a session asks before running a gated tool call. ACP's own
// boolean config value, so a third-party client can send the same request.
export async function setSessionApproval(
  sessionId: string,
  configId: string,
  ask: boolean,
): Promise<SessionOptions> {
  const result = await rpcRequest('session/set_config_option', {
    sessionId,
    configId,
    type: 'boolean',
    value: ask,
  });
  return parseSessionOptions(result.configOptions);
}

async function setSessionOption(
  sessionId: string,
  configId: string,
  value: string,
): Promise<SessionOptions> {
  const result = await rpcRequest('session/set_config_option', {
    sessionId,
    configId,
    value,
  });
  return parseSessionOptions(result.configOptions);
}

// Reads the selectors a session is offered right now. ACP has no method for
// this: it sends them when a session is created, opened, or changed. This
// extension is how a client refreshes the session on screen after the provider
// catalog changed, without replaying its conversation.
export async function readSessionOptions(
  sessionId: string,
): Promise<SessionOptions> {
  const result = await rpcRequest('_srud/unstable/session/config_options', {
    sessionId,
  });
  return parseSessionOptions(result.configOptions);
}

// ---------------------------------------------------------------------------
// Providers and their credentials
// ---------------------------------------------------------------------------

// Something a model accepts as input, besides the text it always takes.
export type Modality = 'image' | 'audio' | 'video';

// What a model accepts, in a stable order for display.
export const MODALITIES: readonly Modality[] = ['image', 'audio', 'video'];

// One model a provider offers.
//
// `modalities` is what the model accepts besides text; empty is a text-only
// model, and is what every model written before the field existed reads as.
// `contextWindow` is the maximum context in tokens as configured by the user;
// absent means no window was set, and usage is not shown for that model.
export interface ProviderModel {
  id: string;
  name?: string;
  modalities: Modality[];
  contextWindow?: number;
  thinking?: ThinkingConfig;
}

// One configured provider, as the panel is shown it.
//
// `apiKey` is a masked rendering — enough to tell two keys apart, not enough to
// use one — and `hasKey` says whether there is one at all. The real credential
// never leaves the agent.
export interface Provider {
  id: string;
  name: string;
  baseUrl: string;
  apiKey?: string;
  hasKey: boolean;
  models: ProviderModel[];
}

// A provider as a write request describes it.
//
// `apiKey` absent means "keep what is stored". That is not the same as clearing
// it: a panel that read a masked key back and saved the provider unchanged must
// not overwrite the real credential with its own display value. The empty string
// is how a key is cleared.
export interface ProviderDraft {
  id: string;
  name: string;
  baseUrl: string;
  apiKey?: string;
  models: ProviderModel[];
}

// Every configured provider, and the model new sessions start from.
export interface ProviderCatalog {
  providers: Provider[];
  default: string | null;
}

// Reads a model's modality list, dropping anything unrecognised. A missing or
// malformed list is a text-only model, which is also what an older record means.
function parseModalities(value: unknown): Modality[] {
  if (!Array.isArray(value)) return [];
  const seen = new Set<Modality>();
  for (const entry of value) {
    if (MODALITIES.includes(entry as Modality)) seen.add(entry as Modality);
  }
  return MODALITIES.filter((modality) => seen.has(modality));
}

// A context window only exists as a positive whole number of tokens; anything
// else — absent, malformed, zero — reads as "no window configured".
function parseContextWindow(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isInteger(value) && value > 0
    ? value
    : undefined;
}

function isThinkingLevel(value: unknown): value is ThinkingLevel {
  return (
    typeof value === 'string' &&
    THINKING_LEVELS.includes(value as ThinkingLevel)
  );
}

// What a model declares about thinking, or undefined when it declares nothing.
//
// The declaration is checked against this client's vocabulary: a level it
// cannot name is dropped, and a declaration whose default is missing or not
// among its levels reads as no control at all.
function parseThinkingConfig(value: unknown): ThinkingConfig | undefined {
  if (!isJson(value) || !isThinkingLevel(value.default)) return undefined;
  const raw = isJson(value.levels) ? value.levels : {};
  const levels: Partial<Record<ThinkingLevel, string>> = {};
  for (const level of THINKING_LEVELS) {
    const wire = raw[level];
    if (typeof wire === 'string' && wire.trim() !== '') levels[level] = wire;
  }
  if (levels[value.default] === undefined) return undefined;
  return { default: value.default, levels };
}

function parseCatalog(result: Json): ProviderCatalog {
  const providers = Array.isArray(result.providers) ? result.providers : [];
  return {
    providers: providers.flatMap((entry) => {
      if (!isJson(entry) || typeof entry.id !== 'string') return [];
      const models = Array.isArray(entry.models) ? entry.models : [];
      return [
        {
          id: entry.id,
          name: typeof entry.name === 'string' ? entry.name : entry.id,
          baseUrl: typeof entry.baseUrl === 'string' ? entry.baseUrl : '',
          apiKey: typeof entry.apiKey === 'string' ? entry.apiKey : undefined,
          hasKey: entry.hasKey === true,
          models: models.flatMap((model) =>
            isJson(model) && typeof model.id === 'string'
              ? [
                  {
                    id: model.id,
                    name:
                      typeof model.name === 'string' ? model.name : undefined,
                    modalities: parseModalities(model.modalities),
                    contextWindow: parseContextWindow(model.contextWindow),
                    thinking: parseThinkingConfig(model.thinking),
                  },
                ]
              : [],
          ),
        },
      ];
    }),
    default: typeof result.default === 'string' ? result.default : null,
  };
}

// The configured providers. Each of the four calls below answers with the whole
// catalog, so the panel renders the result of its own edit without asking again.
export async function listProviders(): Promise<ProviderCatalog> {
  return parseCatalog(await rpcRequest('_srud/unstable/provider/list', {}));
}

// Adds a provider, or replaces the one whose id it names.
export async function saveProvider(
  provider: ProviderDraft,
): Promise<ProviderCatalog> {
  return parseCatalog(
    await rpcRequest('_srud/unstable/provider/set', { provider }),
  );
}

export async function deleteProvider(
  providerId: string,
): Promise<ProviderCatalog> {
  return parseCatalog(
    await rpcRequest('_srud/unstable/provider/delete', { providerId }),
  );
}

// Chooses the model new sessions start from. Sessions already open keep their
// own choice: this is a default, not a broadcast.
export async function setDefaultModel(model: string): Promise<ProviderCatalog> {
  return parseCatalog(
    await rpcRequest('_srud/unstable/provider/set_default', { model }),
  );
}

// The MCP servers this app's sessions run with.
//
// ACP carries the list per session, and the agent keeps it between sessions
// in `mcp.json` under its configuration directory. The list is the client's
// to hold: a session opened with no server is one with the agent's own set,
// and a session opened with an empty list is one with none.

async function rpcMcp<T>(
  method: string,
  params: Record<string, unknown> = {},
): Promise<T> {
  return (await rpcRequest(method, params)) as T;
}

/** The configured servers, in the order the file lists them. */
export async function listMcpServers(): Promise<McpServerSpec[]> {
  return (await rpcMcp<McpCatalog>('_srud/unstable/mcp/list')).servers;
}

/** Adds a server, or replaces the one with the same name. */
export async function saveMcpServer(
  server: McpServerSpec,
): Promise<McpCatalog> {
  return rpcMcp<McpCatalog>('_srud/unstable/mcp/set', { server });
}

/** Removes a server by name. */
export async function deleteMcpServer(name: string): Promise<McpCatalog> {
  return rpcMcp<McpCatalog>('_srud/unstable/mcp/delete', { name });
}

/** Adds or replaces several servers at once. */
export async function importMcpServers(
  servers: McpServerSpec[],
): Promise<{ servers: McpServerSpec[]; added: string[]; replaced: string[] }> {
  return rpcMcp('_srud/unstable/mcp/import', { servers });
}

/** The tools one server declares. The server is probed and closed at once. */
export async function listMcpTools(
  server: McpServerSpec,
): Promise<McpToolInfo[]> {
  return (
    await rpcMcp<{ tools: McpToolInfo[] }>('_srud/unstable/mcp/tools', {
      server,
    })
  ).tools;
}
