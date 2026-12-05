import { create } from 'zustand';
import { toast } from 'sonner';
import type {
  Attachment,
  BackgroundJob,
  ContextBlock,
  McpStatus,
  ModelOptions,
  SandboxModeOptions,
  Session,
  Step,
  ThinkingOptions,
  ToolCall,
  ToolDiff,
  Turn,
  TurnEndReason,
  TurnError,
  UsageState,
} from './types';
import { DEFAULT_SANDBOX_MODE } from './types';
import { t } from './i18n';
import { loadDrafts, saveDrafts } from './drafts';
import {
  draftModelOptions,
  draftThinkingOptions,
  useProviderStore,
} from './providers';
import {
  cancelTurn,
  compactSession as requestCompact,
  deleteSession as requestDelete,
  forkSession as requestFork,
  initialize,
  killJob as requestKillJob,
  listSessions,
  loadSession,
  newSession,
  onNotify,
  parseSessionOptions,
  readSessionOptions,
  setSessionModel,
  setSessionMode,
  setSessionThinking,
  type ListedSession,
  type LoadedSession,
  type LoadedTurnEnd,
  type SessionOptions,
  RpcFailure,
  regenerateTurn as requestRegenerate,
  sendPrompt,
  steerTurn as requestSteer,
  SESSION_NOT_FOUND,
  SRUD_JOB_UPDATED,
  SRUD_SESSION_COMPACTED,
  SRUD_SESSION_COMPACTION_DELTA,
  SRUD_SESSION_MCP_STATUS,
  SRUD_TURN_ENDED,
  setSessionTitle,
  type Json,
} from './acp';

let idCounter = 1000;
const uid = (prefix: string) => `${prefix}${idCounter++}`;

// ACP stop reasons mapped onto the UI's turn-end vocabulary.
function mapStopReason(reason: string): TurnEndReason {
  if (reason === 'cancelled') return 'interrupted';
  if (reason === 'blocked') return 'blocked';
  return 'completed';
}

function textOf(block: unknown): string | null {
  const b = block as Json | undefined;
  if (b && b.type === 'text' && typeof b.text === 'string') return b.text;
  return null;
}

function imageOf(block: unknown): Attachment | null {
  const b = block as Json | undefined;
  if (
    b &&
    b.type === 'image' &&
    typeof b.data === 'string' &&
    typeof b.mimeType === 'string'
  ) {
    return { id: uid('img'), mime: b.mimeType, data: b.data };
  }
  return null;
}

// The result text of a tool_call_update: content blocks first, raw output
// as a fallback.
function resultOf(update: Json): string {
  const items = update.content as Json[] | undefined;
  if (Array.isArray(items)) {
    const text = items
      .map((item) => textOf(item) ?? textOf(item?.content))
      .filter((s): s is string => s !== null)
      .join('\n');
    if (text) return text;
  }
  return update.rawOutput === undefined ? '' : JSON.stringify(update.rawOutput);
}

// The file changes a tool call reports from its content blocks.
//
// Returns null when the update carries no content collection at all: ACP
// updates replace collections rather than extend them, so absent means "leave
// what is there" while an empty list means "the call reports no changes".
function diffsOf(update: Json): ToolDiff[] | null {
  const items = update.content as Json[] | undefined;
  if (!Array.isArray(items)) return null;
  return items
    .filter((item) => (item as Json | undefined)?.type === 'diff')
    .map((item) => {
      const block = item as Json;
      return {
        path: String(block.path ?? ''),
        oldText: typeof block.oldText === 'string' ? block.oldText : null,
        newText: String(block.newText ?? ''),
      };
    });
}

// Whether a tool call is still being written out by the model.
//
// ACP's `pending` is documented as a call whose input is streaming, and it is the
// default, so an agent that leaves it unset is saying the same thing by saying
// nothing — which is what SrudAgent's own announcement does.
//
// An unset status is read as pending only when there is no input either. A call
// that arrived whole without a status has plainly stopped waiting for its
// arguments, and treating it as pending would put the waiting mark over a
// complete one.
function isPending(update: Json): boolean {
  const status = update.status;
  if (status === 'pending') return true;
  if (status !== undefined) return false;
  return update.rawInput === undefined;
}

// The parts of a call a `tool_call` update describes.
//
// A call arrives as an announcement with a name and no input, and the input comes
// later — either as an update or, from a replayed log, in the same update. Which
// is why `args` is empty rather than absent for one that has none yet.
function toolCallFields(update: Json, id: string): ToolCall {
  const name = String(update.name ?? update.title ?? 'tool');
  const call: ToolCall = {
    id,
    name,
    title: typeof update.title === 'string' ? update.title : name,
    args: update.rawInput === undefined ? '' : JSON.stringify(update.rawInput),
    pending: isPending(update),
  };
  // Set only when the update carries content, so a call described further by a
  // content-less update keeps the diffs it already reported.
  const diffs = diffsOf(update);
  if (diffs) call.diffs = diffs;
  return call;
}

// The call with this id, wherever it is among the steps.
function findCall(steps: Step[], id: string): ToolCall | undefined {
  for (const step of steps) {
    const call = step.toolCalls.find((c) => c.id === id);
    if (call) return call;
  }
  return undefined;
}

/**
 * The step the agent numbered, creating it when this update is its first.
 */
function stepFor(steps: Step[], index: number): Step {
  const found = steps.find((step) => step.backendStep === index);
  if (found) return found;
  const created: Step = {
    id: uid('st'),
    backendStep: index,
    assistantText: '',
    toolCalls: [],
  };
  steps.push(created);
  return created;
}

// The `_meta.srud` an update carries, if any.
function srudMeta(params: Json): Json {
  const meta = params._meta as Json | undefined;
  return (meta?.srud as Json | undefined) ?? meta ?? {};
}

/**
 * The step an update belongs to, when the agent numbers its steps.
 */
function stepIndexOf(params: Json): number | null {
  const step = srudMeta(params).stepIndex;
  return typeof step === 'number' && Number.isInteger(step) && step > 0
    ? step
    : null;
}

// The turn an update belongs to, when it says.
function turnIdOf(params: Json): string | null {
  const id = srudMeta(params).turnId;
  return typeof id === 'string' ? id : null;
}

// The tags the agent opens one of its own context blocks with. They arrive as
// user messages because that is what they are in history; the tag is what tells
// them apart from something the user typed.
const CONTEXT_OPEN = '<env-context>';
const CONTEXT_UPDATE_OPEN = '<env-context-update>';
const JOB_RESULT_OPEN = '<job-result>';

// Which context block a user message is, when it is one.
function contextKindOf(text: string): ContextBlock['kind'] | null {
  if (text.startsWith(CONTEXT_OPEN)) return 'context';
  if (text.startsWith(CONTEXT_UPDATE_OPEN)) return 'update';
  if (text.startsWith(JOB_RESULT_OPEN)) return 'job';
  return null;
}

// The number an update was assigned in its session's stream, when the agent
// numbers it. Absent means the agent does not number updates, and then nothing
// can be said about what was missed.
function seqOf(params: Json): number | null {
  const seq = srudMeta(params).seq;
  return typeof seq === 'number' && Number.isInteger(seq) && seq > 0
    ? seq
    : null;
}

// The turn an update says was discarded, when it says so. A discard rides on an
// otherwise empty `session_info_update`, because ACP has no update that takes a
// turn back.
function discardedTurn(params: Json): string | null {
  const id = srudMeta(params).turnDiscarded;
  return typeof id === 'string' ? id : null;
}

// The turn a replacement is waiting for: the newest turn this client opened and
// the agent has not named yet. A replacement reuses the turn it replaces, so
// that turn is unnamed and empty for the length of the request, and the first
// update of the answer names it from there.
function replacingTurn(turns: Turn[]): number {
  const at = unclaimedTurn(turns);
  if (at < 0) return -1;
  return turns[at].steps.length === 0 ? at : -1;
}

// Finds the turn an update belongs to, and opens one when there is none.
//
// The agent's turn id is the authority: every update names the turn it is part
// of, so a client can place an update without having been there when the turn
// opened — which is all it takes for a replay to land in the turns it belongs
// to. Live, `sendTurn` opened the turn before the request went out and the first
// update's id is adopted into it, so both paths end up with the same shape. A
// replay has no such turn, so one is opened with its text still empty for the
// user message to fill.
function locateTurn(
  turns: Turn[],
  turnId: string | null,
): { turns: Turn[]; index: number; opened: boolean } | null {
  const named =
    turnId === null ? -1 : turns.findIndex((tt) => tt.backendTurnId === turnId);
  if (named >= 0) return { turns, index: named, opened: false };

  // The answer a replacement is waiting for, named by the agent's first update
  // of the turn it is running in place of the one that was taken back.
  if (turnId !== null) {
    const replacing = replacingTurn(turns);
    if (replacing >= 0) {
      const next = [...turns];
      next[replacing] = { ...next[replacing], backendTurnId: turnId };
      return { turns: next, index: replacing, opened: false };
    }
  }

  // The turn this client opened, before the agent has named it. An update that
  // names no turn at all lands there too.
  const unclaimed = unclaimedTurn(turns);
  if (unclaimed >= 0) {
    const next = [...turns];
    next[unclaimed] = {
      ...next[unclaimed],
      backendTurnId: turnId ?? undefined,
    };
    return { turns: next, index: unclaimed, opened: false };
  }

  if (turnId === null) return null;
  const fresh: Turn = {
    id: uid('t'),
    userInput: '',
    steps: [],
    backendTurnId: turnId,
    createdAt: Date.now(),
  };
  return { turns: [...turns, fresh], index: turns.length, opened: true };
}

// The newest turn the agent has not named yet, or -1. Backwards because the turn
// a client opened is its newest one, while every older turn was named by the
// update that opened it.
function unclaimedTurn(turns: Turn[]): number {
  for (let i = turns.length - 1; i >= 0; i -= 1) {
    if (turns[i].backendTurnId === undefined) return i;
  }
  return -1;
}

