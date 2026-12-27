// @vitest-environment jsdom
import {
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';

const rpcRespond = vi.hoisted(() => vi.fn(async () => {}));
vi.mock('@/lib/acp', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/acp')>()),
  rpcRespond,
}));

import { PermissionDialog } from './PermissionDialog';
import { usePermissionStore } from '@/lib/permissionStore';
import { useSessionStore } from '@/lib/sessionStore';
import { freshSession } from '@/lib/session/factory';

let container: HTMLDivElement;
let root: Root;

beforeAll(() => {
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});

/** Makes `backendId` the session on screen. */
function showSession(backendId: string): void {
  const session = { ...freshSession(), backendId };
  useSessionStore.setState({ activeId: session.id, sessions: [session] });
}

beforeEach(() => {
  rpcRespond.mockClear();
  usePermissionStore.setState({ prompts: [] });
  showSession('s1');
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  document.body.innerHTML = '';
});

function ask(id = 5): void {
  usePermissionStore.setState({
    prompts: [
      {
        id,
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
          {
            optionId: 'reject_always',
            name: 'Always reject cargo test in this session',
            kind: 'reject_always',
          },
        ],
      },
    ],
  });
}

function button(label: string): HTMLButtonElement {
  const found = [...document.querySelectorAll('button')].find(
    (element) => element.textContent === label,
  );
  if (!found) throw new Error(`no button labelled ${label}`);
  return found as HTMLButtonElement;
}

function card(): Element | null {
  return container.querySelector('section[aria-label="Allow this tool call?"]');
}

describe('PermissionDialog', () => {
  it('shows nothing while no request is waiting', () => {
    act(() => {
      root.render(<PermissionDialog />);
    });
    expect(card()).toBeNull();
  });

  it('renders an inline card in place rather than a full-screen dialog', () => {
    ask();
    act(() => {
      root.render(<PermissionDialog />);
    });
    expect(card()).not.toBeNull();
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(document.body.textContent).toContain('Run cargo test');
    expect(document.body.textContent).toContain('"command": "cargo test"');
  });

  it('shows only the request of the session on screen', () => {
    ask();
    act(() => {
      root.render(<PermissionDialog />);
    });
    expect(card()).not.toBeNull();

    // Switching away hides the card; the request stays queued for its session.
    act(() => {
      showSession('s2');
    });
    expect(card()).toBeNull();
    expect(usePermissionStore.getState().prompts.map((p) => p.id)).toEqual([5]);

    act(() => {
      showSession('s1');
    });
    expect(card()).not.toBeNull();
  });

  it('sends the chosen option and leaves the card out of the layout', async () => {
    ask();
    act(() => {
      root.render(<PermissionDialog />);
    });
    expect(button('Allow once')).toBeTruthy();
    expect(button('Always allow cargo test in this session')).toBeTruthy();
    expect(button('Reject')).toBeTruthy();
    expect(button('Always reject cargo test in this session')).toBeTruthy();

    await act(async () => {
      button('Always allow cargo test in this session').click();
    });

    expect(rpcRespond).toHaveBeenCalledWith(5, {
      outcome: { outcome: 'selected', optionId: 'allow_always' },
    });
    expect(card()).toBeNull();
  });
});
