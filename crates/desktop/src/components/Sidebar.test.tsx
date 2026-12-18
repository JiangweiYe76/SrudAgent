// @vitest-environment jsdom
//
// Only the deleting row is at stake here: while a delete is in flight the row
// must visibly be on its way out — dimmed, with the actions it could otherwise
// re-fire swapped for a spinner — and the other rows must render exactly as
// they do without one. The activity dots ride along, since they share the row's
// status slot.
import { describe, it, expect, beforeAll, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act, useState } from 'react';
import { Sidebar } from './Sidebar';
import type { Session } from '@/lib/types';

let container: HTMLDivElement;
let root: Root;

function mount(): void {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
}

function session(id: string): Session {
  const now = Date.now();
  return {
    id,
    backendId: null,
    cwd: '',
    loaded: true,
    title: null,
    model: null,
    optionsVersion: 0,
    turns: [],
    createdAt: now,
    updatedAt: now,
  };
}

function render(
  sessions: Session[],
  deletingIds: string[] = [],
  unreadIds: string[] = [],
  onFork: (id: string) => void = () => {},
  onNewInWorkspace: (cwd: string) => void = () => {},
): void {
  act(() => {
    // The panel is opened from the composer as well, so the shell owns whether
    // it is open; this stands in for that owner.
    const Controlled = () => {
      const [mcpOpen, setMcpOpen] = useState(false);
      return (
        <Sidebar
          sessions={sessions}
          activeId={sessions[0]?.id ?? ''}
          deletingIds={deletingIds}
          unreadIds={unreadIds}
          onSelect={() => {}}
          onNew={() => {}}
          onNewInWorkspace={onNewInWorkspace}
          onRename={() => {}}
          onFork={onFork}
          onDelete={() => {}}
          mcpOpen={mcpOpen}
          onMcpOpenChange={setMcpOpen}
        />
      );
    };
    root.render(<Controlled />);
  });
}

/** The session rows, in order. */
function rows(): HTMLButtonElement[] {
  return Array.from(
    container.querySelectorAll<HTMLButtonElement>(
      'nav > div > div > div > button',
    ),
  );
}

beforeAll(() => {
  (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

describe('Sidebar skills entry', () => {
  it('shows a Skills entry above the session list', () => {
    mount();
    render([session('s1')]);
    const skills = Array.from(
      container.querySelectorAll<HTMLButtonElement>('button'),
    ).find((button) => button.textContent === 'Skills');

    expect(skills).toBeDefined();
    expect(skills?.getAttribute('aria-haspopup')).toBe('dialog');
  });
});

describe('Sidebar deleting rows', () => {
  it('marks the row a delete is in flight for', () => {
    mount();
    render([session('s1'), session('s2')], ['s1']);
    const [deleting, untouched] = rows();

    expect(deleting.getAttribute('aria-disabled')).toBe('true');
    expect(deleting.className).toContain('opacity-60');
    expect(deleting.querySelector('[role="status"]')).not.toBeNull();
    expect(deleting.querySelector('[title="Deleting…"]')).not.toBeNull();
    expect(deleting.querySelector('[aria-label="Session actions"]')).toBeNull();

    // The neighbour keeps its actions and stays selectable.
    expect(untouched.getAttribute('aria-disabled')).toBeNull();
    expect(untouched.className).not.toContain('opacity-60');
    expect(untouched.querySelector('[role="status"]')).toBeNull();
    expect(
      untouched.querySelector('[aria-label="Session actions"]'),
    ).not.toBeNull();
  });

  it('renders every row with its actions when no delete is in flight', () => {
    mount();
    render([session('s1'), session('s2')]);
    for (const row of rows()) {
      expect(row.getAttribute('aria-disabled')).toBeNull();
      expect(row.querySelector('[role="status"]')).toBeNull();
      expect(
        row.querySelector('[aria-label="Session actions"]'),
      ).not.toBeNull();
    }
  });

  it('marks a streaming row with a pulsing dot and an unread row with a plain one', () => {
    // An open last turn is all "streaming" means to the sidebar.
    const busy = session('s1');
    busy.turns = [
      { id: 't1', userInput: 'hi', steps: [], createdAt: Date.now() },
    ];
    mount();
    render([busy, session('s2')], [], ['s2']);
    const [streaming, unread] = rows();

    expect(streaming.querySelector('[title="Still replying…"]')).not.toBeNull();
    expect(unread.querySelector('[title="Unread reply"]')).not.toBeNull();
    // Streaming outranks unread, so one row never carries both.
    expect(streaming.querySelector('[title="Unread reply"]')).toBeNull();
    expect(unread.querySelector('[title="Still replying…"]')).toBeNull();
  });
});

describe('Sidebar fork action', () => {
  // Opens the row's actions menu the way a keyboard does it: the trigger is a
  // menu button, and jsdom has no pointer pipeline for the mouse path.
  function openActions(row: Element): void {
    const trigger = row.querySelector('[aria-label="Session actions"]');
    act(() => {
      (trigger as HTMLElement).focus();
      trigger!.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }),
      );
    });
  }

  function menuItem(text: string): Element | null {
    return (
      Array.from(document.body.querySelectorAll('[role="menuitem"]')).find(
        (item) => item.textContent?.includes(text),
      ) ?? null
    );
  }

  it('offers fork for a session the agent holds and reports its id', () => {
    mount();
    const source = { ...session('s1'), backendId: 'S1' };
    let forked: string | null = null;
    render([source], [], [], (id) => {
      forked = id;
    });

    openActions(rows()[0]);
    const item = menuItem('Fork session');
    expect(item).not.toBeNull();
    act(() => (item as HTMLElement).click());
    expect(forked).toBe('s1');
  });

  it('offers no fork for a draft, which holds nothing to copy', () => {
    mount();
    render([session('s1')]);
    openActions(rows()[0]);
    expect(menuItem('Fork session')).toBeNull();
    // Rename and delete are still there; only fork is held back.
    expect(menuItem('Rename session')).not.toBeNull();
    expect(menuItem('Delete session')).not.toBeNull();
  });
});