// What a turn holds that survives its output being discarded: the message it
// answered and the images sent with it. Those are the entries the agent keeps
// when it takes the answer back, so the client keeps them on screen while
// everything the answer added goes. A steer recorded inside the turn goes with
// the answer: the replacement starts from the message the turn opened with.
function withoutOutput(turn: Turn): Turn {
  return {
    id: turn.id,
    userInput: turn.userInput,
    images: turn.images,
    backendTurnId: turn.backendTurnId,
    steps: [],
    createdAt: turn.createdAt,
  };
}

// Applies one `session/update` notification to the session it names.
//
// `replaying` marks the updates a `session/load` hands over: they carry a
// conversation from the past, so they must not restamp the session as though
// it had just been active.
function applyUpdate(
  session: Session,
  params: Json,
  replaying: boolean,
): Session | null {
  const update = params.update as Json | undefined;
  if (!update) return null;
  const kind = String(update.sessionUpdate ?? '');

  // A replayed update that straggles in after the reply is still history: the
  // reply already listed the end of the turn it names.
  const replayedEnd = replayEndOf(session, turnIdOf(params));
  const historical = replaying || replayedEnd !== undefined;

  // A discard is read before the update it rides on, because that update is a
  // `session_info_update` with no title, and the title branch below would
  // otherwise take it for a session renamed to nothing.
  const discarded = discardedTurn(params);
  if (discarded !== null) {
    // Live, the turn being replaced is the one holding the reply — it gave up
    // its name when the request went out, and the answer it held is what the
    // discard takes. A replay has no such turn and finds it by the id the
    // discard names.
    const waiting = replacingTurn(session.turns);
    const at =
      waiting >= 0
        ? waiting
        : session.turns.findIndex((tt) => tt.backendTurnId === discarded);
    if (at < 0) return null;
    const next = [...session.turns];
    next[at] = withoutOutput(next[at]);
    return {
      ...session,
      turns: next,
      updatedAt: historical ? session.updatedAt : Date.now(),
    };
  }

  // A title change is session-level, not turn-level, so it applies whether or
  // not a turn is open — the first prompt names the session before any output.
  if (kind === 'session_info_update') {
    const title = typeof update.title === 'string' ? update.title : null;
    return {
      ...session,
      title,
      updatedAt: historical ? session.updatedAt : Date.now(),
    };
  }

  // A usage report is session-level too: it describes the context the session
  // is working in, not one turn's output, and it applies whether or not a turn
  // is open. The stable fields give the newest occupancy; the `_meta.srud.usage`
  // breakdown adds up across reports for the cache hit rate.
  if (kind === 'usage_update') {
    const used = Number(update.used);
    const size = Number(update.size);
    if (!Number.isFinite(used) || !Number.isFinite(size)) return null;
    const breakdown = srudMeta(params).usage as Json | undefined;
    // A count the breakdown leaves out reads as zero: providers report
    // differently, and a missing field means "not reported", not "unknown".
    const step = (field: string) =>
      typeof breakdown?.[field] === 'number' ? breakdown[field] : 0;
    const total = (field: keyof UsageState) =>
      (session.usage?.[field] ?? 0) + step(field);
    // The step's two spans, when it reported both: one without the other cannot
    // say how long either half took.
    const timing = srudMeta(params).timing as Json | undefined;
    const firstTokenMs =
      typeof timing?.firstTokenMs === 'number' ? timing.firstTokenMs : null;
    const decodeMs =
      typeof timing?.decodeMs === 'number' ? timing.decodeMs : null;
    const timed = firstTokenMs !== null && decodeMs !== null;
    return {
      ...session,
      usage: {
        used,
        size,
        inputTokens: total('inputTokens'),
        outputTokens: total('outputTokens'),
        cachedInputTokens: total('cachedInputTokens'),
        cacheWriteInputTokens: total('cacheWriteInputTokens'),
        reasoningOutputTokens: total('reasoningOutputTokens'),
        timedSteps: (session.usage?.timedSteps ?? 0) + (timed ? 1 : 0),
        firstTokenMs: (session.usage?.firstTokenMs ?? 0) + (firstTokenMs ?? 0),
        decodeMs: (session.usage?.decodeMs ?? 0) + (decodeMs ?? 0),
        timedOutputTokens:
          (session.usage?.timedOutputTokens ?? 0) +
          (timed ? step('outputTokens') : 0),
      },
      updatedAt: historical ? session.updatedAt : Date.now(),
    };
  }

  // So is a model or thinking change: it was already recorded when this arrived,
  // since the notification is how another client's switch reaches this one. The
  // whole option set comes with it, so the lists and the selections cannot
  // disagree.
  if (kind === 'config_option_update') {
    const { model, thinking } = parseSessionOptions(update.configOptions);
    // An agent may offer thinking without a model selector, so both have to be
    // absent before the update is nothing this client renders.
    if (!model && !thinking) return null;
    return {
      ...session,
      model,
      thinking,
      updatedAt: historical ? session.updatedAt : Date.now(),
    };
  }

  // A mode switch carries only the id that is now active; the available list
  // came with the session and does not change while it is open.
  if (kind === 'current_mode_update') {
    const currentValue =
      typeof update.currentModeId === 'string' ? update.currentModeId : null;
    if (!currentValue || !session.sandboxMode) return null;
    return {
      ...session,
      sandboxMode: { ...session.sandboxMode, currentValue },
      updatedAt: historical ? session.updatedAt : Date.now(),
    };
  }

  // Read before a turn is located, so a turn is never opened for an update that
  // turns out to carry nothing.
  const userText =
    kind === 'user_message_chunk' ? textOf(update.content) : null;
  const userImage =
    kind === 'user_message_chunk' ? imageOf(update.content) : null;
  if (kind === 'user_message_chunk' && userText === null && userImage === null)
    return null;

  const found = locateTurn(session.turns, turnIdOf(params));
  if (!found) return null;
  const { index } = found;

  const turn = { ...found.turns[index] };

  // A turn whose end the agent already reported — by the reply a replay came
  // with, or by the status channel for one it started on its own — lands
  // closed however its updates are ordered. Updates that arrive afterwards
  // still fill it in; they just no longer describe a running turn.
  const announcedEnd = replayedEnd ?? liveEndOf(session, turnIdOf(params));
  if (announcedEnd !== undefined && turn.endReason === undefined) {
    turn.endReason = announcedEnd.endReason;
    turn.endedAt = Date.now();
    if (announcedEnd.error !== undefined) {
      turn.error = { message: announcedEnd.error };
    }
    forgetLiveEnd(session.backendId, announcedEnd.turnId);
  }

  if (kind === 'user_message_chunk') {
    // An image is recorded after the text it was sent with, so it extends the
    // turn instead of opening anything of its own.
    if (userImage !== null) {
      turn.images = [...(turn.images ?? []), userImage];
    }
    if (userText !== null) {
      const context = contextKindOf(userText);
      if (context !== null) {
        // A block the agent wrote is its own card, not input: it was not said by
        // the user, so it must fill neither a bubble nor a steer slot.
        turn.contextBlocks = [
          ...(turn.contextBlocks ?? []),
          { kind: context, text: userText },
        ];
      } else if (!turn.userInput) {
        // A user message is not a step — steps are what the agent did — so it
        // settles the turn's text and nothing else. That text is what fills in a
        // turn which came from the log; a turn this client opened already knows
        // it, because it is what was sent.
        turn.userInput = userText;
      } else if (userText !== turn.userInput) {
        // A steered message is a new user input arriving mid-turn. Text matching
        // what the turn already holds is the sent message coming back, so it
        // changes nothing; anything else is a steer and becomes its own bubble.
        turn.steeredInputs = [...(turn.steeredInputs ?? []), userText];
      }
    }
  } else {
    const steps = turn.steps.map((st) => ({
      ...st,
      toolCalls: [...st.toolCalls],
    }));
    const last = steps[steps.length - 1];
    // A numbered step is grouped by the index the agent gave it; an update
    // carrying no index falls back to grouping by arrival order.
    const stepIndex = stepIndexOf(params);

    if (kind === 'agent_thought_chunk') {
      const text = textOf(update.content);
      if (text === null) return null;
      if (stepIndex !== null) {
        const step = stepFor(steps, stepIndex);
        step.thought = (step.thought ?? '') + text;
      } else if (!last || last.toolCalls.length > 0) {
        // Reasoning opens a step the way message text does — a step is one
        // sampling, and thinking is what that sampling produced first. Reasoning
        // seen after the step's tool calls belongs to the next sampling.
        steps.push({
          id: uid('st'),
          thought: text,
          assistantText: '',
          toolCalls: [],
        });
      } else {
        last.thought = (last.thought ?? '') + text;
      }
    } else if (kind === 'agent_message_chunk') {
      const text = textOf(update.content);
      if (text === null) return null;
      if (stepIndex !== null) {
        stepFor(steps, stepIndex).assistantText += text;
      } else if (!last || last.toolCalls.length > 0) {
        // A step ends at its tool calls; text after them opens a new step.
        steps.push({ id: uid('st'), assistantText: text, toolCalls: [] });
      } else {
        last.assistantText += text;
      }
    } else if (kind === 'tool_call') {
      const id = String(update.toolCallId ?? uid('tc'));
      const existing = findCall(steps, id);
      // A call that is already on screen is being described further, not added:
      // the agent announces a tool before the model has written its arguments,
      // and an agent that sends the whole call twice must not produce two rows.
      if (existing) {
        Object.assign(existing, toolCallFields(update, id));
        return null;
      }
      const call = toolCallFields(update, id);
      if (stepIndex !== null) {
        stepFor(steps, stepIndex).toolCalls.push(call);
      } else if (last) {
        // The call belongs to the current step — one sampling streams its text
        // then issues its calls. Only a fresh turn (no step yet) opens a new one.
        last.toolCalls.push(call);
      } else {
        steps.push({ id: uid('st'), assistantText: '', toolCalls: [call] });
      }
    } else if (kind === 'tool_call_update') {
      const callId = String(update.toolCallId ?? '');
      let matched = false;
      for (const step of steps) {
        const tc = step.toolCalls.find((c) => c.id === callId);
        if (tc) {
          // An update that arrives at all means the agent has moved past naming
          // the call, whether or not it says where it moved to.
          if (!isPending(update)) tc.pending = false;
          if (update.rawInput !== undefined)
            tc.args = JSON.stringify(update.rawInput);
          if (typeof update.title === 'string') tc.title = update.title;
          const diffs = diffsOf(update);
          if (diffs) tc.diffs = diffs;
          tc.result = resultOf(update);
          // The backend states whether the tool failed rather than leaving it to
          // be read off the text, which the UI needs before it can render
          // anything.
          const raw = update.rawOutput as Json | undefined;
          tc.isError =
            raw !== null && typeof raw === 'object' && 'is_error' in raw
              ? Boolean((raw as Json).is_error)
              : undefined;
          matched = true;
          break;
        }
      }
      if (!matched) return null;
    } else {
      return null;
    }

    turn.steps = steps;
  }

  // Copied before the turn is written back, so the session's own array is never
  // mutated: the store compares by reference to decide what to re-render.
  const next = [...found.turns];
  next[index] = turn;
  return {
    ...session,
    turns: next,
    updatedAt: historical ? session.updatedAt : Date.now(),
  };
}

