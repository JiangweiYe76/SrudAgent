// @vitest-environment jsdom
//
// An image in a message reaches `<img>` through the host, so these tests watch
// what the host is asked for: the destination a message wrote has to survive the
// markdown pipeline as a path that exists on disk.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createRoot, type Root } from 'react-dom/client';
import { act } from 'react';

const bridge = vi.hoisted(() => ({ readImageFile: vi.fn() }));

vi.mock('@/lib/acp', () => ({ readImageFile: bridge.readImageFile }));

import { Markdown } from './Markdown';
import { MarkdownImageBase } from './markdownImageBase';
import { forgetMarkdownImages } from '@/lib/markdownImages';

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  bridge.readImageFile.mockReset();
  bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });
  forgetMarkdownImages();
  (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

/**
 * Renders a message with the session's directory known, and waits for the effect
 * that asks the host for a local image.
 */
async function render(markdown: string, base: string | null = '/work') {
  act(() => {
    root.render(
      <MarkdownImageBase base={base}>
        <Markdown>{markdown}</Markdown>
      </MarkdownImageBase>,
    );
  });
  // A local path is read in an effect, so the host is asked a tick after the
  // render returns; a remote image never asks at all.
  await act(async () => {});
}

/** The destination the first read named, or undefined when nothing was read. */
function requested(): string | undefined {
  const calls = bridge.readImageFile.mock.calls;
  return calls.length > 0 ? (calls[0][0] as string) : undefined;
}

describe('Markdown image destinations', () => {
  it('reads a path written with a space as that path', async () => {
    await render('![shot](/home/me/a shot.png)');

    expect(requested()).toBe('/home/me/a shot.png');
  });

  // An assistant writing a URL-shaped path encodes the space, and the markdown
  // pipeline encodes the destination again. The file is still the one without
  // the escapes in its name.
  it('reads a path written with %20 as the space it stands for', async () => {
    await render('![shot](/home/me/a%20shot.png)');

    expect(requested()).toBe('/home/me/a shot.png');
  });

  it('reads the path inside a computer: destination', async () => {
    await render('![shot](computer:///home/me/a%20shot.png)');

    expect(requested()).toBe('/home/me/a shot.png');
  });

  // A drive letter reads like a one-letter scheme, and the pipeline escapes the
  // separators on the way out, so both rules have to let the path through.
  it('reads a windows path with backslashes', async () => {
    await render('![shot](C:\\Users\\me\\shot.png)');

    expect(requested()).toBe('C:\\Users\\me\\shot.png');
  });

  it('reads a windows path inside a computer: destination', async () => {
    await render('![shot](computer:///C:/Users/me/shot.png)');

    expect(requested()).toBe('C:/Users/me/shot.png');
  });

  // `file:` is how most tools write a path, and it has to be read the same way
  // rather than handed to the webview.
  it('reads a file: destination as the path it names', async () => {
    await render('![shot](file:///home/me/a%20shot.png)');

    expect(requested()).toBe('/home/me/a shot.png');
  });

  it('reads a file: destination naming a drive', async () => {
    await render('![shot](file:///C:/Users/me/shot.png)');

    expect(requested()).toBe('C:/Users/me/shot.png');
  });

  // The space rules out a destination as written, so the reference is rebuilt
  // from the text it was left in before either of the above applies.
  it('reads a windows path that holds a space', async () => {
    await render('![shot](C:\\Users\\me\\My Shot.png)');

    expect(requested()).toBe('C:\\Users\\me\\My Shot.png');
  });

  it('leaves a remote image alone', async () => {
    await render('![shot](https://example.com/a.png)');

    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  // A file the host hands over but the webview cannot decode would otherwise
  // stay on screen as an empty frame, indistinguishable from a picture that is
  // simply dark.
  it('shows the alt text when the image will not decode', async () => {
    await render('![shot](/home/me/a.png)');

    const image = container.querySelector('img');
    expect(image).not.toBeNull();
    act(() => {
      image!.dispatchEvent(new Event('error'));
    });

    expect(container.querySelector('img')).toBeNull();
    expect(container.textContent).toContain('shot');
  });
});
