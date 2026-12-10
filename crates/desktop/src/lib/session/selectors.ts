import type { Attachment, Session } from '../types';
import { t } from '../i18n';
import { loadDrafts } from '../drafts';

import type { SessionState } from '../sessionStore';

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
export function draftKeyOf(sessions: Session[], id: string): string {
  return sessions.find((s) => s.id === id)?.backendId ?? id;
}

// The stored drafts whose session the agent still lists.
export function listedDrafts(sessions: Session[]): Record<string, string> {
  const live = new Set(
    sessions.map((s) => s.backendId).filter((id): id is string => id !== null),
  );
  const drafts: Record<string, string> = {};
  for (const [key, text] of Object.entries(loadDrafts())) {
    if (live.has(key)) drafts[key] = text;
  }
  return drafts;
}

export function withoutDraft(
  drafts: Record<string, string>,
  key: string,
): Record<string, string> {
  if (!(key in drafts)) return drafts;
  const next = { ...drafts };
  delete next[key];
  return next;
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