describe('Sidebar workspaces', () => {
  it('groups sessions under the directory they work in', () => {
    mount();
    render([
      { ...session('s1'), cwd: '/work/alpha' },
      session('s2'),
      { ...session('s3'), cwd: '/work/alpha' },
    ]);

    const headings = Array.from(
      container.querySelectorAll('nav > div > div:first-child'),
    ).map((element) => element.textContent);
    expect(headings).toEqual(['Default workspace', 'alpha']);

    // Both sessions that work in the directory share its group.
    expect(
      container.querySelectorAll('nav > div:nth-child(2) > div > div > button'),
    ).toHaveLength(2);
  });

  it('gathers every workspace the agent made under one default group', () => {
    mount();
    render([
      {
        ...session('s1'),
        cwd: '/home/me/.srudagent/workspaces/ws-1',
      },
      {
        ...session('s2'),
        cwd: '/home/me/.srudagent/workspaces/ws-2',
      },
    ]);

    const headings = Array.from(
      container.querySelectorAll('nav > div > div:first-child'),
    ).map((element) => element.textContent);
    expect(headings).toEqual(['Default workspace']);
    expect(rows()).toHaveLength(2);
  });

  it('orders groups by name so a new session cannot move one', () => {
    mount();
    const base = Date.UTC(2026, 0, 1);
    const alpha = { ...session('a1'), cwd: '/work/alpha', createdAt: base };
    const beta = {
      ...session('b1'),
      cwd: '/work/beta',
      createdAt: base + 1000,
    };
    // A fresh draft sits first in the store, as it would after a click.
    const fresh = {
      ...session('a2'),
      cwd: '/work/alpha',
      createdAt: base + 2000,
    };
    render([fresh, beta, alpha]);

    const headings = Array.from(
      container.querySelectorAll('nav > div > div:first-child'),
    ).map((element) => element.textContent);
    expect(headings).toEqual(['alpha', 'beta']);
  });

  it('starts a session in the group directory from its hover action', () => {
    mount();
    let picked: string | null = null;
    render(
      [{ ...session('s1'), cwd: '/work/alpha' }],
      [],
      [],
      () => {},
      (cwd) => {
        picked = cwd;
      },
    );

    const add = container.querySelector<HTMLButtonElement>(
      '[aria-label="New session here"]',
    );
    expect(add).not.toBeNull();
    act(() => add!.click());
    expect(picked).toBe('/work/alpha');
  });

  it('folds a workspace shut and opens it again', () => {
    mount();
    render([
      { ...session('s1'), cwd: '/work/alpha' },
      { ...session('s2'), cwd: '/work/alpha' },
    ]);
    expect(rows()).toHaveLength(2);

    const fold = container.querySelector<HTMLButtonElement>(
      '[title="Collapse workspace"]',
    );
    expect(fold).not.toBeNull();
    expect(fold!.getAttribute('aria-expanded')).toBe('true');
    expect(container.querySelector('nav [inert]')).toBeNull();

    act(() => fold!.click());
    expect(fold!.getAttribute('aria-expanded')).toBe('false');
    // Rows stay mounted for the height animation but leave the tab order.
    const content = container.querySelector('nav [inert]');
    expect(content).not.toBeNull();
    expect(content!.getAttribute('aria-hidden')).toBe('true');

    act(() => fold!.click());
    expect(fold!.getAttribute('aria-expanded')).toBe('true');
    expect(container.querySelector('nav [inert]')).toBeNull();
  });
});

describe('the strip above the conversations', () => {
  it('opens the MCP servers dialog from its row', () => {
    mount();
    render([session('s1')]);

    const entry = Array.from(
      container.querySelectorAll<HTMLButtonElement>('button'),
    ).find((b) => b.textContent?.trim() === 'MCP servers');
    expect(entry).not.toBeUndefined();

    act(() => entry!.click());

    // The dialog is its own layer on the page, and the panel inside it is the
    // surface that configures a server.
    expect(document.body.textContent).toContain('Add server');
  });
});

describe('Sidebar failed sessions', () => {
  it('marks the row whose conversation did not open, and only that row', () => {
    mount();
    render([
      {
        ...session('s1'),
        loadError: {
          source: 'session-load',
          message: 'cannot load the session: no session record',
        },
      },
      session('s2'),
    ]);
    const [failed, healthy] = rows();

    expect(
      failed.querySelector('[aria-label="Could not open this conversation"]'),
    ).not.toBeNull();
    expect(
      healthy.querySelector('[aria-label="Could not open this conversation"]'),
    ).toBeNull();
  });
});
