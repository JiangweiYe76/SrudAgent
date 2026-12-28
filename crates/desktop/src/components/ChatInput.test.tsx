// @vitest-environment jsdom
//
// The box is controlled by the session's draft: every keystroke is reported
// upward, Enter sends the trimmed text, and clearing is the store's job.
import { describe, it, expect, vi, beforeAll, afterEach } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { ChatInput } from './ChatInput';
import type { Attachment } from '@/lib/types';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

let container: HTMLDivElement;
let root: Root;

beforeAll(() => {
  (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  vi.mocked(invoke).mockReset();
});

function render(props: Partial<Parameters<typeof ChatInput>[0]> = {}) {
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
  const handlers = {
    value: '',
    onValueChange: vi.fn(),
    attachments: [],
    onAttachmentsChange: vi.fn(),
    onSend: vi.fn(),
    busy: false,
    onStop: vi.fn(),
    ...props,
  };
  act(() => {
    root.render(<ChatInput {...handlers} />);
  });
  return handlers;
}

function box(): HTMLTextAreaElement {
  return container.querySelector('textarea')!;
}

function type(text: string) {
  // Through the native setter: React's value tracker swallows a direct
  // assignment, so the change event would carry the old text.
  const setter = Object.getOwnPropertyDescriptor(
    HTMLTextAreaElement.prototype,
    'value',
  )!.set!;
  setter.call(box(), text);
  act(() => {
    box().dispatchEvent(new Event('input', { bubbles: true }));
  });
}

function press(key: string, shift = false) {
  act(() => {
    box().dispatchEvent(
      new KeyboardEvent('keydown', { key, shiftKey: shift, bubbles: true }),
    );
  });
}

function click(selector: string) {
  act(() => {
    container.querySelector<HTMLButtonElement>(selector)!.click();
  });
}

function image(id = 'img1'): Attachment {
  return { id, mime: 'image/png', data: 'YWJj' };
}

// jsdom has no clipboard, so the paste event carries the file items directly.
function paste(file: File) {
  const item = { kind: 'file', type: file.type, getAsFile: () => file };
  const event = new Event('paste', { bubbles: true, cancelable: true });
  Object.defineProperty(event, 'clipboardData', {
    value: { items: [item], files: [] },
  });
  act(() => {
    box().dispatchEvent(event);
  });
  return event;
}

// A clipboard naming a file instead of carrying it, which is what a Linux file
// manager puts there.
function pastePath(path: string) {
  const event = new Event('paste', { bubbles: true, cancelable: true });
  Object.defineProperty(event, 'clipboardData', {
    value: {
      items: [],
      files: [],
      getData: (type: string) =>
        type === 'text/uri-list' ? `file://${path}` : '',
    },
  });
  act(() => {
    box().dispatchEvent(event);
  });
  return event;
}

// A paste the webview hands over with nothing on it: no bytes, no path, no
// text. A file copied in a Linux file manager can arrive this way.
function pasteEmpty() {
  const event = new Event('paste', { bubbles: true, cancelable: true });
  Object.defineProperty(event, 'clipboardData', {
    value: { items: [], files: [], getData: () => '' },
  });
  act(() => {
    box().dispatchEvent(event);
  });
  return event;
}

// A clipboard carrying text only — a message copied from elsewhere, with no
// bytes and no file behind it.
function pasteText(text: string) {
  const event = new Event('paste', { bubbles: true, cancelable: true });
  Object.defineProperty(event, 'clipboardData', {
    value: {
      items: [],
      files: [],
      getData: (type: string) => (type === 'text/plain' ? text : ''),
    },
  });
  act(() => {
    box().dispatchEvent(event);
  });
  return event;
}

describe('ChatInput', () => {
  it('shows the draft it is given', () => {
    render({ value: 'half a thought' });
    expect(box().value).toBe('half a thought');
  });

  it('reports every keystroke instead of holding the text', () => {
    const { onValueChange } = render();
    type('hello');
    expect(onValueChange).toHaveBeenCalledWith('hello');
    // The box is not the owner, so it does not move on its own.
    expect(box().value).toBe('');
  });

  it('sends the trimmed text on Enter', () => {
    const { onSend, onValueChange } = render({ value: '  ask this  ' });
    press('Enter');
    expect(onSend).toHaveBeenCalledWith('ask this', []);
    // Clearing is the store's job, done when it takes the turn.
    expect(onValueChange).not.toHaveBeenCalled();
  });

  it('leaves a newline for Shift+Enter', () => {
    const { onSend } = render({ value: 'line one' });
    press('Enter', true);
    expect(onSend).not.toHaveBeenCalled();
  });

  it('does not send an Enter that commits an IME composition', () => {
    const { onSend } = render({ value: 'draft' });
    for (const [flag, value] of [
      ['isComposing', true],
      ['keyCode', 229],
    ] as const) {
      const event = new KeyboardEvent('keydown', {
        key: 'Enter',
        bubbles: true,
        cancelable: true,
      });
      Object.defineProperty(event, flag, { value });
      act(() => {
        box().dispatchEvent(event);
      });
    }
    expect(onSend).not.toHaveBeenCalled();
  });

  it('sends nothing for an empty or blank draft', () => {
    const { onSend } = render({ value: '   ' });
    press('Enter');
    expect(onSend).not.toHaveBeenCalled();
    expect(
      container.querySelector('[aria-label="Send"]')!.hasAttribute('disabled'),
    ).toBe(true);
  });

  it('sends nothing while a turn is in flight', () => {
    const { onSend } = render({ value: 'too early', busy: true });
    press('Enter');
    expect(onSend).not.toHaveBeenCalled();
    expect(
      container.querySelector('[aria-label="Send"]')!.hasAttribute('disabled'),
    ).toBe(true);
  });

  it('turns a pasted image into an attachment', async () => {
    const onAttachmentsChange = vi.fn();
    render({ onAttachmentsChange });
    const event = paste(new File(['abc'], 'shot.png', { type: 'image/png' }));
    await vi.waitFor(() =>
      expect(onAttachmentsChange).toHaveBeenCalledTimes(1),
    );
    const [images] = onAttachmentsChange.mock.calls[0] as [Attachment[]];
    expect(images).toHaveLength(1);
    expect(images[0].mime).toBe('image/png');
    expect(images[0].data).toBe('YWJj');
    // A pasted image is taken over, so the browser does not also paste it as text.
    expect(event.defaultPrevented).toBe(true);
  });

  it('reads an image the clipboard names by path', async () => {
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      value: {},
      configurable: true,
    });
    vi.mocked(invoke).mockResolvedValueOnce({
      mime: 'image/png',
      data: 'YWJj',
    });
    const onAttachmentsChange = vi.fn();
    render({ onAttachmentsChange });

    const event = pastePath('/home/me/a shot.png');

    await vi.waitFor(() =>
      expect(onAttachmentsChange).toHaveBeenCalledTimes(1),
    );
    // The path would otherwise be pasted into the box as text.
    expect(event.defaultPrevented).toBe(true);
    const [images] = onAttachmentsChange.mock.calls[0] as [Attachment[]];
    expect(images[0]).toMatchObject({ mime: 'image/png', data: 'YWJj' });
    // The URI is decoded before the host is asked for the file.
    expect(invoke).toHaveBeenCalledWith('read_image_file', {
      path: '/home/me/a shot.png',
      limit: 10 * 1024 * 1024,
      // A paste has no session behind it, so nothing resolves a relative path.
      base: null,
    });
  });

  it('pastes a message containing an image path as text', () => {
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      value: {},
      configurable: true,
    });
    const onAttachmentsChange = vi.fn();
    render({ onAttachmentsChange });

    const event = pasteText(
      'look at this image:\n/home/me/a shot.png\nand tell me what it shows',
    );

    // The path is part of a message, not a file the clipboard named: taking the
    // paste over would swallow everything the user meant to write.
    expect(event.defaultPrevented).toBe(false);
    expect(onAttachmentsChange).not.toHaveBeenCalled();
  });

  it('asks the host for a paste that arrives empty', async () => {
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      value: {},
      configurable: true,
    });
    vi.mocked(invoke).mockResolvedValueOnce({
      kind: 'image',
      mime: 'image/png',
      data: 'YWJj',
    });
    const onAttachmentsChange = vi.fn();
    render({ onAttachmentsChange });

    const event = pasteEmpty();

    await vi.waitFor(() =>
      expect(onAttachmentsChange).toHaveBeenCalledTimes(1),
    );
    // The default handling is what would write the copied path into the box.
    expect(event.defaultPrevented).toBe(true);
    const [images] = onAttachmentsChange.mock.calls[0] as [Attachment[]];
    expect(images[0]).toMatchObject({ mime: 'image/png', data: 'YWJj' });
    expect(invoke).toHaveBeenCalledWith('read_clipboard', {
      limit: 10 * 1024 * 1024,
    });
  });

  it('writes back text the host read from an empty paste', async () => {
    Object.defineProperty(window, '__TAURI_INTERNALS__', {
      value: {},
      configurable: true,
    });
    vi.mocked(invoke).mockResolvedValueOnce({ kind: 'text', text: 'hello' });
    const onValueChange = vi.fn();
    render({ onValueChange });

    pasteEmpty();

    await vi.waitFor(() => expect(onValueChange).toHaveBeenCalledWith('hello'));
  });

  it('leaves an empty paste alone when there is no host to read it', () => {
    const { onValueChange } = render();
    const event = pasteEmpty();
    expect(event.defaultPrevented).toBe(false);
    expect(invoke).not.toHaveBeenCalled();
    expect(onValueChange).not.toHaveBeenCalled();
  });

  it('drops an image the user no longer wants', () => {
    const kept = image('img1');
    const dropped = image('img2');
    const { onAttachmentsChange } = render({ attachments: [kept, dropped] });
    expect(
      container.querySelectorAll('[aria-label="Remove image"]'),
    ).toHaveLength(2);
    click('[aria-label="Remove image"]');
    expect(onAttachmentsChange).toHaveBeenCalledWith([dropped]);
  });

  it('sends an image with no text at all', () => {
    const attached = image();
    const { onSend } = render({ attachments: [attached] });
    press('Enter');
    expect(onSend).toHaveBeenCalledWith('', [attached]);
  });

  it('holds images back while a turn is in flight', () => {
    const { onSend } = render({ attachments: [image()], busy: true });
    press('Enter');
    expect(onSend).not.toHaveBeenCalled();
    expect(
      container.querySelector('[aria-label="Send"]')!.hasAttribute('disabled'),
    ).toBe(true);
  });

  it('opens an attached image large', () => {
    render({ attachments: [image()] });
    click('[aria-label="Image preview"]');
    expect(
      document.body.querySelector('img[alt="Image preview"]'),
    ).not.toBeNull();
  });

  it('lists waiting messages as separate lines', () => {
    render({
      busy: true,
      followups: ['first waiting', 'second waiting'],
      onSteerFollowup: vi.fn(),
      onRemoveFollowup: vi.fn(),
    });
    const steerButtons = Array.from(
      container.querySelectorAll('[aria-label="Steer"]'),
    );
    expect(steerButtons).toHaveLength(2);
    expect(container.textContent).toContain('first waiting');
    expect(container.textContent).toContain('second waiting');
    // Each line carries its own pair of actions.
    expect(container.querySelectorAll('[aria-label="Delete"]')).toHaveLength(2);
  });

  it('stops a running turn and nothing else', () => {
    const stopped = render({ value: 'typing anyway', busy: true });
    expect(
      container.querySelector('[aria-label="Stop"]')!.hasAttribute('disabled'),
    ).toBe(false);
    click('[aria-label="Stop"]');
    expect(stopped.onStop).toHaveBeenCalled();

    const idle = render();
    expect(
      container.querySelector('[aria-label="Stop"]')!.hasAttribute('disabled'),
    ).toBe(true);
    click('[aria-label="Stop"]');
    expect(idle.onStop).not.toHaveBeenCalled();
  });
});

