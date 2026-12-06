import { create } from 'zustand';
import { toast } from 'sonner';
import type {
  Attachment,
  BackgroundJob,
  McpStatus,
  ModelOptions,
  SandboxModeOptions,
  Session,
  ThinkingOptions,
  Turn,
  TurnEndReason,
  TurnError,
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
import { uid } from './session/ids';
import { mapStopReason, seqOf } from './session/parse';
import {
  applyUpdate,
  rememberLiveTurnEnd,
  rememberReplayTurnEnds,
  withoutOutput,
} from './session/update';
import {
  beginReopen,
  endReopen,
  enqueueUpdate,
  flushPendingReplayUpdates,
  forgetRepairCount,
  forgetRepairPending,
  forgetSeq,
  isReplaying,
  recordSeq,
  replayTurns,
  requestRepair,
  takeRepairPending,
  trackSeq,
} from './session/replay';

export { flushPendingReplayUpdates };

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
  // again, and waiting for the reply would leave that window open.
  if (!session.loaded) {
    useSessionStore.setState((s) => ({
      sessions: s.sessions.map((sess) =>
        sess.id === localId ? { ...sess, loaded: true } : sess,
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
      if (loaded && takeRepairPending(backendId)) requestRepair(backendId);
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
              const updated = applyUpdate(s, params, isReplaying(target));
              if (updated) {
                changed = true;
                return updated;
              }
              return s;
            });
            if (changed) set({ sessions: next });
          } else {
            // Production: batch updates to reduce React re-renders during replay.
            enqueueUpdate(params);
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