// ---------------------------------------------------------------------------
// Batching of session/update notifications (production only)
// ---------------------------------------------------------------------------
//
// A history replay can fire hundreds of `session/update` notifications in a few
// milliseconds. Applying each one as a separate `set()` re-renders the transcript
// hundreds of times. These accumulate notifications and flush them in one state
// write per animation frame. Only used outside tests (see onNotify).

const pendingUpdates: Json[] = [];
let flushScheduled = false;

function flushPendingUpdates() {
  flushScheduled = false;
  if (pendingUpdates.length === 0) return;

  const batch = pendingUpdates.splice(0);
  const byTarget = new Map<string, Json[]>();
  for (const params of batch) {
    const target = String(params.sessionId ?? '');
    let list = byTarget.get(target);
    if (!list) {
      list = [];
      byTarget.set(target, list);
    }
    list.push(params);
  }

  const state = useSessionStore.getState();
  const sessions = state.sessions;
  let next = sessions;
  let changed = false;

  for (const [target, updates] of byTarget) {
    const index = next.findIndex((s) => s.backendId === target);
    if (index < 0) continue;

    let session = next[index];
    for (const params of updates) {
      const updated = applyUpdate(session, params, replaying.has(target));
      if (updated) {
        session = updated;
        changed = true;
      }
    }

    if (session !== next[index]) {
      if (next === sessions) next = [...sessions];
      next[index] = session;
    }
  }

  if (changed) useSessionStore.setState({ sessions: next });
}

// Flush any pending batched updates synchronously. Called from select's
// .finally() to ensure the conversation is fully applied before the loading
// indicator goes away.
export function flushPendingReplayUpdates() {
  flushPendingUpdates();
}

interface SessionState {
  sessions: Session[];
  activeId: string;
  // Set when the backend handshake or a request fails; shown by the UI.
  initError: string | null;
  // Loads in flight. Counted rather than flagged: a session that cannot be loaded
  // hands the view to its neighbour, so a second load can start before the first
  // has finished failing, and one flag cleared by the first to settle would open
  // the prompt while the second is still arriving.
  reopeningCount: number;
  // Sessions a delete is in flight for. The row stays until the agent agrees —
  // a refused delete must lose nothing — and this is what the sidebar shows
  // while it waits.
  deletingIds: string[];
  // Sessions whose last turn ended while they were off screen. Held until the
  // session is opened; the sidebar holds a dot for it until then.
  unreadIds: string[];
  // What each session's input box holds, keyed by `draftKeyOf`.
  drafts: Record<string, string>;
  setDraft: (id: string, text: string) => void;
  // Images pasted into each session's box, keyed like drafts. Memory only: an
  // image is not kept across restarts, unlike the draft it was attached to.
  attachments: Record<string, Attachment[]>;
  setAttachments: (id: string, attachments: Attachment[]) => void;
  init: () => Promise<void>;
  select: (id: string) => void;
  addSession: (cwd?: string) => void;
  // Points a draft at a directory. A session that has already been created
  // keeps the one it was created with: ACP fixes `cwd` at setup.
  setWorkspace: (id: string, path: string) => void;
  // `sessionId` names the conversation to run in; the visible box leaves it
  // out and the active session is used. Images are sent with the text and
  // cannot be queued: a turn already running takes text only.
  sendTurn: (
    userInput: string,
    sessionId?: string,
    attachments?: Attachment[],
  ) => void;
  queueFollowup: (text: string) => void;
  removeFollowup: (index: number) => void;
  steerFollowup: (index: number) => void;
  stopTurn: () => void;
  // Asks the agent to stop one of the active session's background jobs. The row
  // shows a stopping state until the job's own settled event arrives.
  stopJob: (jobId: string) => void;
  // Discards a finished turn's output and asks the model again in the same
  // place. The message the turn answered stays where it is, and the new answer
  // fills the same turn when it arrives.
  regenerateTurn: (turn: Turn) => void;
  // Replaces the active session's history with a summary of it. The agent asks
  // its own model for the summary; the turns on screen give way to it.
  compactSession: () => void;
  // Asks for the active session's selectors again when the provider catalog
  // has moved on since they were read.
  refreshOptions: () => void;
  setModel: (model: string) => void;
  setThinking: (level: string) => void;
  setSandboxMode: (mode: string) => void;
  renameSession: (id: string, title: string) => void;
  // Copies the session's history into a session of its own and opens it. The
  // fork is a backend session from the first moment: a draft has nothing there
  // to copy.
  forkSession: (id: string) => void;
  deleteSession: (id: string) => void;
}

// A session's conversation is on its way in.
export function isReopening(
  state: Pick<SessionState, 'reopeningCount'>,
): boolean {
  return state.reopeningCount > 0;
}

// What a session's input box shows: the draft filed under its key, or empty
// when it has none.
export function draftFor(
  state: Pick<SessionState, 'sessions' | 'drafts'>,
  id: string,
): string {
  return state.drafts[draftKeyOf(state.sessions, id)] ?? '';
}

// A stable empty list, so a box holding no images keeps returning the same
// reference and a selector on it does not re-render on every store write.
const NO_ATTACHMENTS: Attachment[] = [];

// The images a session's input box holds.
export function attachmentsFor(
  state: Pick<SessionState, 'sessions' | 'attachments'>,
  id: string,
): Attachment[] {
  return state.attachments[draftKeyOf(state.sessions, id)] ?? NO_ATTACHMENTS;
}

// The backend sessions whose `session/load` is still in flight. The updates they
// hand over replay a conversation from the past, so they must not restamp the
// session's `updatedAt` and make a stale row read as "just now".
const replaying = new Set<string>();

// The newest sequence number applied for each backend session.
//
// Updates are increments, so a number that skips means the channel dropped what
// came between. Cleared when a load starts, then seeded from the load response's
// own last number: the replay is taken from there rather than from the stream,
// so what counts as "already applied" is exactly what the response carried.
const lastSeq = new Map<string, number>();

// The repairs already spent on one open of a session. A session with a
// persistently lagging stream would otherwise reload in a loop; once the budget
// is gone the loss is reported instead of retried.
const repairCounts = new Map<string, number>();

// How many times one open may rebuild its conversation before giving up.
const MAX_REPAIRS = 3;

// A gap while a turn was running waits for the turn to close: the text a turn
// has produced since its last flush exists only in the stream, and rebuilding
// the conversation mid-turn would drop it.
const repairPending = new Set<string>();

// MCP status that arrived before the session it names was in the store.
//
// `session/new` starts its servers before it answers, so their status can reach
// the window while the request that creates the session is still in flight.
// These are applied when the backend id is linked; the cap keeps a session
// deleted before that from holding memory.
const pendingMcpStatus = new Map<string, McpStatus>();
const MAX_PENDING_MCP_STATUS = 64;

function isMcpConnectionState(value: unknown): value is McpStatus['state'] {
  return value === 'connecting' || value === 'ready' || value === 'failed';
}

function parseMcpStatus(params: Json): McpStatus | null {
  if (!isMcpConnectionState(params.state)) return null;
  const servers = Array.isArray(params.servers)
    ? params.servers.flatMap((entry) => {
        const server = entry as Json | undefined;
        const name = server?.name;
        const state = server?.state;
        if (typeof name !== 'string' || !isMcpConnectionState(state)) return [];
        const error =
          typeof server?.error === 'string' ? server.error : undefined;
        return [{ name, state, ...(error ? { error } : {}) }];
      })
    : [];
  return { state: params.state, servers };
}

// Records the summary a session was compacted into, without touching its turns.
// Starts a compaction on screen before the agent answers: an empty card appears
// after the current turns and fills as chunks arrive, so the reader sees the
// work rather than a disabled button.
function beginCompaction(localId: string) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.id === localId
        ? {
            ...session,
            compacting: true,
            compaction: '',
            compactionAfter: session.turns.length,
            ...(session.usage ? { usage: { ...session.usage, used: 0 } } : {}),
          }
        : session,
    ),
  }));
}

// Appends one chunk to the summary the reader is watching. Ignored once the
// final summary has landed, so a late chunk cannot corrupt it.
function appendCompactionDelta(backendId: string, delta: string) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.backendId === backendId && session.compacting
        ? { ...session, compaction: (session.compaction ?? '') + delta }
        : session,
    ),
  }));
}

function applyCompactionDelta(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  const delta = typeof params.delta === 'string' ? params.delta : '';
  if (!backendId || !delta) return;
  appendCompactionDelta(backendId, delta);
}

// Restores what the session showed before a compaction that failed.
function restoreCompaction(
  localId: string,
  previous: { compaction?: string; after?: number },
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.id === localId
        ? {
            ...session,
            compaction: previous.compaction,
            compactionAfter: previous.after,
          }
        : session,
    ),
  }));
}

// Applies a compaction a session reported. The turns before it stay on screen:
// the model stopped reading them, but the reader can still look back. The
// context reading is cleared — the newest usage report described a history that
// no longer exists, and the next step reports the reduced one.
function applyCompactionTo(
  localId: string,
  summary: string,
  afterTurns: number,
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.id === localId
        ? {
            ...session,
            compaction: summary,
            compactionAfter: afterTurns,
            compacting: false,
            ...(session.usage ? { usage: { ...session.usage, used: 0 } } : {}),
          }
        : session,
    ),
  }));
}

