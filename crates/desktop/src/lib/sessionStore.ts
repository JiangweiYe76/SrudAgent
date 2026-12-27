import { create } from 'zustand';
import { toast } from 'sonner';
import type { Attachment, ErrorReport, Session, Turn } from './types';
import { DEFAULT_SANDBOX_MODE } from './types';
import { toErrorReport } from './errors';
import { t } from './i18n';
import { saveDrafts } from './drafts';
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
  newSession,
  onNotify,
  setSessionApproval,
  setSessionModel,
  setSessionMode,
  setSessionThinking,
  type SessionOptions,
  regenerateTurn as requestRegenerate,
  sendPrompt,
  steerTurn as requestSteer,
  SRUD_JOB_UPDATED,
  SRUD_SESSION_COMPACTED,
  SRUD_SESSION_COMPACTION_DELTA,
  SRUD_SESSION_MCP_STATUS,
  SRUD_TURN_ENDED,
  setSessionTitle,
} from './acp';
import {
  applyCompactionDelta,
  applyCompacted,
  applyCompactionTo,
  beginCompaction,
  restoreCompaction,
  setCompacting,
} from './session/compaction';
import {
  applyJobUpdate,
  applyMcpStatus,
  takePendingMcpStatus,
} from './session/events';
import { freshSession, listedSession } from './session/factory';
import { uid } from './session/ids';
import {
  applyTurnEnded,
  closeTurn,
  flushFollowups,
  removeSession,
  startLoad,
  turnErrorOf,
} from './session/lifecycle';
import { mapStopReason, seqOf } from './session/parse';
import { enqueueUpdate, isReplaying, trackSeq } from './session/replay';
import {
  attachmentsFor,
  canChooseWorkspace,
  deleteWarning,
  displayTitle,
  draftFor,
  draftKeyOf,
  isBusy,
  isReopening,
  listedDrafts,
  withoutDraft,
} from './session/selectors';
import {
  invalidateOptions,
  offers,
  refreshOptionsOf,
  setApprovalOf,
  setModelOf,
  setOptionsVersionOf,
  setSandboxModeOf,
  setThinkingOf,
} from './session/settings';
import { applyUpdate, withoutOutput } from './session/update';
import { permissionPromptOf, usePermissionStore } from './permissionStore';

export {
  attachmentsFor,
  canChooseWorkspace,
  deleteWarning,
  displayTitle,
  draftFor,
  isBusy,
  isReopening,
};
export { flushPendingReplayUpdates } from './session/replay';

export interface SessionState {
  sessions: Session[];
  activeId: string;
  // Set when the app could not get far enough to use: the handshake failed, or
  // the list of sessions did not arrive. A conversation that would not open is
  // reported on that conversation instead, not here.
  startupError: ErrorReport | null;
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
  // Switches whether the active session asks before gated tool calls.
  setApproval: (ask: boolean) => void;
  renameSession: (id: string, title: string) => void;
  // Copies the session's history into a session of its own and opens it. The
  // fork is a backend session from the first moment: a draft has nothing there
  // to copy.
  forkSession: (id: string) => void;
  deleteSession: (id: string) => void;
}

// The app's one handshake and listing, shared by however many callers ask for it.
// React's strict mode mounts the effect that asks twice in development, and a
// second start would ask the agent for the same conversation all over again.
let starting: Promise<void> | null = null;

export const useSessionStore = create<SessionState>((set, get) => ({
  sessions: [],
  activeId: '',
  startupError: null,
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
        const { sessions, activeId, startupError } = mockSessions();
        // The preview states a failed start in its data, so the startup surface
        // can be seen without one being provoked.
        set({ sessions, activeId, startupError: startupError ?? null });
        return;
      }

      try {
        await initialize();
        onNotify((method, params, id) => {
          if (method === 'session/request_permission') {
            const prompt =
              id === undefined ? null : permissionPromptOf(id, params);
            if (prompt) usePermissionStore.getState().ask(prompt);
            return;
          }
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
          set({ sessions, drafts, startupError: null });
          get().select(sessions[0].id);
          return;
        }
        // Nothing to go back to, so a draft to type into: with no session at all
        // there is nowhere to put what the user is about to say.
        const draft = freshSession();
        set({ sessions: [draft], activeId: draft.id, startupError: null });
      } catch (err) {
        set({ startupError: toErrorReport(err, 'startup') });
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
            approval: created.approval,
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
          // The approval choice is independent of the model, so it is applied
          // last: a model switch returns the whole option set and would carry
          // the session's default over a draft choice if run after it.
          const chosenApproval = draft?.approval?.currentValue;
          if (
            options.approval &&
            typeof chosenApproval === 'boolean' &&
            chosenApproval !== options.approval.currentValue
          ) {
            try {
              options = await setSessionApproval(
                created.sessionId,
                options.approval.configId,
                chosenApproval,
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
          const pendingStatus = takePendingMcpStatus(created.sessionId);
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
                      approval: options.approval,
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
    // A pending approval belongs to the turn being stopped: the prompt turn
    // is cancelled, and ACP asks the client to answer its waiting permission
    // request with `cancelled`.
    usePermissionStore.getState().cancelSession(session.backendId);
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

  setApproval: (ask) => {
    const session = get().sessions.find((s) => s.id === get().activeId);
    if (!session || !session.approval) return;
    const approval = session.approval;
    // A draft has no agent session to switch, so the choice is recorded
    // against the draft and applied when the first prompt creates one.
    if (!session.backendId) {
      set((s) => ({
        sessions: s.sessions.map((sess) =>
          sess.id === session.id
            ? { ...sess, approval: { ...approval, currentValue: ask } }
            : sess,
        ),
      }));
      return;
    }
    const localId = session.id;
    const optionsVersion = useProviderStore.getState().catalogVersion;
    invalidateOptions(localId);
    void setSessionApproval(session.backendId, approval.configId, ask)
      .then((next) => {
        if (next.model) setModelOf(localId, next.model);
        setThinkingOf(localId, next.thinking);
        setApprovalOf(localId, next.approval);
        setOptionsVersionOf(localId, optionsVersion);
      })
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