describe('the MCP status indicator', () => {
  it('shows that the servers are still connecting', () => {
    render({
      mcpStatus: {
        state: 'connecting',
        servers: [{ name: 'context7', state: 'connecting' }],
      },
    });

    expect(container.textContent).toContain('MCP connecting');
  });

  it('keeps the label generic and puts the servers in the menu', () => {
    const onOpenMcp = vi.fn();
    render({
      onOpenMcp,
      mcpStatus: {
        state: 'failed',
        servers: [
          { name: 'context7', state: 'failed', error: 'boom' },
          { name: 'docs', state: 'failed', error: 'no answer in 30s' },
        ],
      },
    });

    const trigger = container.querySelector<HTMLElement>(
      '[aria-label="MCP servers failed"]',
    );
    expect(trigger?.tagName).toBe('BUTTON');
    expect(trigger?.textContent).not.toContain('context7');

    // jsdom has no pointer pipeline, so the menu opens the way a keyboard
    // does it.
    act(() => {
      trigger!.focus();
      trigger!.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }),
      );
    });
    expect(document.body.textContent).toContain('context7');
    expect(document.body.textContent).toContain('boom');
    expect(document.body.textContent).toContain('docs');
    expect(document.body.textContent).toContain('no answer in 30s');

    const open = Array.from(
      document.body.querySelectorAll<HTMLElement>('[role="menuitem"]'),
    ).find((item) => item.textContent?.includes('Open MCP settings'));
    expect(open).toBeDefined();
    act(() => open!.click());
    expect(onOpenMcp).toHaveBeenCalled();
  });

  it('collapses a thousand identical failures into one row', () => {
    render({
      mcpStatus: {
        state: 'failed',
        servers: Array.from({ length: 1000 }, (_, index) => ({
          name: `s${index}`,
          state: 'failed' as const,
          error: 'HTTP 502',
        })),
      },
    });

    const trigger = container.querySelector<HTMLElement>(
      '[aria-label="MCP servers failed"]',
    );
    act(() => {
      trigger!.focus();
      trigger!.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }),
      );
    });

    const text = document.body.textContent ?? '';
    expect(text).toContain('1000 servers');
    // One row for one cause, however many servers share it.
    expect(text.match(/HTTP 502/g)).toHaveLength(1);
    expect(text).not.toContain('s999');
  });

  it('folds causes past the cap into a count', () => {
    render({
      mcpStatus: {
        state: 'failed',
        servers: Array.from({ length: 8 }, (_, index) => ({
          name: `s${index}`,
          state: 'failed' as const,
          error: `cause ${index}`,
        })),
      },
    });

    const trigger = container.querySelector<HTMLElement>(
      '[aria-label="MCP servers failed"]',
    );
    act(() => {
      trigger!.focus();
      trigger!.dispatchEvent(
        new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }),
      );
    });

    const text = document.body.textContent ?? '';
    expect(text).toContain('+3 more kinds of error');
    expect(text).not.toContain('cause 7');
  });

  it('stays out of the way once every server is ready', () => {
    render({
      mcpStatus: {
        state: 'ready',
        servers: [{ name: 'context7', state: 'ready' }],
      },
    });

    expect(container.textContent).not.toContain('MCP');
  });
});