function applyCompacted(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  const summary = typeof params.summary === 'string' ? params.summary : '';
  if (!backendId || !summary) return;
  const afterTurns =
    typeof params.afterTurns === 'number' &&
    Number.isInteger(params.afterTurns) &&
    params.afterTurns >= 0
      ? params.afterTurns
      : 0;
  const session = useSessionStore
    .getState()
    .sessions.find((candidate) => candidate.backendId === backendId);
  if (session) applyCompactionTo(session.id, summary, afterTurns);
}

function setCompacting(localId: string, compacting: boolean) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.id === localId ? { ...session, compacting } : session,
    ),
  }));
}

function applyMcpStatus(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  const status = parseMcpStatus(params);
  if (!backendId || !status) return;
  const known = useSessionStore
    .getState()
    .sessions.some((session) => session.backendId === backendId);
  if (!known) {
    if (pendingMcpStatus.size >= MAX_PENDING_MCP_STATUS)
      pendingMcpStatus.clear();
    pendingMcpStatus.set(backendId, status);
    return;
  }
  pendingMcpStatus.delete(backendId);
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.backendId === backendId
        ? { ...session, mcpStatus: status }
        : session,
    ),
  }));
}

function parseJob(value: Json | undefined): BackgroundJob | null {
  if (!value) return null;
  const status = value.status;
  if (
    status !== 'running' &&
    status !== 'completed' &&
    status !== 'failed' &&
    status !== 'killed'
  )
    return null;
  return {
    id: String(value.id ?? ''),
    kind: String(value.kind ?? ''),
    label: String(value.label ?? ''),
    status,
    ...(typeof value.detail === 'string' ? { detail: value.detail } : {}),
  };
}

function applyJobUpdate(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  if (!backendId) return;
  const event = typeof params.event === 'string' ? params.event : '';
  const job = parseJob(params.job as Json | undefined);
  const removed = typeof params.jobId === 'string' ? params.jobId : null;

  useSessionStore.setState((s) => {
    let changed = false;
    const sessions = s.sessions.map((session) => {
      if (session.backendId !== backendId) return session;
      const jobs = session.jobs ?? [];
      if (event === 'removed') {
        if (removed === null) return session;
        const next = jobs.filter((entry) => entry.id !== removed);
        if (next.length === jobs.length) return session;
        changed = true;
        return { ...session, jobs: next };
      }
      if (!job) return session;
      const index = jobs.findIndex((entry) => entry.id === job.id);
      changed = true;
      return {
        ...session,
        jobs:
          index === -1
            ? [...jobs, job].slice(-20)
            : jobs.map((entry) => (entry.id === job.id ? job : entry)),
      };
    });
    return changed ? { sessions } : s;
  });
}

// Closes a turn the agent ended without a `session/prompt` reply.
//
// A completion turn the agent starts on its own has no request for the client to
// await, so its end arrives on the status channel. When the turn is not on
// screen yet the end is remembered instead; the update that opens it applies the
// end on the way in, which keeps the order the two channels deliver them in from
// mattering.
function applyTurnEnded(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  const turnId = typeof params.turnId === 'string' ? params.turnId : '';
  if (!backendId || !turnId) return;
  const stopReason =
    typeof params.stopReason === 'string' ? params.stopReason : 'end_turn';
  const error = typeof params.error === 'string' ? params.error : undefined;
  const end: LoadedTurnEnd = {
    turnId,
    endReason: error !== undefined ? 'error' : mapStopReason(stopReason),
    ...(error !== undefined ? { error } : {}),
  };

  const session = useSessionStore
    .getState()
    .sessions.find((s) => s.backendId === backendId);
  const turn = session?.turns.find((t) => t.backendTurnId === turnId);
  if (!session || !turn) {
    rememberLiveTurnEnd(backendId, end);
    return;
  }
  if (turn.endReason !== undefined) return;
  closeTurn(
    session.id,
    turn.id,
    end.endReason,
    end.error !== undefined ? { message: end.error } : undefined,
  );
}

function beginReopen(backendId: string) {
  replaying.add(backendId);
  useSessionStore.setState((s) => ({ reopeningCount: s.reopeningCount + 1 }));
}

function endReopen(backendId: string) {
  replaying.delete(backendId);
  // Floored, so a stray end cannot leave the prompt locked with nothing in flight.
  useSessionStore.setState((s) => ({
    reopeningCount: Math.max(0, s.reopeningCount - 1),
  }));
}

// Whether an update is the next one in its session's stream.
//
// Returns `false` for one already applied — a replay notification that straggled
// past the response — and schedules a repair for a number that skipped the ones
// before it. The update itself is still applied: leaving the transcript frozen
// until the repair lands would hide the live text that came after the gap.
//
// Until a load's reply says where its replay ended, the stream's numbers cannot
// be placed: the response's copy defines that boundary, so nothing is seeded from
// an update arriving before it.
function trackSeq(backendId: string, seq: number): boolean {
  // A session this client does not hold has nowhere to put the update, so its
  // numbers are not worth remembering: the load that brings it will reset them.
  if (
    !useSessionStore
      .getState()
      .sessions.some((session) => session.backendId === backendId)
  ) {
    return true;
  }
  const last = lastSeq.get(backendId);
  if (last === undefined) {
    if (!replaying.has(backendId)) lastSeq.set(backendId, seq);
    return true;
  }
  if (seq <= last) return false;
  lastSeq.set(backendId, seq);
  if (seq > last + 1) requestRepair(backendId);
  return true;
}

// Rebuilds one session's conversation from the log, because the stream it was
// reading lost part of it. Deferred while a turn runs, or while a load is already
// rebuilding it.
function requestRepair(backendId: string) {
  if (replaying.has(backendId)) {
    repairPending.add(backendId);
    return;
  }
  const session = useSessionStore
    .getState()
    .sessions.find((s) => s.backendId === backendId);
  if (!session) return;
  if (isBusy(session)) {
    repairPending.add(backendId);
    return;
  }
  const spent = repairCounts.get(backendId) ?? 0;
  if (spent >= MAX_REPAIRS) {
    toast.error(t('session.repairFailed'));
    return;
  }
  repairCounts.set(backendId, spent + 1);
  startLoad(session.id, true);
}

// Replaces the turns the replayed stream built with the copy the response
// carries.
//
// The stream is lossy under a burst and says nothing about what it dropped; the
// response is the same updates delivered whole. Turns the copy does not name are
// ones that happened after the log was read — a live turn still streaming — and
// they stay, after the recorded ones.
function replayTurns(backendId: string, history: Json[]) {
  if (history.length === 0) return;
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) => {
      if (session.backendId !== backendId) return session;
      let base: Session = { ...session, turns: [] };
      for (const params of history) {
        const updated = applyUpdate(base, params, true);
        if (updated) base = updated;
      }
      const recorded = new Set(
        base.turns
          .map((turn) => turn.backendTurnId)
          .filter((id): id is string => id !== undefined),
      );
      const live = session.turns.filter(
        (turn) =>
          turn.backendTurnId === undefined || !recorded.has(turn.backendTurnId),
      );
      // The copy is the session, not just its turns: a usage report it carries
      // fills in one the stream dropped, the same way its text does.
      return { ...base, turns: [...base.turns, ...live] };
    }),
  }));
}

// Starts a `session/load` for one session and folds its answer in.
//
// `repairing` separates a repair from opening a session: a fresh open starts the
// repair budget over, while a repair keeps what it has already spent.
function startLoad(localId: string, repairing: boolean) {
  const state = useSessionStore.getState();
  const session = state.sessions.find((s) => s.id === localId);
  const backendId = session?.backendId;
  if (!session || !backendId) return;
  // A load already on its way for this session would replay on top of itself.
  if (replaying.has(backendId)) return;
  // Marked before the request rather than after it answers: a second click while
  // the first load is still in flight must not ask for the same conversation
  // again, and waiting for the reply would leave that window open.
  if (!session.loaded) {
    useSessionStore.setState((s) => ({
      sessions: s.sessions.map((sess) =>
        sess.id === localId ? { ...sess, loaded: true } : sess,
      ),
    }));
  }
  if (!repairing) repairCounts.delete(backendId);
  beginReopen(backendId);
  lastSeq.delete(backendId);
  // Taken before the request: if the catalog moves while the load is in flight,
  // the session is left to be read again rather than stamped with a version its
  // reply may not reflect.
  const optionsVersion = useProviderStore.getState().catalogVersion;
  let loaded: LoadedSession | null = null;
  void loadSession(backendId, session.cwd)
    .then((result) => {
      loaded = result;
      // Stored before the copy is applied: a turn that landed in the reply as
      // ended opens closed when the copy names it.
      rememberReplayTurnEnds(backendId, result.turns);
      // Whatever the stream delivered while the load was open is applied first
      // and then replaced, so the copy is never layered on top of it.
      flushPendingReplayUpdates();
      replayTurns(backendId, result.history);
      // The reply names the summary a compaction left in place of the history
      // before it; the replayed turns include the ones that came before.
      if (result.compaction !== null) {
        applyCompactionTo(
          localId,
          result.compaction,
          result.compactionAfterTurns ?? 0,
        );
      }
      if (result.lastSeq !== null) lastSeq.set(backendId, result.lastSeq);
      // The reply says which model, thinking level, and sandbox mode the
      // conversation was left on, so the pickers are right from the moment it
      // appears.
      if (result.model) setModelOf(localId, result.model);
      setThinkingOf(localId, result.thinking);
      setSandboxModeOf(localId, result.sandboxMode);
      // The reply names selectors built from the catalog the load started
      // from, which is what the version records.
      setOptionsVersionOf(localId, optionsVersion);
    })
    .catch((err: unknown) => {
      // A session the agent will not name is one this app cannot show, and
      // showing it as an empty conversation would be a lie. It goes, and the
      // sidebar is one row shorter rather than one wrong.
      const gone = err instanceof RpcFailure && err.code === SESSION_NOT_FOUND;
      if (!gone) {
        useSessionStore.setState({ initError: String(err) });
        return;
      }
      removeSession(localId);
    })
    .finally(() => {
      // Only updates numbered after the copy are left: the ones the replay
      // straggled in with are already in it, and applying them would duplicate.
      flushPendingReplayUpdates();
      if (loaded) closeReplayedTurns(localId, loaded.turns);
      endReopen(backendId);
      // A gap seen while the load was in flight had no way to rebuild anything;
      // now that it has landed, the session is repaired if it still needs to be.
      if (loaded && repairPending.delete(backendId)) requestRepair(backendId);
      // A turn that closed while the replay was in flight had its follow-up
      // refused; it is owed one now that the conversation is back.
      flushFollowups(localId);
    });
}

