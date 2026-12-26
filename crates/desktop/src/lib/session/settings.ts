import { useProviderStore } from '../providers';
import { readSessionOptions } from '../acp';
import type {
  ApprovalOptions,
  ModelOptions,
  SandboxModeOptions,
  ThinkingOptions,
} from '../types';

import { useSessionStore } from '../sessionStore';

// Bumped whenever this client switches a session's selectors, so a read that
// started earlier cannot land on top of the newer choice.
const optionsEpoch = new Map<string, number>();

export function invalidateOptions(localId: string) {
  optionsEpoch.set(localId, (optionsEpoch.get(localId) ?? 0) + 1);
}

// Reads one session's selectors when the catalog has moved on, and folds them
// in.
//
// A session's selectors are a snapshot taken when it was created, opened, or
// switched, so a catalog change since leaves it showing choices the agent may
// no longer offer. Only the session that asks is read; the others are read when
// they come back on screen.
export function refreshOptionsOf(localId: string) {
  const session = useSessionStore
    .getState()
    .sessions.find((s) => s.id === localId);
  const backendId = session?.backendId;
  const version = useProviderStore.getState().catalogVersion;
  if (!backendId || session.optionsVersion === version) return;
  const epoch = optionsEpoch.get(localId) ?? 0;
  void readSessionOptions(backendId)
    .then(({ model, thinking, approval }) => {
      // A choice made while the read was in flight is newer than its answer.
      if ((optionsEpoch.get(localId) ?? 0) !== epoch) return;
      setModelOf(localId, model);
      setThinkingOf(localId, thinking);
      setApprovalOf(localId, approval);
      setOptionsVersionOf(localId, version);
    })
    // A failed read leaves the session showing what it had; the next turn
    // reports a session the agent no longer has.
    .catch(() => undefined);
}

// Whether a selector offers a model reference.
export function offers(options: ModelOptions, value: string): boolean {
  return options.groups.some((group) =>
    group.choices.some((choice) => choice.value === value),
  );
}

// Writes a session's model selector, by this client's own id.
//
// A switch can be in flight while the view moves to another session, so the row
// is matched on the id it was read with rather than on whichever is active when
// the reply lands.
export function setModelOf(localId: string, model: ModelOptions | null) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, model } : sess,
    ),
  }));
}

// Writes a session's thinking selector, by this client's own id. Null when the
// selected model declares no control, which is what the agent reports after a
// switch to such a model.
export function setThinkingOf(
  localId: string,
  thinking: ThinkingOptions | null,
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, thinking } : sess,
    ),
  }));
}

// Records the catalog version a session's selectors were read from.
export function setOptionsVersionOf(localId: string, version: number) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, optionsVersion: version } : sess,
    ),
  }));
}

// Writes a session's approval switch, by this client's own id.
export function setApprovalOf(
  localId: string,
  approval: ApprovalOptions | null,
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, approval } : sess,
    ),
  }));
}

// Writes a session's sandbox mode, by this client's own id.
export function setSandboxModeOf(
  localId: string,
  sandboxMode: SandboxModeOptions | null,
) {
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((sess) =>
      sess.id === localId ? { ...sess, sandboxMode } : sess,
    ),
  }));
}

export function forgetOptions(localId: string) {
  optionsEpoch.delete(localId);
}
