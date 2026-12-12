// @vitest-environment node
import { describe, expect, it } from 'vitest';

import { imagesOf } from './parse';

describe('imagesOf', () => {
  it('reads an image block wrapped in a content entry', () => {
    const images = imagesOf({
      content: [
        {
          type: 'content',
          content: { type: 'image', data: 'AAAA', mimeType: 'image/png' },
        },
      ],
    });

    expect(images).toEqual([
      { id: expect.any(String), mime: 'image/png', data: 'AAAA' },
    ]);
  });

  it('reads a flat image block', () => {
    const images = imagesOf({
      content: [{ type: 'image', data: 'BBBB', mimeType: 'image/jpeg' }],
    });

    expect(images).toEqual([
      { id: expect.any(String), mime: 'image/jpeg', data: 'BBBB' },
    ]);
  });

  it('ignores text and diff blocks', () => {
    const images = imagesOf({
      content: [
        { type: 'content', content: { type: 'text', text: 'loaded' } },
        { type: 'diff', path: 'a.txt', oldText: 'a', newText: 'b' },
      ],
    });

    expect(images).toEqual([]);
  });

  it('returns null when the update carries no content collection', () => {
    expect(imagesOf({})).toBeNull();
  });
});
