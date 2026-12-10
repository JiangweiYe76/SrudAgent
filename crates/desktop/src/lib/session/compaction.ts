import type { Json } from '../acp';

import { useSessionStore } from '../sessionStore';

// Records the summary a session was compacted into, without touching its turns.
// Starts a compaction on screen before the agent answers: an empty card appears
// after the current turns and fills as chunks arrive, so the reader sees the
// work rather than a disabled button.
export function beginCompaction(localId: string) {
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

export function applyCompactionDelta(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  const delta = typeof params.delta === 'string' ? params.delta : '';
  if (!backendId || !delta) return;
  appendCompactionDelta(backendId, delta);
}

// Restores what the session showed before a compaction that failed.
export function restoreCompaction(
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
export function applyCompactionTo(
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

export function applyCompacted(params: Json) {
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

export function setCompacting(localId: string, compacting: boolean) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.id === localId ? { ...session, compacting } : session,
    ),
  }));
}
