// @vitest-environment jsdom

// The match list is the source of truth for the counter and the order the
// reader steps through. It comes from the turns, not the DOM, so folded cards
// still take part and a streaming turn does not move the count on every chunk.
import { describe, it, expect } from 'vitest';
import { findTranscriptMatches, markdownToPlainText } from './transcriptSearch';
import type { Turn } from './types';

function turn(partial: Partial<Turn> & { id: string }): Turn {
  return {
    userInput: '',
    steps: [],
    endReason: 'completed',
    createdAt: 0,
    ...partial,
  };
}

const options = { includeThought: false, includeTools: false };

describe('markdownToPlainText', () => {
  it('keeps code and drops the fence line', () => {
    const text = markdownToPlainText('```ts\nconst needle = 1\n```');
    expect(text).toContain('const needle = 1');
    expect(text).not.toContain('```');
    expect(text).not.toContain('ts');
  });

  it('keeps a link label and drops its target', () => {
    const text = markdownToPlainText(
      'see [the docs](https://example.com/secret)',
    );
    expect(text).toContain('the docs');
    expect(text).not.toContain('secret');
  });

  it('drops structural prefixes', () => {
    expect(markdownToPlainText('## Heading')).toBe('Heading');
    expect(markdownToPlainText('> quoted')).toBe('quoted');
    expect(markdownToPlainText('- bullet')).toBe('bullet');
  });

  it('unwraps paired emphasis', () => {
    expect(markdownToPlainText('a **bold** word')).toBe('a bold word');
  });
});

describe('findTranscriptMatches', () => {
  it('returns nothing for a blank query', () => {
    const turns = [turn({ id: 't1', userInput: 'anything' })];
    expect(findTranscriptMatches(turns, undefined, '   ', options)).toEqual([]);
  });

  it('finds case-insensitively and numbers occurrences within a part', () => {
    const turns = [turn({ id: 't1', userInput: 'Needle needle' })];
    const matches = findTranscriptMatches(turns, undefined, 'NEEDLE', options);
    expect(matches).toHaveLength(2);
    expect(matches.map((m) => m.occurrence)).toEqual([0, 1]);
    expect(matches[0].partId).toBe('t1:user');
    expect(new Set(matches.map((m) => m.key)).size).toBe(2);
  });

  it('walks a turn in the order the transcript draws it', () => {
    const turns = [
      turn({
        id: 't1',
        userInput: 'needle one',
        steeredInputs: ['needle two'],
        steps: [
          {
            id: 's1',
            thought: 'needle three',
            assistantText: 'needle four',
            toolCalls: [
              {
                id: 'c1',
                name: 'edit',
                title: 'Needle tool',
                args: '{"path":"x.ts"}',
                pending: false,
              },
            ],
          },
        ],
      }),
    ];
    const matches = findTranscriptMatches(turns, undefined, 'needle', {
      includeThought: true,
      includeTools: true,
    });
    expect(matches.map((m) => m.field)).toEqual([
      'user',
      'steered',
      'thought',
      'assistant',
      'tool',
    ]);
  });

  it('leaves reasoning out unless the scope asks for it', () => {
    const turns = [
      turn({
        id: 't1',
        steps: [
          {
            id: 's1',
            thought: 'secret reasoning',
            assistantText: '',
            toolCalls: [],
          },
        ],
      }),
    ];
    expect(findTranscriptMatches(turns, undefined, 'secret', options)).toEqual(
      [],
    );
    expect(
      findTranscriptMatches(turns, undefined, 'secret', {
        includeThought: true,
        includeTools: false,
      }),
    ).toHaveLength(1);
  });

  it('leaves tool calls out unless the scope asks for them', () => {
    const turns = [
      turn({
        id: 't1',
        steps: [
          {
            id: 's1',
            thought: '',
            assistantText: '',
            toolCalls: [
              {
                id: 'c1',
                name: 'shell',
                title: 'Run cargo test',
                args: '{"command":"needle"}',
                pending: false,
              },
            ],
          },
        ],
      }),
    ];
    expect(findTranscriptMatches(turns, undefined, 'needle', options)).toEqual(
      [],
    );
    expect(
      findTranscriptMatches(turns, undefined, 'needle', {
        includeThought: false,
        includeTools: true,
      }),
    ).toHaveLength(1);
  });

  it('leaves a streaming turn out of the assistant scan', () => {
    const turns = [
      turn({
        id: 't1',
        userInput: 'asked',
        endReason: undefined,
        steps: [
          {
            id: 's1',
            thought: '',
            assistantText: 'answering',
            toolCalls: [],
          },
        ],
      }),
    ];
    expect(
      findTranscriptMatches(turns, undefined, 'answering', options),
    ).toEqual([]);
    // The question is already settled and stays searchable.
    expect(
      findTranscriptMatches(turns, undefined, 'asked', options),
    ).toHaveLength(1);
  });

  it('places the compaction summary where the card sits', () => {
    const turns = [
      turn({ id: 't1', userInput: 'first' }),
      turn({ id: 't2', userInput: 'second' }),
    ];
    const matches = findTranscriptMatches(
      turns,
      { summary: 'compacted needle', afterTurns: 1 },
      'needle',
      options,
    );
    expect(matches).toHaveLength(1);
    expect(matches[0].partId).toBe('compaction');
    expect(matches[0].field).toBe('compaction');
  });
});