describe('the background jobs panel', () => {
  it('opens from the composer label and keeps finished jobs reachable', () => {
    render({
      jobs: [
        {
          id: 'job-1',
          kind: 'shell',
          label: 'sleep 60',
          status: 'completed',
          detail: 'exit code: 0',
        },
      ],
    });

    // The count is only for running work, but the label stays as the way back
    // into the panel once everything has finished.
    const chip = [...container.querySelectorAll('button')].find(
      (button) => button.textContent === 'Background jobs',
    );
    expect(chip).not.toBeNull();

    act(() => chip!.click());

    const dialog = document.body.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain('sleep 60');
    expect(dialog?.textContent).toContain('Completed');
    expect(dialog?.textContent).toContain('exit code: 0');
  });

  it("hands a running job's stop request to the owner", () => {
    const onStopJob = vi.fn();
    render({
      jobs: [
        { id: 'job-1', kind: 'shell', label: 'sleep 60', status: 'running' },
      ],
      onStopJob,
    });

    const chip = [...container.querySelectorAll('button')].find((button) =>
      button.textContent?.includes('background job'),
    );
    act(() => chip!.click());

    const stop = [...document.body.querySelectorAll('button')].find(
      (button) => button.textContent === 'Stop',
    );
    act(() => stop!.click());

    expect(onStopJob).toHaveBeenCalledWith('job-1');
  });
});

describe('the way back to the bottom', () => {
  it('is offered only while the reader is away from it', () => {
    render();
    expect(
      container.querySelector('button[aria-label="Scroll to bottom"]'),
    ).toBeNull();
  });

  it('floats over the send control column and reports a press', () => {
    const onScrollToBottom = vi.fn();
    render({ showScrollToBottom: true, onScrollToBottom });

    const button = container.querySelector<HTMLButtonElement>(
      'button[aria-label="Scroll to bottom"]',
    );
    expect(button).not.toBeNull();
    // Clear of the box whatever height the queue gives it, and over the 16px
    // padding plus 1px border that position the send button's right edge.
    expect(button!.className).toContain('absolute');
    expect(button!.className).toContain('bottom-full');
    expect(button!.className).toContain('right-[17px]');

    click('[aria-label="Scroll to bottom"]');
    expect(onScrollToBottom).toHaveBeenCalledOnce();
  });
});
