import {
  loadSession,
  RpcFailure,
  SESSION_NOT_FOUND,
  type LoadedSession,
  type Json,
  type LoadedTurnEnd,
} from '../acp';
import { saveDrafts } from '../drafts';
import { toErrorReport } from '../errors';
import { useProviderStore } from '../providers';
import type { ErrorReport, TurnEndReason, TurnError } from '../types';

import { useSessionStore } from '../sessionStore';
import { usePermissionStore } from '../permissionStore';
import { applyCompactionTo } from './compaction';
import { forgetPendingMcpStatus } from './events';
import { mapStopReason } from './parse';
import {
  beginReopen,
  endReopen,
  flushPendingReplayUpdates,
  forgetRepairCount,
  forgetRepairPending,
  forgetSeq,
  isReplaying,
  recordSeq,
  replayTurns,
  requestRepair,
  takeRepairPending,
} from './replay';
import { draftKeyOf, isBusy, withoutDraft } from './selectors';
import {
  forgetOptions,
  setApprovalOf,
  setModelOf,
  setOptionsVersionOf,
  setSandboxModeOf,
  setThinkingOf,
} from './settings';
import { rememberLiveTurnEnd, rememberReplayTurnEnds } from './update';

// Closes a turn the agent ended without a `session/prompt` reply.
//
// A completion turn the agent starts on its own has no request for the client to
// await, so its end arrives on the status channel. When the turn is not on
// screen yet the end is remembered instead; the update that opens it applies the
// end on the way in, which keeps the order the two channels deliver them in from
// mattering.
export function applyTurnEnded(params: Json) {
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

// Records why one conversation would not open. It stays with that conversation
// rather than on the app: the handshake went through and the rest of the list
// still opens, so a field that says the app could not start would be describing
// something that did not happen.
function setLoadError(localId: string, error: ErrorReport) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, loadError: error } : sess,
    ),
  }));
}

// Starts a `session/load` for one session and folds its answer in.
//
// `repairing` separates a repair from opening a session: a fresh open starts the
// repair budget over, while a repair keeps what it has already spent.
export function startLoad(localId: string, repairing: boolean) {
  const state = useSessionStore.getState();
  const session = state.sessions.find((s) => s.id === localId);
  const backendId = session?.backendId;
  if (!session || !backendId) return;
  // A load already on its way for this session would replay on top of itself.
  if (isReplaying(backendId)) return;
  // Marked before the request rather than after it answers: a second click while
  // the first load is still in flight must not ask for the same conversation
  // again, and waiting for the reply would leave that window open. A failure on
  // screen answers to the attempt before this one, so asking again retires it.
  if (!session.loaded || session.loadError) {
    useSessionStore.setState((s) => ({
      sessions: s.sessions.map((sess) =>
        sess.id === localId
          ? { ...sess, loaded: true, loadError: undefined }
          : sess,
      ),
    }));
  }
  if (!repairing) forgetRepairCount(backendId);
  beginReopen(backendId);
  forgetSeq(backendId);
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
      if (result.lastSeq !== null) recordSeq(backendId, result.lastSeq);
      // The reply says which model, thinking level, sandbox mode, and
      // approval choice the conversation was left on, so the pickers are
      // right from the moment it appears.
      if (result.model) setModelOf(localId, result.model);
      setThinkingOf(localId, result.thinking);
      setSandboxModeOf(localId, result.sandboxMode);
      setApprovalOf(localId, result.approval);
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
        setLoadError(localId, toErrorReport(err, 'session-load'));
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
      if (loaded && takeRepairPending(backendId)) requestRepair(backendId);
      // A turn that closed while the replay was in flight had its follow-up
      // refused; it is owed one now that the conversation is back.
      flushFollowups(localId);
    });
}

// Drops a session from the store once the agent has confirmed the delete (or
// immediately for a draft, which holds nothing backend-side), and picks what
// to show next.
//
// The row is removed only after the agent agrees, so a failed delete leaves the
// session visible instead of silently losing it from the UI. A turn still in
// flight keeps streaming updates into the old turn, which `applyUpdate` no
// longer matches — harmless, since the session is gone from the list.
export function removeSession(id: string) {
  // Read before the row is filtered out: its conversation's bookkeeping is filed
  // under the backend id, which stops being reachable once the row is gone.
  const backendId =
    useSessionStore.getState().sessions.find((s) => s.id === id)?.backendId ??
    null;
  if (backendId) forgetPendingMcpStatus(backendId);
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
  forgetOptions(id);
  if (backendId !== null) {
    forgetSeq(backendId);
    forgetRepairCount(backendId);
    forgetRepairPending(backendId);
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

// The failure a turn carries, with the code kept apart from the sentence.
export function turnErrorOf(err: unknown): TurnError {
  if (err instanceof RpcFailure) return { code: err.code, message: err.detail };
  return { message: err instanceof Error ? err.message : String(err) };
}

export function closeTurn(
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
  // A turn that has ended cannot still be waiting for an approval, so any card
  // left for it is stale.
  if (backendId !== null) usePermissionStore.getState().clearSession(backendId);
  if (backendId !== null && takeRepairPending(backendId)) {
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
// as it opens — see `rememberReplayTurnEnds`.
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
export function flushFollowups(sessionId: string) {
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
