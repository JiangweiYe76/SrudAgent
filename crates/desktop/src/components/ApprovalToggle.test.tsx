// @vitest-environment jsdom
import { describe, it, expect, vi, beforeAll, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { ApprovalToggle } from './ApprovalToggle';
import type { ApprovalOptions } from '@/lib/types';

let container: HTMLDivElement;
let root: Root;

const ASK: ApprovalOptions = { configId: 'approval', currentValue: true };
const AUTO: ApprovalOptions = { configId: 'approval', currentValue: false };

function mount(): void {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
}

function render(
  approval: ApprovalOptions | null | undefined,
  props: { disabled?: boolean; onChange?: (ask: boolean) => void } = {},
): void {
  act(() => {
    root.render(<ApprovalToggle approval={approval} {...props} />);
  });
}

function button(): HTMLButtonElement | null {
  return container.querySelector<HTMLButtonElement>('button');
}

beforeAll(() => {
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

describe('ApprovalToggle', () => {
  it('shows the asking state as pressed', () => {
    mount();
    render(ASK);
    expect(button()?.textContent).toBe('Ask before tools');
    expect(button()?.getAttribute('aria-pressed')).toBe('true');
  });

  it('shows the automatic state as not pressed', () => {
    mount();
    render(AUTO);
    expect(button()?.textContent).toBe('Run without asking');
    expect(button()?.getAttribute('aria-pressed')).toBe('false');
  });

  it('reports the opposite choice on click', () => {
    mount();
    const onChange = vi.fn();
    render(ASK, { onChange });
    act(() => button()?.click());
    expect(onChange).toHaveBeenCalledWith(false);
    act(() => button()?.click());
    expect(onChange).toHaveBeenCalledTimes(2);
    expect(onChange).toHaveBeenLastCalledWith(false);
  });

  it('can be disabled while a turn runs', () => {
    mount();
    render(ASK, { disabled: true });
    expect(button()?.disabled).toBe(true);
  });

  it('shows nothing when the agent offered no approval option', () => {
    mount();
    render(null);
    expect(button()).toBeNull();
    render(undefined);
    expect(button()).toBeNull();
  });
});