// Bumped whenever this client switches a session's selectors, so a read that
// started earlier cannot land on top of the newer choice.
const optionsEpoch = new Map<string, number>();

function invalidateOptions(localId: string) {
  optionsEpoch.set(localId, (optionsEpoch.get(localId) ?? 0) + 1);
}

// Reads one session's selectors when the catalog has moved on, and folds them
// in.
//
// A session's selectors are a snapshot taken when it was created, opened, or
// switched, so a catalog change since leaves it showing choices the agent may
// no longer offer. Only the session that asks is read; the others are read when
// they come back on screen.
function refreshOptionsOf(localId: string) {
  const session = useSessionStore
    .getState()
    .sessions.find((s) => s.id === localId);
  const backendId = session?.backendId;
  const version = useProviderStore.getState().catalogVersion;
  if (!backendId || session.optionsVersion === version) return;
  const epoch = optionsEpoch.get(localId) ?? 0;
  void readSessionOptions(backendId)
    .then(({ model, thinking }) => {
      // A choice made while the read was in flight is newer than its answer.
      if ((optionsEpoch.get(localId) ?? 0) !== epoch) return;
      setModelOf(localId, model);
      setThinkingOf(localId, thinking);
      setOptionsVersionOf(localId, version);
    })
    // A failed read leaves the session showing what it had; the next turn
    // reports a session the agent no longer has.
    .catch(() => undefined);
}

// How each replayed turn ended, as the `session/load` reply reported it, under
// the backend session id and the agent's own turn ids.
//
// The reply and the replayed updates travel on different channels — the reply
// answers the request while the updates are notifications — so the reply can
// land first, and the turns it ended are then opened by updates still on their
// way. The record closes them as they open, so a replay lands the same however
// the two order themselves. Not consumed on a match: every update of a listed
// turn is history from the same replay and reads the record to stay so.
const replayTurnEnds = new Map<string, Map<string, LoadedTurnEnd>>();

function rememberReplayTurnEnds(backendId: string, turns: LoadedTurnEnd[]) {
  const ends = new Map<string, LoadedTurnEnd>();
  for (const turn of turns) ends.set(turn.turnId, turn);
  replayTurnEnds.set(backendId, ends);
}

// How the replay ended the turn this update names, when the reply listed it.
function replayEndOf(
  session: Session,
  turnId: string | null,
): LoadedTurnEnd | undefined {
  if (turnId === null || session.backendId === null) return undefined;
  return replayTurnEnds.get(session.backendId)?.get(turnId);
}

// Turn endings announced on the status channel rather than by a prompt reply.
//
// A turn the agent starts on its own — one answering a background job — has no
// `session/prompt` promise to close it on the client, so the agent announces its
// end separately. The status can arrive before the turn's first update, which
// is what makes the turn on screen in the first place, so an end with no turn to
// close is kept until that turn opens.
const liveTurnEnds = new Map<string, Map<string, LoadedTurnEnd>>();

function rememberLiveTurnEnd(backendId: string, end: LoadedTurnEnd) {
  const ends = liveTurnEnds.get(backendId) ?? new Map<string, LoadedTurnEnd>();
  ends.set(end.turnId, end);
  liveTurnEnds.set(backendId, ends);
}

// How a live turn ended, when the agent has already said so.
function liveEndOf(
  session: Session,
  turnId: string | null,
): LoadedTurnEnd | undefined {
  if (turnId === null || session.backendId === null) return undefined;
  return liveTurnEnds.get(session.backendId)?.get(turnId);
}

function forgetLiveEnd(backendId: string | null, turnId: string) {
  if (backendId === null) return;
  const ends = liveTurnEnds.get(backendId);
  if (!ends) return;
  ends.delete(turnId);
  if (ends.size === 0) liveTurnEnds.delete(backendId);
}

// A session is busy while its newest turn has not been closed. Cancellation is
// cooperative, so the turn stays open until `session/prompt` resolves — the
// stop button must stay enabled for that whole window.
export function isBusy(session: Session | undefined): boolean {
  if (!session || session.turns.length === 0) return false;
  return session.turns[session.turns.length - 1].endReason === undefined;
}

// Whether a session's directory can still be changed. Only a draft with nothing
// said in it can move: ACP fixes `cwd` when the agent creates the session, and
// a recorded turn means the agent has already been asked to work there.
export function canChooseWorkspace(session: Session | undefined): boolean {
  return !!session && !session.backendId && session.turns.length === 0;
}

// The key a session's draft is filed under: the backend id once the session
// has one, its local id until then.
function draftKeyOf(sessions: Session[], id: string): string {
  return sessions.find((s) => s.id === id)?.backendId ?? id;
}

// The stored drafts whose session the agent still lists.
function listedDrafts(sessions: Session[]): Record<string, string> {
  const live = new Set(
    sessions.map((s) => s.backendId).filter((id): id is string => id !== null),
  );
  const drafts: Record<string, string> = {};
  for (const [key, text] of Object.entries(loadDrafts())) {
    if (live.has(key)) drafts[key] = text;
  }
  return drafts;
}

function withoutDraft(
  drafts: Record<string, string>,
  key: string,
): Record<string, string> {
  if (!(key in drafts)) return drafts;
  const next = { ...drafts };
  delete next[key];
  return next;
}

// A session starts as a local draft: no backend session, and only the directory
// the user pointed it at, if any, until the first message materializes it. The
// agent derives a title from the first message and announces it over
// `session/update`.
//
// `cwd` is the directory the user chose, or empty for the workspace the agent
// gives the session. The agent's own directory is not known until the session
// exists, so a draft makes do with the choice it was handed.
function freshSession(cwd = ''): Session {
  const now = Date.now();
  return {
    id: uid('s'),
    backendId: null,
    cwd,
    loaded: true,
    title: null,
    model: null,
    thinking: null,
    optionsVersion: 0,
    sandboxMode: DEFAULT_SANDBOX_MODE,
    turns: [],
    followups: [],
    createdAt: now,
    updatedAt: now,
  };
}

// A session the agent listed, whose conversation is not on screen yet.
//
// `loaded: false` is what separates it from a session with nothing said in it: the
// two would otherwise look identical, and the sidebar would call a conversation
// that has not arrived an empty one.
function listedSession(info: ListedSession, now: number): Session {
  return {
    id: uid('s'),
    backendId: info.sessionId,
    cwd: info.cwd,
    loaded: false,
    title: info.title,
    // Known once the conversation is loaded: the model comes back with it.
    model: null,
    thinking: null,
    optionsVersion: 0,
    sandboxMode: DEFAULT_SANDBOX_MODE,
    turns: [],
    followups: [],
    createdAt: now,
    updatedAt: info.updatedAt ?? now,
  };
}

// How many turns a confirmation dialog should mention when deleting: a session
// holding a conversation is worth warning about more loudly than an empty one.
//
// A session whose conversation has not been loaded has none to count, and counts
// as none: the dialog would otherwise have to claim it is empty, which nobody
// knows until it has been opened.
export function deleteWarning(session: Session | undefined): number {
  if (!session?.loaded) return 0;
  return session.turns.length;
}

// The label shown for a session that has no title yet.
export function displayTitle(session: Session | undefined): string {
  return session?.title?.trim() || t('app.newSession');
}

// The app's one handshake and listing, shared by however many callers ask for it.
// React's strict mode mounts the effect that asks twice in development, and a
// second start would ask the agent for the same conversation all over again.
let starting: Promise<void> | null = null;

