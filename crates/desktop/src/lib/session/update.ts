import { parseSessionOptions } from '../acp';
import type { Json, LoadedTurnEnd } from '../acp';
import type { Session, Step, Turn, UsageState } from '../types';
import { uid } from './ids';
import {
  contextKindOf,
  diffsOf,
  discardedTurn,
  imageOf,
  imagesOf,
  isPending,
  resultOf,
  srudMeta,
  stepIndexOf,
  textOf,
  toolCallFields,
  turnIdOf,
} from './parse';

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
export function withoutOutput(turn: Turn): Turn {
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
export function applyUpdate(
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
    const { model, thinking, approval } = parseSessionOptions(
      update.configOptions,
    );
    // An agent may offer any subset, so every option this client renders has
    // to be absent before the update is nothing to apply.
    if (!model && !thinking && !approval) return null;
    return {
      ...session,
      model,
      thinking,
      approval,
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
      const fields = toolCallFields(update, id);
      // A call that is already on screen is being described further, not added:
      // the agent announces a tool before the model has written its arguments.
      // Replacing the object rather than assigning into it is what lets the
      // memoized card see that its call changed.
      let described = false;
      for (const step of steps) {
        const index = step.toolCalls.findIndex((c) => c.id === id);
        if (index >= 0) {
          step.toolCalls[index] = { ...step.toolCalls[index], ...fields };
          described = true;
          break;
        }
      }
      if (!described) {
        if (stepIndex !== null) {
          stepFor(steps, stepIndex).toolCalls.push(fields);
        } else if (last) {
          // The call belongs to the current step — one sampling streams its text
          // then issues its calls. Only a fresh turn (no step yet) opens a new one.
          last.toolCalls.push(fields);
        } else {
          steps.push({ id: uid('st'), assistantText: '', toolCalls: [fields] });
        }
      }
    } else if (kind === 'tool_call_update') {
      const callId = String(update.toolCallId ?? '');
      let matched = false;
      for (const step of steps) {
        const index = step.toolCalls.findIndex((c) => c.id === callId);
        if (index < 0) continue;
        // Copied before it is changed: the card is memoized on the call object,
        // so an update that mutated it in place would never be drawn.
        const tc = { ...step.toolCalls[index] };
        // An update that arrives at all means the agent has moved past naming
        // the call, whether or not it says where it moved to.
        if (!isPending(update)) tc.pending = false;
        if (update.rawInput !== undefined)
          tc.args = JSON.stringify(update.rawInput);
        if (typeof update.title === 'string') tc.title = update.title;
        const diffs = diffsOf(update);
        if (diffs) tc.diffs = diffs;
        const images = imagesOf(update);
        if (images) tc.images = images;
        tc.result = resultOf(update);
        // The backend states whether the tool failed rather than leaving it to
        // be read off the text, which the UI needs before it can render
        // anything.
        const raw = update.rawOutput as Json | undefined;
        tc.isError =
          raw !== null && typeof raw === 'object' && 'is_error' in raw
            ? Boolean((raw as Json).is_error)
            : undefined;
        step.toolCalls[index] = tc;
        matched = true;
        break;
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

export function rememberReplayTurnEnds(
  backendId: string,
  turns: LoadedTurnEnd[],
) {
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

export function rememberLiveTurnEnd(backendId: string, end: LoadedTurnEnd) {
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
