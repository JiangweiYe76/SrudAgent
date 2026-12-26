import type { ListedSession } from '../acp';
import { DEFAULT_APPROVAL, DEFAULT_SANDBOX_MODE, type Session } from '../types';

import { uid } from './ids';

// A session starts as a local draft: no backend session, and only the directory
// the user pointed it at, if any, until the first message materializes it. The
// agent derives a title from the first message and announces it over
// `session/update`.
//
// `cwd` is the directory the user chose, or empty for the workspace the agent
// gives the session. The agent's own directory is not known until the session
// exists, so a draft makes do with the choice it was handed.
export function freshSession(cwd = ''): Session {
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
    approval: DEFAULT_APPROVAL,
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
export function listedSession(info: ListedSession, now: number): Session {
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
    approval: DEFAULT_APPROVAL,
    turns: [],
    followups: [],
    createdAt: now,
    updatedAt: info.updatedAt ?? now,
  };
}