export const useSessionStore = create<SessionState>((set, get) => ({
  sessions: [],
  activeId: '',
  initError: null,
  reopeningCount: 0,
  deletingIds: [],
  unreadIds: [],
  drafts: {},
  attachments: {},

  init: () => {
    starting ??= start();
    return starting;

    async function start() {
      // The mock is opt-in. It works in the desktop shell too, so the error
      // notice can be checked in the real window instead of only in a browser.
      if (
        import.meta.env.VITE_SRUD_MOCK === '1' &&
        import.meta.env.MODE !== 'test'
      ) {
        const { mockSessions } = await import('./mockSessions');
        const { sessions, activeId } = mockSessions();
        set({ sessions, activeId, initError: null });
        return;
      }

      try {
        await initialize();
        onNotify((method, params) => {
          if (method === SRUD_SESSION_MCP_STATUS) {
            applyMcpStatus(params);
            return;
          }
          if (method === SRUD_JOB_UPDATED) {
            applyJobUpdate(params);
            return;
          }
          if (method === SRUD_TURN_ENDED) {
            applyTurnEnded(params);
            return;
          }
          if (method === SRUD_SESSION_COMPACTION_DELTA) {
            applyCompactionDelta(params);
            return;
          }
          if (method === SRUD_SESSION_COMPACTED) {
            applyCompacted(params);
            return;
          }
          if (method !== 'session/update') return;
          const target = String(params.sessionId ?? '');
          const seq = seqOf(params);
          // A numbered update is read before it is applied: one the reply's copy
          // already carries is a duplicate, and one past the last applied number
          // is either the next update or a gap that needs the session rebuilt.
          if (seq !== null && !trackSeq(target, seq)) return;
          const isTest =
            typeof process !== 'undefined' &&
            (process.env?.VITEST || process.env?.NODE_ENV === 'test');

          if (isTest) {
            // Tests expect synchronous application: fire() is called and the
            // state is checked immediately. Batching would defer the update.
            const { sessions } = get();
            let changed = false;
            const next = sessions.map((s) => {
              if (s.backendId !== target) return s;
              const updated = applyUpdate(s, params, replaying.has(target));
              if (updated) {
                changed = true;
                return updated;
              }
              return s;
            });
            if (changed) set({ sessions: next });
          } else {
            // Production: batch updates to reduce React re-renders during replay.
            pendingUpdates.push(params);
            if (!flushScheduled) {
              flushScheduled = true;
              if (typeof requestAnimationFrame !== 'undefined') {
                requestAnimationFrame(flushPendingUpdates);
              } else {
                setTimeout(flushPendingUpdates, 0);
              }
            }
          }
        });
        // The agent is asked what sessions exist before anything is shown, so a
        // restart lands on the conversation the user left off in rather than on an
        // empty app. Its list is the whole history: a session outlives the run that
        // made it, so this is where the ones from earlier runs come from. It comes
        // live sessions first and stored ones newest first, so the first is the one
        // to reopen.
        const listed = await listSessions();
        const now = Date.now();
        const sessions = listed.map((info) => listedSession(info, now));
        const drafts = listedDrafts(sessions);
        // Rewritten with the live drafts, so keys for sessions that are gone do
        // not sit in storage.
        saveDrafts(drafts);
        if (sessions.length > 0) {
          set({ sessions, drafts, initError: null });
          get().select(sessions[0].id);
          return;
        }
        // Nothing to go back to, so a draft to type into: with no session at all
        // there is nowhere to put what the user is about to say.
        const draft = freshSession();
        set({ sessions: [draft], activeId: draft.id, initError: null });
      } catch (err) {
        set({ initError: String(err) });
        // A start that failed is not remembered, so asking again is an attempt
        // rather than a replay of the refusal.
        starting = null;
      }
    }
  },

  setDraft: (id, text) => {
    const key = draftKeyOf(get().sessions, id);
    const drafts = { ...get().drafts };
    // An empty box leaves no entry behind.
    if (text) drafts[key] = text;
    else delete drafts[key];
    set({ drafts });
    saveDrafts(drafts);
  },

  setAttachments: (id, attachments) => {
    const key = draftKeyOf(get().sessions, id);
    const next = { ...get().attachments };
    // An empty box leaves no entry behind.
    if (attachments.length > 0) next[key] = attachments;
    else delete next[key];
    set({ attachments: next });
  },

  select: (id) => {
    set((s) => ({
      activeId: id,
      unreadIds: s.unreadIds.filter((x) => x !== id),
    }));
    // A session the agent listed has a conversation that is not on screen yet,
    // so it is asked for on the way to being shown. A draft has no conversation
    // behind it.
    const session = get().sessions.find((s) => s.id === id);
    if (!session?.backendId) return;
    // One already live keeps the selectors from when it loaded; a catalog
    // change since makes that read worth repeating.
    if (session.loaded) {
      refreshOptionsOf(id);
      return;
    }
    startLoad(id, false);
  },

  addSession: (cwd) => {
    // The session on screen already reads as "Start a new chat", so another
    // draft would only stack an identical empty row in the sidebar. `loaded`
    // guards the other way: a listed conversation not yet on screen has no
    // turns simply because it has not arrived, and that is not an empty chat.
    const state = get();
    const active = state.sessions.find((s) => s.id === state.activeId);
    // A new chat starts in the directory the session on screen works in, so a
    // conversation about one project does not silently drift to another. With
    // nothing on screen there is nothing to inherit, and the new chat gets the
    // default workspace like any other draft. A directory handed in from the
    // sidebar wins over both.
    const target = cwd ?? (active ? active.cwd : '');
    if (
      active &&
      active.loaded &&
      active.turns.length === 0 &&
      active.cwd === target
    )
      return;
    const draft = freshSession(target);
    set((s) => ({ sessions: [draft, ...s.sessions], activeId: draft.id }));
  },

  setWorkspace: (id, path) => {
    const session = get().sessions.find((s) => s.id === id);
    // Once the agent has created the session its directory is part of it, and a
    // turn already recorded means the agent has been asked to work there.
    if (!session || session.backendId || session.turns.length > 0) return;
    set((s) => ({
      sessions: s.sessions.map((sess) =>
        sess.id === id ? { ...sess, cwd: path } : sess,
      ),
    }));
  },

  sendTurn: (userInput, target, images) => {
    const state = get();
    const session = state.sessions.find(
      (s) => s.id === (target ?? state.activeId),
    );
    // A turn refused mid-replay would be written into a conversation that is only
    // half back, and the two would end up interleaved.
    if (!session || state.reopeningCount > 0) return;
    const attachments = images?.length ? images : undefined;
    // While a turn is running, a submitted message is queued as a follow-up
    // rather than starting a second turn. A drain that finds the turn still busy
    // simply leaves its message waiting instead of queueing it twice.
    if (isBusy(session)) {
      // A running turn takes text only, so an image is never queued behind one.
      if (!target && !attachments) get().queueFollowup(userInput);
      return;
    }
    const sessionId = session.id;
    const now = Date.now();
    const turn: Turn = {
      id: uid('t'),
      userInput,
      images: attachments ?? [],
      steps: [],
      createdAt: now,
    };

    // The draft and its images go with the turn they became. Cleared only once
    // the turn is accepted: a refused send leaves them in the box.
    const draftKey = draftKeyOf(state.sessions, sessionId);
    set((s) => {
      const attachments = { ...s.attachments };
      delete attachments[draftKey];
      return {
        sessions: s.sessions.map((sess) =>
          sess.id === sessionId
            ? { ...sess, turns: [...sess.turns, turn], updatedAt: now }
            : sess,
        ),
        drafts: withoutDraft(s.drafts, draftKey),
        attachments,
      };
    });
    saveDrafts(get().drafts);

    void (async () => {
      let backendId =
        get().sessions.find((s) => s.id === sessionId)?.backendId ?? null;
      if (!backendId) {
        try {
          // Taken before the request, so a catalog change while the session is
          // being created leaves it to be read again.
          const optionsVersion = useProviderStore.getState().catalogVersion;
          // The directory the user chose, or empty for one of the agent's own:
          // in the latter case the agent gives the session a workspace under its
          // configuration directory.
          const created = await newSession(session.cwd);
          // A draft's model and thinking choices take effect on the session it
          // becomes. A switch needs a session id, and this is the first moment
          // there is one: answering the first prompt on the defaults instead
          // would make the choices look like they had not been made.
          const draft = get().sessions.find((s) => s.id === sessionId);
          const chosenModel = draft?.model?.currentValue ?? '';
          const chosenThinking = draft?.thinking?.currentValue ?? '';
          const chosenSandbox = draft?.sandboxMode?.currentValue ?? '';
          let sandboxMode = created.sandboxMode;
          if (
            sandboxMode &&
            chosenSandbox &&
            chosenSandbox !== sandboxMode.currentValue &&
            sandboxMode.choices.some((choice) => choice.value === chosenSandbox)
          ) {
            try {
              await setSessionMode(created.sessionId, chosenSandbox);
              sandboxMode = { ...sandboxMode, currentValue: chosenSandbox };
            } catch {
              toast.error(t('session.settingFailed'));
            }
          }
          let options: SessionOptions = {
            model: created.model,
            thinking: created.thinking,
          };
          if (
            options.model &&
            chosenModel &&
            chosenModel !== options.model.currentValue &&
            offers(options.model, chosenModel)
          ) {
            try {
              options = await setSessionModel(
                created.sessionId,
                options.model.configId,
                chosenModel,
              );
            } catch {
              // The session runs on what it was created with; the picker shows
              // the agent's answer rather than the choice that did not take.
              toast.error(t('session.settingFailed'));
            }
          }
          // The model switch carries the thinking selector back too, projected
          // onto the new model; the draft's own level is applied after it, so
          // the first turn runs on both choices.
          if (
            options.thinking &&
            chosenThinking &&
            chosenThinking !== options.thinking.currentValue
          ) {
            try {
              options = await setSessionThinking(
                created.sessionId,
                options.thinking.configId,
                chosenThinking,
              );
            } catch {
              toast.error(t('session.settingFailed'));
            }
          }
          const draftTitle =
            get()
              .sessions.find((s) => s.id === sessionId)
              ?.title?.trim() || '';
          // Status that arrived while the request was in flight, before this
          // session had a backend id to match it against.
          const pendingStatus = pendingMcpStatus.get(created.sessionId);
          pendingMcpStatus.delete(created.sessionId);
          useSessionStore.setState((s) => {
            // The draft moves to the backend id. Text typed while the backend
            // session was being created is still under the local id here.
            const key = draftKeyOf(s.sessions, sessionId);
            const drafts = { ...s.drafts };
            const text = drafts[key];
            delete drafts[key];
            if (text !== undefined) drafts[created.sessionId] = text;
            const attachments = { ...s.attachments };
            const images = attachments[key];
            delete attachments[key];
            if (images !== undefined) attachments[created.sessionId] = images;
            return {
              sessions: s.sessions.map((sess) =>
                sess.id === sessionId
                  ? {
                      ...sess,
                      backendId: created.sessionId,
                      // The agent may have made the directory itself; what it
                      // settled on is what the sidebar and header report.
                      cwd: created.cwd || sess.cwd,
                      model: options.model,
                      thinking: options.thinking,
                      optionsVersion,
                      sandboxMode,
                      mcpStatus: pendingStatus ?? sess.mcpStatus,
                    }
                  : sess,
              ),
              drafts,
              attachments,
            };
          });
          saveDrafts(useSessionStore.getState().drafts);
          backendId = created.sessionId;
          if (draftTitle) {
            try {
              await setSessionTitle(backendId, draftTitle);
            } catch {
              toast.error(t('session.renameFailed'));
            }
          }
        } catch (err) {
          closeTurn(sessionId, turn.id, 'error', turnErrorOf(err));
          return;
        }
      }

      try {
        const reason = await sendPrompt(
          backendId,
          userInput,
          attachments ?? [],
        );
        closeTurn(sessionId, turn.id, mapStopReason(reason));
      } catch (err) {
        closeTurn(sessionId, turn.id, 'error', turnErrorOf(err));
      }
    })();
  },

  stopTurn: () => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!isBusy(session) || !session?.backendId) return;
    // The turn is not closed here: `session/cancel` only signals the token, and
    // the open `session/prompt` is what resolves it, as `interrupted`.
    void cancelTurn(session.backendId).catch(() => {
      // A refusal here leaves the turn running, which the stop button still
      // offers to try again, so it is reported and not carried further.
      toast.error(t('turn.stopFailed'));
    });
  },

  stopJob: (jobId) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session?.backendId) return;
    // The row shows "stopping" from the click, not from the reply: the job can
    // settle before the reply lands, and its own event is what moves it to its
    // terminal state. Only a running row is touched in either direction, so a
    // rejection that arrives after the job settled cannot disturb it.
    const markStopping = (stopping: boolean) =>
      set((s) => ({
        sessions: s.sessions.map((sess) => {
          if (sess.id !== session.id) return sess;
          const jobs = sess.jobs?.map((job) =>
            job.id === jobId && job.status === 'running'
              ? { ...job, stopping }
              : job,
          );
          return jobs ? { ...sess, jobs } : sess;
        }),
      }));
    markStopping(true);
    void requestKillJob(session.backendId, jobId).catch(() => {
      markStopping(false);
      toast.error(t('jobs.stopFailed'));
    });
  },

  queueFollowup: (text) => {
    const trimmed = text.trim();
    if (!trimmed) return;
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session) return;
    set((s) => ({
      sessions: s.sessions.map((sess) =>
        sess.id === session.id
          ? { ...sess, followups: [...(sess.followups ?? []), trimmed] }
          : sess,
      ),
    }));
    // Clear the input box once queued.
    const key = draftKeyOf(get().sessions, session.id);
    set((s) => ({ drafts: withoutDraft(s.drafts, key) }));
    saveDrafts(get().drafts);
  },

  removeFollowup: (index) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session) return;
    set((s) => ({
      sessions: s.sessions.map((sess) =>
        sess.id === session.id
          ? {
              ...sess,
              followups: (sess.followups ?? []).filter((_, i) => i !== index),
            }
          : sess,
      ),
    }));
  },

  steerFollowup: (index) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session?.backendId) return;
    const text = (session.followups ?? [])[index];
    if (!text) return;
    // The row leaves the waiting area only once the steer is accepted.
    const drop = () =>
      set((s) => ({
        sessions: s.sessions.map((sess) =>
          sess.id === session.id
            ? {
                ...sess,
                followups: (sess.followups ?? []).filter((_, i) => i !== index),
              }
            : sess,
        ),
      }));
    requestSteer(session.backendId, text)
      .then(drop)
      .catch(() => {
        // A refused steer (the turn ended or sealed in between) is retried as
        // the next turn when there is no turn left to steer into; while a turn
        // still runs the message keeps waiting instead of being lost.
        const current = get().sessions.find((s) => s.id === session.id);
        if (current && !isBusy(current)) {
          drop();
          get().sendTurn(text, session.id);
          return;
        }
        toast.error(t('session.steerFailed'));
      });
  },

  regenerateTurn: (turn) => {
    const state = get();
    const session = state.sessions.find((s) => s.id === state.activeId);
    if (!session?.backendId || state.reopeningCount > 0) return;
    // Another turn running means the one being replaced no longer ends the
    // conversation, and the agent refuses to re-answer anything but its latest.
    if (isBusy(session)) return;
    const backendId = session.backendId;
    const latest = session.turns[session.turns.length - 1];
    if (!latest || latest.id !== turn.id || latest.endReason === undefined)
      return;
    const turnId = turn.backendTurnId;
    // A turn the agent never named is one it never ran, so there is nothing on
    // its side to take back.
    if (!turnId) return;

    const sessionId = session.id;
    const now = Date.now();
    // The turn being re-answered stays where it is. Its message is what the
    // agent re-opens the turn with, and a second turn carrying the same words
    // would put them on screen twice. It gives up its name and its answer, which
    // leaves it the newest unnamed turn — where the replacement's updates land —
    // and makes it look live until the request resolves.
    set((s) => ({
      sessions: s.sessions.map((sess) => {
        if (sess.id !== sessionId) return sess;
        // Another turn may have started between the click and this write, and
        // then there is nothing left to take back.
        const last = sess.turns[sess.turns.length - 1];
        if (!last || last.id !== turn.id) return sess;
        return {
          ...sess,
          turns: sess.turns.map((tt) =>
            tt.id === turn.id
              ? { ...withoutOutput(tt), backendTurnId: undefined }
              : tt,
          ),
          updatedAt: now,
        };
      }),
    }));

    void (async () => {
      try {
        const reason = await requestRegenerate(backendId, turnId);
        // A re-answer that ran to the end closes like any other turn. One that
        // was stopped closes as interrupted, and the message stays with it.
        closeTurn(sessionId, turn.id, mapStopReason(reason));
      } catch {
        // A refusal comes before the agent records anything, so the answer it
        // was asked to replace is still the agent's latest turn. The turn on
        // screen takes back everything it gave up, and the refusal is reported
        // on its own rather than as an empty turn over an answer that never ran.
        set((s) => ({
          sessions: s.sessions.map((sess) =>
            sess.id === sessionId
              ? {
                  ...sess,
                  turns: sess.turns.map((tt) =>
                    tt.id === turn.id ? turn : tt,
                  ),
                }
              : sess,
          ),
        }));
        // A refused re-answer is an action failure, not a broken app, so it
        // belongs in a transient message rather than above the transcript.
        toast.error(t('turn.retryFailed'));
        // The turns queued behind this one wait for a turn to end in its place,
        // and a refusal ends none, so they are released here.
        queueMicrotask(() => flushFollowups(sessionId));
      }
    })();
  },

  compactSession: () => {
    const state = get();
    const session = state.sessions.find((s) => s.id === state.activeId);
    // A draft has no history, and a session still arriving is not one to
    // summarize from what is on screen.
    if (!session?.backendId || state.reopeningCount > 0) return;
    if (isBusy(session) || session.compacting) return;
    if (session.turns.length === 0 && session.compaction === undefined) return;
    const localId = session.id;
    const backendId = session.backendId;
    const previous = {
      compaction: session.compaction,
      after: session.compactionAfter,
    };
    // The card is on screen before the request leaves, empty and marked as
    // compacting, so the first chunk has somewhere to land.
    beginCompaction(localId);
    void requestCompact(backendId)
      .then(({ summary, afterTurns }) => {
        // The notification usually lands first; applying the reply too keeps a
        // dropped notification from leaving the transcript behind.
        if (summary) applyCompactionTo(localId, summary, afterTurns);
      })
      .catch(() => {
        restoreCompaction(localId, previous);
        toast.error(t('usage.compactFailed'));
      })
      .finally(() => setCompacting(localId, false));
  },

  refreshOptions: () => {
    const { activeId, sessions } = get();
    const session = sessions.find((s) => s.id === activeId);
    // A draft has no session yet, and one still arriving gets its selectors
    // with the load; anything else is on screen with a snapshot.
    if (!session?.backendId || !session.loaded) return;
    refreshOptionsOf(session.id);
  },

  setModel: (model) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session) return;
    // A draft has no agent session to switch, so the choice is recorded against
    // the draft and applied when the first prompt creates one. The selector is
    // the same catalog one the header rendered, so the trigger reads the new
    // choice straight away.
    if (!session.backendId) {
      const { providers } = useProviderStore.getState();
      const options = draftModelOptions(providers, model);
      // The catalog no longer offers that model: the draft keeps what it had.
      if (!options || options.currentValue !== model) return;
      // A draft gets the catalog's thinking options after the model switch, so a
      // level the new model does not declare falls back to its default.
      const thinking = draftThinkingOptions(
        providers,
        model,
        session.thinking?.currentValue ?? null,
      );
      set((s) => ({
        sessions: s.sessions.map((sess) =>
          sess.id === session.id ? { ...sess, model: options, thinking } : sess,
        ),
      }));
      return;
    }
    // A session with no selector — a host that configured no provider — has
    // nothing to switch between.
    if (!session.model) return;
    const localId = session.id;
    // Bumped before the request so a read already in flight is dropped rather
    // than landing on the choice being sent. The version is read here too, so a
    // catalog change during the switch leaves the reply marked older and read
    // again later.
    const optionsVersion = useProviderStore.getState().catalogVersion;
    invalidateOptions(localId);
    // The agent echoes the accepted selection back over `session/update`, but
    // the reply already carries it: the picker settles from the reply rather
    // than waiting on the broadcast echo. The id comes from the selector: ACP
    // reserves the `model` category, not the option's name.
    void setSessionModel(session.backendId, session.model.configId, model)
      .then((next) => {
        if (next.model) setModelOf(localId, next.model);
        setThinkingOf(localId, next.thinking);
        setOptionsVersionOf(localId, optionsVersion);
      })
      .catch(() => toast.error(t('session.settingFailed')));
  },

  setThinking: (level) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session) return;
    // A draft has no agent session to switch, so the level is recorded against
    // the draft and applied when the first prompt creates one.
    if (!session.backendId) {
      const { providers, defaultModel } = useProviderStore.getState();
      // A draft that has not been switched runs on the catalog's default, which
      // is the model the header offered this level for.
      const model = session.model?.currentValue ?? defaultModel ?? '';
      const options = draftThinkingOptions(providers, model, level);
      if (!options || options.currentValue !== level) return;
      set((s) => ({
        sessions: s.sessions.map((sess) =>
          sess.id === session.id ? { ...sess, thinking: options } : sess,
        ),
      }));
      return;
    }
    if (!session.thinking) return;
    const localId = session.id;
    // As with a model switch: the bump and the version are taken before the
    // request, so an older read cannot land on the new level.
    const optionsVersion = useProviderStore.getState().catalogVersion;
    invalidateOptions(localId);
    void setSessionThinking(session.backendId, session.thinking.configId, level)
      .then((next) => {
        if (next.model) setModelOf(localId, next.model);
        setThinkingOf(localId, next.thinking);
        setOptionsVersionOf(localId, optionsVersion);
      })
      .catch(() => toast.error(t('session.settingFailed')));
  },

  setSandboxMode: (mode) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session) return;
    const options = session.sandboxMode ?? DEFAULT_SANDBOX_MODE;
    if (!options.choices.some((choice) => choice.value === mode)) return;
    // A draft has no agent session to switch, so the choice is recorded against
    // the draft and applied when the first prompt creates one.
    if (!session.backendId) {
      set((s) => ({
        sessions: s.sessions.map((sess) =>
          sess.id === session.id
            ? { ...sess, sandboxMode: { ...options, currentValue: mode } }
            : sess,
        ),
      }));
      return;
    }
    const localId = session.id;
    void setSessionMode(session.backendId, mode)
      .then(() => setSandboxModeOf(localId, { ...options, currentValue: mode }))
      .catch(() => toast.error(t('session.settingFailed')));
  },

  renameSession: (id, title) => {
    const session = get().sessions.find((s) => s.id === id);
    if (!session) return;
    if (!session.backendId) {
      // A draft has no agent to echo a rename, so the title is stored locally.
      // It is pushed to the backend when the draft materializes.
      const next = title.trim() || null;
      set((s) => ({
        sessions: s.sessions.map((sess) =>
          sess.id === id ? { ...sess, title: next } : sess,
        ),
      }));
      return;
    }
    // The agent is the source of truth and echoes the accepted title back as a
    // `session_info_update`, so nothing is written locally here. A blank title
    // clears the name rather than storing an empty one.
    void setSessionTitle(session.backendId, title.trim()).catch(() =>
      toast.error(t('session.renameFailed')),
    );
  },

  forkSession: (id) => {
    const session = get().sessions.find((s) => s.id === id);
    // A draft holds nothing backend-side, so there is nothing to copy.
    if (!session?.backendId) return;
    void requestFork(session.backendId)
      .then(async (backendId) => {
        // The agent names the fork, and its name is read back from the list
        // beside the directory it shares with the source.
        const listed = await listSessions();
        const info = listed.find((s) => s.sessionId === backendId);
        const created: Session = info
          ? listedSession(info, Date.now())
          : // The list did not name it yet; its history is still worth opening.
            { ...freshSession(session.cwd), backendId, loaded: false };
        set((s) => {
          // Beside the source rather than at the top: the fork continues that
          // conversation rather than starting one of its own.
          const at = s.sessions.findIndex((sess) => sess.id === id);
          const sessions = [...s.sessions];
          sessions.splice(at < 0 ? sessions.length : at + 1, 0, created);
          return { sessions };
        });
        // Opening it replays the history the fork carries, which is the point.
        get().select(created.id);
      })
      .catch(() => toast.error(t('sidebar.forkFailed')));
  },

  deleteSession: (id) => {
    const session = get().sessions.find((s) => s.id === id);
    if (!session) return;
    // A draft holds nothing backend-side, so it goes at once.
    if (!session.backendId) {
      removeSession(id);
      toast.success(t('sidebar.deleted'));
      return;
    }
    // Flagged before the request: the row stays until the agent agrees, and
    // without a mark of its own it would look untouched while the reply is on
    // its way — which reads as nothing having happened.
    set((s) => ({ deletingIds: [...s.deletingIds, id] }));
    void requestDelete(session.backendId)
      .then(() => {
        removeSession(id);
        toast.success(t('sidebar.deleted'));
      })
      .catch(() => toast.error(t('sidebar.deleteFailed')))
      .finally(() => {
        set((s) => ({ deletingIds: s.deletingIds.filter((x) => x !== id) }));
      });
  },
}));

