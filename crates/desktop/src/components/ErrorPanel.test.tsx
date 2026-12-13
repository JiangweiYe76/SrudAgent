// @vitest-environment jsdom
//
// The pane a failure takes over: one frame, every cause as a row in it, and no
// way to close the frame — there is nothing underneath it to get back to.
import { describe, it, expect, beforeAll, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { ErrorPanel, type ErrorRow } from './ErrorPanel';
import type { ErrorReport } from '@/lib/types';

let container: HTMLDivElement;
let root: Root;

function render(node: React.ReactElement): HTMLElement {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
  act(() => {
    root.render(node);
  });
  return container;
}

beforeAll(() => {
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});

afterEach(() => {
  act(() => root?.unmount());
  container?.remove();
});

const buttons = (shown: HTMLElement) =>
  [...shown.querySelectorAll('button')] as HTMLButtonElement[];

const START_FAILED: ErrorReport = {
  source: 'startup',
  message: 'failed to start the agent: spawn srud-agent ENOENT',
  retryable: false,
};

const LOG_UNREADABLE: ErrorReport = {
  source: 'session-load',
  message: 'failed to read the session log at sessions/x.jsonl',
  retryable: false,
};

const row = (key: string, report: ErrorReport, title: string): ErrorRow => ({
  key,
  report,
  title,
  actions: [],
});

describe('the pane a failure takes over', () => {
  it('states every cause in one frame, in order', () => {
    const shown = render(
      <ErrorPanel
        rows={[
          row('startup', START_FAILED, 'The agent could not be found'),
          row('load:s1', LOG_UNREADABLE, 'Could not open this conversation'),
        ]}
      />,
    );

    const alerts = [...shown.querySelectorAll('[role="alert"]')];
    expect(alerts).toHaveLength(2);
    // One frame: both rows are children of the same bordered box, so the pane
    // reads as one statement rather than two unrelated warnings.
    expect(alerts[0].parentElement).toBe(alerts[1].parentElement);
    expect(alerts[0].parentElement?.className).toContain('border');
    expect(shown.textContent).toContain('spawn srud-agent ENOENT');
    expect(shown.textContent).toContain('sessions/x.jsonl');
  });

  it('offers nothing that closes the frame', () => {
    // A start that never happened leaves the app with nothing under the pane,
    // so dismissing the statement would only make the emptiness unexplained.
    const shown = render(
      <ErrorPanel
        rows={[row('startup', START_FAILED, 'The agent could not be found')]}
      />,
    );

    expect(buttons(shown).map((button) => button.textContent)).toEqual([
      'Details',
    ]);
  });

  it('keeps each row its own actions and details', () => {
    let retried = 0;
    const shown = render(
      <ErrorPanel
        rows={[
          {
            ...row('startup', START_FAILED, 'The agent could not be found'),
            actions: [{ label: 'Retry', onSelect: () => retried++ }],
          },
          row('load:s1', LOG_UNREADABLE, 'Could not open this conversation'),
        ]}
      />,
    );

    const alerts = [...shown.querySelectorAll('[role="alert"]')];
    expect(buttons(alerts[0] as HTMLElement).map((b) => b.textContent)).toEqual(
      ['Retry', 'Details'],
    );
    expect(buttons(alerts[1] as HTMLElement).map((b) => b.textContent)).toEqual(
      ['Details'],
    );

    act(() => buttons(alerts[0] as HTMLElement)[0].click());
    expect(retried).toBe(1);
  });

  it('renders nothing at all when nothing is standing', () => {
    const shown = render(<ErrorPanel rows={[]} />);

    expect(shown.querySelector('[role="alert"]')).toBeNull();
  });
});
