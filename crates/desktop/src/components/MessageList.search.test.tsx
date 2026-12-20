// @vitest-environment jsdom

// A match inside folded reasoning is counted from the turn, not from the DOM —
// so pointing at it has to open the card before the range can exist. This is the
// half of the search that the pure matcher cannot cover.
import { describe, it, expect, beforeAll, beforeEach, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { MessageList } from './MessageList';
import { findTranscriptMatches } from '@/lib/transcriptSearch';
import type { Turn } from '@/lib/types';

let container: HTMLDivElement;
let root: Root;

class NoopResizeObserver {
  observe(): void {}
  unobserve(): void {}
  disconnect(): void {}
}

beforeAll(async () => {
  await import('./Markdown');
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
  (
    globalThis as unknown as { ResizeObserver: typeof NoopResizeObserver }
  ).ResizeObserver = NoopResizeObserver;
  if (!globalThis.requestAnimationFrame) {
    globalThis.requestAnimationFrame = ((callback: FrameRequestCallback) =>
      setTimeout(
        () => callback(Date.now()),
        0,
      ) as unknown as number) as typeof requestAnimationFrame;
    globalThis.cancelAnimationFrame = ((handle: number) =>
      clearTimeout(
        handle as unknown as ReturnType<typeof setTimeout>,
      )) as typeof cancelAnimationFrame;
  }
});

beforeEach(() => {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

const turns: Turn[] = [
  {
    id: 't1',
    userInput: 'question',
    steps: [
      {
        id: 's1',
        thought: 'a hidden needle',
        assistantText: '',
        toolCalls: [],
      },
    ],
    endReason: 'completed',
    createdAt: 0,
  },
];

function draw(search = {}) {
  act(() => {
    root.render(<MessageList turns={turns} reopening={false} {...search} />);
  });
}

/** Lets the reveal effect's animation frames run. */
async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 60));
  });
}

describe('MessageList search reveal', () => {
  it('keeps folded reasoning out of the DOM until it is searched', () => {
    draw();
    expect(container.textContent).not.toContain('a hidden needle');
  });

  it('opens the card a match lives in', async () => {
    const matches = findTranscriptMatches(turns, undefined, 'needle', {
      includeThought: true,
      includeTools: false,
    });
    expect(matches).toHaveLength(1);

    draw({
      searchReveal: matches[0],
      searchMatches: matches,
      searchQuery: 'needle',
    });
    await settle();

    expect(container.textContent).toContain('a hidden needle');
    expect(
      container.querySelector('[data-search-part="t1:thought:s1"]'),
    ).not.toBeNull();
  });
});