// Drops a session from the store once the agent has confirmed the delete (or
// immediately for a draft, which holds nothing backend-side), and picks what
// to show next.
//
// The row is removed only after the agent agrees, so a failed delete leaves the
// session visible instead of silently losing it from the UI. A turn still in
// flight keeps streaming updates into the old turn, which `applyUpdate` no
// longer matches — harmless, since the session is gone from the list.
function removeSession(id: string) {
  // Read before the row is filtered out: its conversation's bookkeeping is filed
  // under the backend id, which stops being reachable once the row is gone.
  const backendId =
    useSessionStore.getState().sessions.find((s) => s.id === id)?.backendId ??
    null;
  if (backendId) pendingMcpStatus.delete(backendId);
  // Where the view goes once the row is gone: `null` when the row that went was
  // not the one on screen, so the view stays where it is and there is nothing
  // more to ask for. An empty string means it was on screen and nothing is left.
  let movedTo: string | null = null;
  let removed = false;
  useSessionStore.setState((s) => {
    const remaining = s.sessions.filter((sess) => sess.id !== id);
    if (remaining.length === s.sessions.length) return s;
    removed = true;
    // The key is resolved before the row is filtered out: it comes from the
    // session itself, and the session is about to stop being there to ask.
    const key = draftKeyOf(s.sessions, id);
    const drafts = withoutDraft(s.drafts, key);
    const attachments = { ...s.attachments };
    delete attachments[key];
    const unreadIds = s.unreadIds.filter((x) => x !== id);
    if (s.activeId !== id)
      return { sessions: remaining, drafts, attachments, unreadIds };
    movedTo = remaining[0]?.id ?? '';
    return {
      sessions: remaining,
      activeId: movedTo,
      drafts,
      attachments,
      unreadIds,
    };
  });
  if (!removed) return;
  optionsEpoch.delete(id);
  if (backendId !== null) {
    lastSeq.delete(backendId);
    repairCounts.delete(backendId);
    repairPending.delete(backendId);
  }
  saveDrafts(useSessionStore.getState().drafts);
  if (movedTo === null) return;
  // Nothing left to fall back to, so a draft: the sidebar is never a dead end.
  if (movedTo === '') {
    useSessionStore.getState().addSession();
    return;
  }
  // The neighbour's conversation is not on screen yet, so it is asked for the way
  // a click asks. Pointing the view at it alone would show it as one that nothing
  // was ever said in.
  useSessionStore.getState().select(movedTo);
}

