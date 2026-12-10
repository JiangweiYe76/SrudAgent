import { toast } from 'sonner';
import type { Session } from '../types';
import type { Json } from '../acp';
import { t } from '../i18n';
import { isBusy, useSessionStore } from '../sessionStore';
import { startLoad } from './lifecycle';
import { applyUpdate } from './update';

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

// Queues one update for the next animation frame instead of applying it now, so
// a burst of notifications costs a single state write.
export function enqueueUpdate(params: Json) {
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

export function isReplaying(backendId: string): boolean {
  return replaying.has(backendId);
}

export function forgetSeq(backendId: string) {
  lastSeq.delete(backendId);
}

export function recordSeq(backendId: string, seq: number) {
  lastSeq.set(backendId, seq);
}

export function forgetRepairCount(backendId: string) {
  repairCounts.delete(backendId);
}

export function forgetRepairPending(backendId: string) {
  repairPending.delete(backendId);
}

// Whether a gap was waiting on this session; clears it when so.
export function takeRepairPending(backendId: string): boolean {
  return repairPending.delete(backendId);
}

export function beginReopen(backendId: string) {
  replaying.add(backendId);
  useSessionStore.setState((s) => ({ reopeningCount: s.reopeningCount + 1 }));
}

export function endReopen(backendId: string) {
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
export function trackSeq(backendId: string, seq: number): boolean {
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
export function requestRepair(backendId: string) {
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
export function replayTurns(backendId: string, history: Json[]) {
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
