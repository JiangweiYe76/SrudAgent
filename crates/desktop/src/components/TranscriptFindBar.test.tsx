// @vitest-environment jsdom

// The bar is the whole keyboard contract of the search: where typing goes, what
// Enter steps, when an IME commit must not step, and what Escape closes.
import {
  describe,
  it,
  expect,
  beforeAll,
  beforeEach,
  afterEach,
  vi,
} from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act, type ComponentProps } from 'react';
import { TranscriptFindBar } from './TranscriptFindBar';

let container: HTMLDivElement;
let root: Root;

type Props = Partial<ComponentProps<typeof TranscriptFindBar>>;

function render(overrides: Props = {}): {
  input: HTMLInputElement;
  counter: HTMLElement;
  props: ComponentProps<typeof TranscriptFindBar>;
} {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);

  const props = {
    query: '',
    includeThought: false,
    includeTools: false,
    matchCount: 0,
    currentIndex: -1,
    onQueryChange: vi.fn(),
    onToggleThought: vi.fn(),
    onToggleTools: vi.fn(),
    onNavigate: vi.fn(),
    onClose: vi.fn(),
    ...overrides,
  } as ComponentProps<typeof TranscriptFindBar>;

  act(() => {
    root.render(<TranscriptFindBar {...props} />);
  });

  return {
    input: container.querySelector('input')!,
    counter: container.querySelector('[aria-live="polite"]')!,
    props,
  };
}

/** Types into a controlled input the way React observes it. */
function type(input: HTMLInputElement, value: string): void {
  const setter = Object.getOwnPropertyDescriptor(
    HTMLInputElement.prototype,
    'value',
  )!.set!;
  act(() => {
    setter.call(input, value);
    input.dispatchEvent(new Event('input', { bubbles: true }));
  });
}

function press(input: HTMLInputElement, init: KeyboardEventInit): void {
  act(() => {
    input.dispatchEvent(
      new KeyboardEvent('keydown', { bubbles: true, ...init }),
    );
  });
}

beforeAll(() => {
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  container = document.createElement('div');
});

afterEach(() => {
  act(() => root?.unmount());
  container.remove();
  document.body.innerHTML = '';
});

describe('TranscriptFindBar', () => {
  it('focuses the query as soon as it opens', () => {
    const { input } = render();
    expect(document.activeElement).toBe(input);
  });

  it('reports what was typed', () => {
    const { input, props } = render();
    type(input, 'needle');
    expect(props.onQueryChange!).toHaveBeenCalledWith('needle');
  });

  it('shows the position of the current match', () => {
    const { counter } = render({ query: 'a', matchCount: 3, currentIndex: 1 });
    expect(counter.textContent).toBe('2/3');
  });

  it('says 0/0 when the query has no match', () => {
    const { counter } = render({
      query: 'zzz',
      matchCount: 0,
      currentIndex: -1,
    });
    expect(counter.textContent).toBe('0/0');
  });

  it('keeps the counter blank before anything is typed', () => {
    const { counter } = render();
    expect(counter.textContent).toBe('');
  });

  it('steps forward on Enter and backward on Shift+Enter', () => {
    const { input, props } = render({
      query: 'a',
      matchCount: 2,
      currentIndex: 0,
    });
    press(input, { key: 'Enter' });
    expect(props.onNavigate!).toHaveBeenLastCalledWith(1);
    press(input, { key: 'Enter', shiftKey: true });
    expect(props.onNavigate!).toHaveBeenLastCalledWith(-1);
  });

  it('does not step on an Enter that commits an IME composition', () => {
    const { input, props } = render({
      query: 'a',
      matchCount: 2,
      currentIndex: 0,
    });
    const event = new KeyboardEvent('keydown', { bubbles: true, key: 'Enter' });
    Object.defineProperty(event, 'isComposing', { value: true });
    act(() => {
      input.dispatchEvent(event);
    });
    expect(props.onNavigate!).not.toHaveBeenCalled();
  });

  it('closes on Escape', () => {
    const { input, props } = render({ query: 'a' });
    press(input, { key: 'Escape' });
    expect(props.onClose!).toHaveBeenCalled();
  });

  it('turns reasoning into part of the scope', () => {
    const { props } = render();
    const toggle = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Include thinking"]',
    )!;
    act(() => toggle.click());
    expect(props.onToggleThought!).toHaveBeenCalled();
    expect(toggle.getAttribute('aria-pressed')).toBe('false');
  });

  it('marks the reasoning scope as pressed when it is on', () => {
    render({ includeThought: true });
    const toggle = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Include thinking"]',
    )!;
    expect(toggle.getAttribute('aria-pressed')).toBe('true');
  });

  it('turns tool calls into part of the scope', () => {
    const { props } = render({ includeTools: true });
    const toggle = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Include tool calls"]',
    )!;
    expect(toggle.getAttribute('aria-pressed')).toBe('true');
    act(() => toggle.click());
    expect(props.onToggleTools!).toHaveBeenCalled();
  });
});