// Whether a selector offers a model reference.
function offers(options: ModelOptions, value: string): boolean {
  return options.groups.some((group) =>
    group.choices.some((choice) => choice.value === value),
  );
}

// Writes a session's model selector, by this client's own id.
//
// A switch can be in flight while the view moves to another session, so the row
// is matched on the id it was read with rather than on whichever is active when
// the reply lands.
function setModelOf(localId: string, model: ModelOptions | null) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, model } : sess,
    ),
  }));
}

// Writes a session's thinking selector, by this client's own id. Null when the
// selected model declares no control, which is what the agent reports after a
// switch to such a model.
function setThinkingOf(localId: string, thinking: ThinkingOptions | null) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, thinking } : sess,
    ),
  }));
}

// Records the catalog version a session's selectors were read from.
function setOptionsVersionOf(localId: string, version: number) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, optionsVersion: version } : sess,
    ),
  }));
}

// Writes a session's sandbox mode, by this client's own id.
function setSandboxModeOf(
  localId: string,
  sandboxMode: SandboxModeOptions | null,
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, sandboxMode } : sess,
    ),
  }));
}

// The failure a turn carries, with the code kept apart from the sentence.
function turnErrorOf(err: unknown): TurnError {
  if (err instanceof RpcFailure) return { code: err.code, message: err.detail };
  return { message: err instanceof Error ? err.message : String(err) };
}

function closeTurn(
  sessionId: string,
  turnId: string,
  endReason: TurnEndReason,
  error?: TurnError,
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) => {
      if (sess.id !== sessionId) return sess;
      return {
        ...sess,
        turns: sess.turns.map((tt) =>
          tt.id === turnId
            ? {
                ...tt,
                endReason,
                endedAt: Date.now(),
                ...(error ? { error } : {}),
              }
            : tt,
        ),
        updatedAt: Date.now(),
      };
    }),
    // A turn that ends while its session is off screen finished unwatched, and
    // the sidebar holds a dot for it until the session is opened. One the user
    // sat through to the end needs no mark.
    unreadIds:
      s.activeId === sessionId || s.unreadIds.includes(sessionId)
        ? s.unreadIds
        : [...s.unreadIds, sessionId],
  }));
  // The text a turn produces reaches the log only when it closes, so a repair
  // that saw a gap during this turn waited for it to end.
  const backendId =
    useSessionStore.getState().sessions.find((s) => s.id === sessionId)
      ?.backendId ?? null;
  if (backendId !== null && repairPending.delete(backendId)) {
    requestRepair(backendId);
  }
  // A finished turn releases the first waiting follow-up as its own turn; that
  // turn's close releases the next, so the queue drains in arrival order.
  queueMicrotask(() => flushFollowups(sessionId));
}

// Applies the turn ends a `session/load` response reported, matched on the
// agent's own turn ids. A turn the response leaves out is one the agent is still
// running, so it stays open. The session's `updatedAt` is left alone: this is a
// conversation from the past, and stamping it now would make a stale row read as
// "just now". A turn the replay opens after this runs is closed the same way
// as it opens — see `replayTurnEnds`.
function closeReplayedTurns(sessionId: string, turns: LoadedTurnEnd[]) {
  if (turns.length === 0) return;
  const ended = new Map(turns.map((turn) => [turn.turnId, turn]));
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) => {
      if (session.id !== sessionId) return session;
      let changed = false;
      const nextTurns = session.turns.map((turn) => {
        const end =
          turn.backendTurnId === undefined
            ? undefined
            : ended.get(turn.backendTurnId);
        if (end === undefined || turn.endReason !== undefined) return turn;
        changed = true;
        // The sentence arrives with the reason, so a reloaded failure carries
        // the same text a live one does.
        return {
          ...turn,
          endReason: end.endReason,
          endedAt: Date.now(),
          ...(end.error !== undefined ? { error: { message: end.error } } : {}),
        };
      });
      return changed ? { ...session, turns: nextTurns } : session;
    }),
  }));
}

// Hand the oldest waiting follow-up of a session to a new turn. One message per
// turn: the rest stay queued until that turn closes.
function flushFollowups(sessionId: string) {
  const state = useSessionStore.getState();
  const session = state.sessions.find((s) => s.id === sessionId);
  if (!session) return;
  const queue = session.followups ?? [];
  if (queue.length === 0) return;
  if (state.reopeningCount > 0 || isBusy(session)) return;
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === sessionId ? { ...sess, followups: queue.slice(1) } : sess,
    ),
  }));
  state.sendTurn(queue[0], sessionId);
}
