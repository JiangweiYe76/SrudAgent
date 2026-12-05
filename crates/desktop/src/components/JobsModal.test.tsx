// @vitest-environment jsdom
//
// The panel behind the composer's background-job label: what a session has
// started, running jobs first, with the command and how each one ended.
import { describe, it, expect, beforeAll, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { JobsModal } from './JobsModal';
import type { BackgroundJob } from '@/lib/types';

let container: HTMLDivElement;
let root: Root;

function render(
  jobs: BackgroundJob[],
  open = true,
  onStop?: (job: BackgroundJob) => void,
) {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
  act(() => {
    root.render(
      <JobsModal
        jobs={jobs}
        open={open}
        onOpenChange={() => {}}
        onStop={onStop}
      />,
    );
  });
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

describe('the background jobs panel', () => {
  it('lists running jobs first and keeps what finished', () => {
    render([
      {
        id: 'job-1',
        kind: 'shell',
        label: 'sleep 60',
        status: 'completed',
        detail: 'exit code: 0',
      },
      { id: 'job-2', kind: 'shell', label: 'npm test', status: 'running' },
    ]);

    const dialog = document.body.querySelector('[role="dialog"]');
    const rows = [...(dialog?.querySelectorAll('li') ?? [])];
    expect(rows).toHaveLength(2);
    expect(rows[0].textContent).toContain('npm test');
    expect(rows[0].textContent).toContain('Running');
    expect(rows[1].textContent).toContain('sleep 60');
    expect(rows[1].textContent).toContain('Completed');
    expect(rows[1].textContent).toContain('exit code: 0');
    expect(rows[1].textContent).toContain('job-1');
  });

  it('says so when the session has none', () => {
    render([]);

    const dialog = document.body.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain('No background jobs');
  });

  it('offers stop on running jobs only', () => {
    const stopped: BackgroundJob[] = [];
    render(
      [
        {
          id: 'job-1',
          kind: 'shell',
          label: 'sleep 60',
          status: 'running',
        },
        { id: 'job-2', kind: 'shell', label: 'ls', status: 'completed' },
      ],
      true,
      (job) => stopped.push(job),
    );

    const dialog = document.body.querySelector('[role="dialog"]');
    const stop = [...(dialog?.querySelectorAll('button') ?? [])].filter(
      (button) => button.textContent === 'Stop',
    );
    expect(stop).toHaveLength(1);

    act(() => stop[0].click());
    expect(stopped.map((job) => job.id)).toEqual(['job-1']);
  });

  it('shows a stop that is still on its way', () => {
    render(
      [
        {
          id: 'job-1',
          kind: 'shell',
          label: 'sleep 60',
          status: 'running',
          stopping: true,
        },
      ],
      true,
      () => {},
    );

    const dialog = document.body.querySelector('[role="dialog"]');
    const stopping = [...(dialog?.querySelectorAll('button') ?? [])].find(
      (button) => button.textContent === 'Stopping…',
    );
    expect(stopping).not.toBeUndefined();
    expect((stopping as HTMLButtonElement).disabled).toBe(true);
  });
});
