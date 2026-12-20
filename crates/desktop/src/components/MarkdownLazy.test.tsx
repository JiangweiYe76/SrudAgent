// @vitest-environment jsdom
//
// The transcript renderer is its own chunk; the wrapper holds a placeholder in
// its place until the chunk lands and then draws the markdown.
import { afterEach, beforeAll, beforeEach, describe, expect, it } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { Markdown } from './MarkdownLazy';

let container: HTMLDivElement;
let root: Root;

beforeAll(async () => {
  await import('./Markdown');
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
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

describe('Markdown (on demand)', () => {
  it('holds a one-line placeholder until the renderer lands', async () => {
    act(() => {
      root.render(<Markdown>first paragraph</Markdown>);
    });
    expect(container.querySelector('.message-markdown.h-6')).not.toBeNull();
    expect(container.textContent).toBe('');

    await act(async () => {});
    expect(container.querySelector('p')?.textContent).toBe('first paragraph');
    expect(container.querySelector('.h-6')).toBeNull();
  });
});
