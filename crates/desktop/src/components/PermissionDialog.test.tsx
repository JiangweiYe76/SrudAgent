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
vi.mock('@/lib/acp', () => ({ rpcRespond }));

import { PermissionDialog } from './PermissionDialog';
import { usePermissionStore } from '@/lib/permissionStore';

let container: HTMLDivElement;
let root: Root;

beforeAll(() => {
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  rpcRespond.mockClear();
  usePermissionStore.setState({ prompts: [] });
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

describe('PermissionDialog', () => {
  it('shows nothing while no request is waiting', () => {
    act(() => {
      root.render(<PermissionDialog />);
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it('shows the call and its input, and sends the chosen option', async () => {
    ask();
    act(() => {
      root.render(<PermissionDialog />);
    });
    expect(document.body.textContent).toContain('Allow this tool call?');
    expect(document.body.textContent).toContain('Run cargo test');
    expect(document.body.textContent).toContain('"command": "cargo test"');
    expect(button('Allow once')).toBeTruthy();
    expect(button('Always allow')).toBeTruthy();
    expect(button('Reject')).toBeTruthy();
    expect(button('Always reject')).toBeTruthy();

    await act(async () => {
      button('Always allow').click();
    });

    expect(rpcRespond).toHaveBeenCalledWith(5, {
      outcome: { outcome: 'selected', optionId: 'allow_always' },
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it('treats closing the dialog as a rejection', async () => {
    ask();
    act(() => {
      root.render(<PermissionDialog />);
    });
    const close = document.querySelector<HTMLButtonElement>(
      '[role="dialog"] button[aria-label="Close"]',
    );
    expect(close).not.toBeNull();
    await act(async () => {
      close!.click();
    });
    expect(rpcRespond).toHaveBeenCalledWith(5, {
      outcome: { outcome: 'selected', optionId: 'reject_once' },
    });
  });
});
