// @vitest-environment node
import { beforeEach, describe, expect, it, vi } from 'vitest';

const bridge = vi.hoisted(() => ({
  readImageFile: vi.fn(),
}));

vi.mock('./acp', () => ({
  readImageFile: bridge.readImageFile,
}));

import {
  directImageSrc,
  forgetMarkdownImages,
  markdownImageSrc,
} from './markdownImages';

describe('markdownImageSrc', () => {
  beforeEach(() => {
    forgetMarkdownImages();
    bridge.readImageFile.mockReset();
  });

  it('passes a remote image through without reading a file', async () => {
    await expect(
      markdownImageSrc('https://example.com/a.png', '/work'),
    ).resolves.toBe('https://example.com/a.png');
    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  it('passes an inline image through', async () => {
    const src = 'data:image/png;base64,AAAA';
    await expect(markdownImageSrc(src, null)).resolves.toBe(src);
    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  it('reads a relative path against the session directory', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(markdownImageSrc('shot.png', '/work')).resolves.toBe(
      'data:image/png;base64,AAAA',
    );
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      'shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('reads an absolute path with spaces as written', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('/home/me/a shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      '/home/me/a shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('resolves nothing for a path when no directory is known', async () => {
    await expect(markdownImageSrc('shot.png', null)).resolves.toBeNull();
    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  it('leaves other schemes to the caller', async () => {
    await expect(
      markdownImageSrc('blob:https://example.com/a.png', '/work'),
    ).resolves.toBeNull();
    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  // A `file:` URL is how most tools write a path, and the bytes still go
  // through the host: the scheme is dropped, not handed to the webview.
  it('reads a file: destination as the path it names', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('file:///home/me/a%20shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      '/home/me/a shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('reads a file: destination naming a drive', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('file:///C:/Users/me/shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      'C:/Users/me/shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('reads a file: destination naming this machine as the host', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('file://localhost/home/me/shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
  });

  it('does not read a file: destination naming another host', async () => {
    await expect(
      markdownImageSrc('file://nas/share/a.png', '/work'),
    ).resolves.toBeNull();
    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  // An assistant writing a local file in its own client's scheme is naming a
  // path; the scheme is what its client intercepts, not something to read here.
  it('reads the path inside a computer: destination', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('computer:///home/me/a%20shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      '/home/me/a shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('reads a computer: destination written with spaces', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('computer:///home/me/a shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      '/home/me/a shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('does not read a computer: destination naming another host', async () => {
    await expect(
      markdownImageSrc('computer://nas/share/a.png', '/work'),
    ).resolves.toBeNull();
    expect(bridge.readImageFile).not.toHaveBeenCalled();
  });

  // A drive letter is the one prefix the scheme rule would read as a protocol.
  it('reads a windows path written with backslashes', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('C:\\Users\\me\\shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      'C:\\Users\\me\\shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('reads a windows path the pipeline escaped', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('C:%5CUsers%5Cme%5Cshot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      'C:\\Users\\me\\shot.png',
      expect.any(Number),
      '/work',
    );
  });

  it('reads a computer: destination naming a drive', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(
      markdownImageSrc('computer:///C:/Users/me/shot.png', '/work'),
    ).resolves.toBe('data:image/png;base64,AAAA');
    expect(bridge.readImageFile).toHaveBeenCalledWith(
      'C:/Users/me/shot.png',
      expect.any(Number),
      '/work',
    );
  });

  // A drive path is absolute, so a message rendered outside a session can still
  // resolve one.
  it('reads a windows path with no session directory', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    await expect(markdownImageSrc('C:/Users/me/shot.png', null)).resolves.toBe(
      'data:image/png;base64,AAAA',
    );
  });

  it('reports a refused path as no image', async () => {
    bridge.readImageFile.mockRejectedValue({ kind: 'unreadable' });

    await expect(markdownImageSrc('notes.txt', '/work')).resolves.toBeNull();
  });

  it('reads one file once', async () => {
    bridge.readImageFile.mockResolvedValue({ mime: 'image/png', data: 'AAAA' });

    const first = await markdownImageSrc('shot.png', '/work');
    const second = await markdownImageSrc('shot.png', '/work');

    expect(second).toBe(first);
    expect(bridge.readImageFile).toHaveBeenCalledTimes(1);
  });

  it('retries a file that was not there before', async () => {
    bridge.readImageFile
      .mockRejectedValueOnce({ kind: 'unreadable' })
      .mockResolvedValueOnce({ mime: 'image/png', data: 'AAAA' });

    await expect(markdownImageSrc('shot.png', '/work')).resolves.toBeNull();
    await expect(markdownImageSrc('shot.png', '/work')).resolves.toBe(
      'data:image/png;base64,AAAA',
    );
  });
});

describe('directImageSrc', () => {
  it('accepts what an image element can load by itself', () => {
    expect(directImageSrc('https://example.com/a.png')).not.toBeNull();
    expect(directImageSrc('data:image/png;base64,AAAA')).not.toBeNull();
  });

  it('declines a path or an unloadable scheme', () => {
    expect(directImageSrc('shot.png')).toBeNull();
    expect(directImageSrc('/work/shot.png')).toBeNull();
    expect(directImageSrc('file:///work/shot.png')).toBeNull();
  });
});
