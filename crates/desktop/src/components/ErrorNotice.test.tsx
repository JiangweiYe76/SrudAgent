// @vitest-environment jsdom
//
// The one way a failure is drawn: the words it is handed, the controls it is
// handed, and the raw pair kept behind Details.
import { describe, it, expect, beforeAll, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { ErrorNotice } from './ErrorNotice';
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

const MISSING: ErrorReport = {
  source: 'startup',
  message: 'failed to start the agent: spawn srud-agent ENOENT',
  retryable: false,
};

describe('the failure notice', () => {
  it('says what it was handed, and leaves the message to details', () => {
    const shown = render(
      <ErrorNotice title="The agent could not be found" report={MISSING} />,
    );

    expect(shown.textContent).toContain('The agent could not be found');
    // A line in the flow of what it interrupted carries the headline only.
    expect(shown.textContent).not.toContain('spawn srud-agent');
  });

  it('states the message itself where it takes the pane', () => {
    const shown = render(
      <ErrorNotice
        layout="card"
        title="The agent could not be found"
        report={MISSING}
      />,
    );

    expect(shown.textContent).toContain('spawn srud-agent ENOENT');
  });

  it('keeps the code and the whole message for the details view', () => {
    const shown = render(
      <ErrorNotice
        title="The model request failed"
        report={{ ...MISSING, source: 'turn', code: -32603 }}
      />,
    );
    const details = buttons(shown).find(
      (button) => button.textContent === 'Details',
    )!;

    act(() => details.click());

    const dialog = document.body.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain('-32603');
    expect(dialog?.textContent).toContain('spawn srud-agent ENOENT');
  });

  it('draws only the actions it was handed, and runs them', () => {
    let picked = 0;
    const shown = render(
      <ErrorNotice
        title="The agent could not start"
        report={MISSING}
        actions={[{ label: 'Retry', onSelect: () => picked++ }]}
      />,
    );

    const retry = buttons(shown).find(
      (button) => button.textContent === 'Retry',
    );
    act(() => retry!.click());

    expect(picked).toBe(1);
    expect(buttons(shown).map((button) => button.textContent)).toEqual([
      'Retry',
      'Details',
    ]);
  });

  it('offers nothing but details when a cause has no action left', () => {
    // A binary that is not there is not made there by asking again.
    const shown = render(
      <ErrorNotice title="The agent could not be found" report={MISSING} />,
    );

    expect(buttons(shown).map((button) => button.textContent)).toEqual([
      'Details',
    ]);
  });
});
