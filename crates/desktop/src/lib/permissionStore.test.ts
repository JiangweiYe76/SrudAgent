// @vitest-environment node
import { beforeEach, describe, expect, it, vi } from 'vitest';

const rpcRespond = vi.hoisted(() => vi.fn(async () => {}));

vi.mock('./acp', () => ({ rpcRespond }));

import {
  permissionPromptOf,
  usePermissionStore,
  type PermissionPrompt,
} from './permissionStore';

/** The params a `session/request_permission` request carries. */
function params() {
  return {
    sessionId: 's1',
    toolCall: {
      toolCallId: 'c1',
      name: 'shell',
      title: 'Run cargo test',
      rawInput: { command: 'cargo test' },
    },
    options: [
      { optionId: 'allow_once', name: 'Allow once', kind: 'allow_once' },
      {
        optionId: 'allow_always',
        name: 'Always allow cargo test in this session',
        kind: 'allow_always',
      },
      { optionId: 'reject_once', name: 'Reject', kind: 'reject_once' },
    ],
  };
}

function prompt(id: number, sessionId = 's1'): PermissionPrompt {
  const parsed = permissionPromptOf(id, { ...params(), sessionId });
  if (!parsed) throw new Error('the fixture must parse');
  return parsed;
}

beforeEach(() => {
  rpcRespond.mockClear();
  usePermissionStore.setState({ prompts: [] });
});

describe('permissionPromptOf', () => {
  it('reads the session, tool call and options of a request', () => {
    expect(permissionPromptOf(3, params())).toEqual({
      id: 3,
      sessionId: 's1',
      toolCall: {
        toolCallId: 'c1',
        name: 'shell',
        title: 'Run cargo test',
        rawInput: { command: 'cargo test' },
      },
      options: params().options,
    });
  });

  it('ignores a request without options or without a session', () => {
    expect(permissionPromptOf(3, { ...params(), options: [] })).toBeNull();
    expect(
      permissionPromptOf(3, { ...params(), sessionId: undefined }),
    ).toBeNull();
  });
});

describe('usePermissionStore', () => {
  it('answers the first prompt with the chosen option and shows the next', () => {
    const store = usePermissionStore.getState();
    store.ask(prompt(1));
    store.ask(prompt(2, 's2'));

    usePermissionStore.getState().answer('allow_once');

    expect(rpcRespond).toHaveBeenCalledWith(1, {
      outcome: { outcome: 'selected', optionId: 'allow_once' },
    });
    expect(usePermissionStore.getState().prompts.map((p) => p.id)).toEqual([2]);
  });

  it('sends a cancelled outcome when told to cancel', () => {
    usePermissionStore.getState().ask(prompt(4));
    usePermissionStore.getState().answer(null);
    expect(rpcRespond).toHaveBeenCalledWith(4, {
      outcome: { outcome: 'cancelled' },
    });
    expect(usePermissionStore.getState().prompts).toEqual([]);
  });

  it('cancels only the stopped session’s prompts', () => {
    const store = usePermissionStore.getState();
    store.ask(prompt(1, 's1'));
    store.ask(prompt(2, 's2'));

    usePermissionStore.getState().cancelSession('s1');

    expect(rpcRespond).toHaveBeenCalledTimes(1);
    expect(rpcRespond).toHaveBeenCalledWith(1, {
      outcome: { outcome: 'cancelled' },
    });
    expect(usePermissionStore.getState().prompts.map((p) => p.id)).toEqual([2]);
  });
});
