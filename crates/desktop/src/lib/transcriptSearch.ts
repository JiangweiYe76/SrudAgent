import type { Turn } from './types';

// Searching what a conversation says, rather than what it happens to have
// rendered. Collapsed cards are not in the DOM at all, so the list of matches
// has to come from the turns themselves; the DOM is only consulted afterwards
// to place a highlight on the match that was navigated to.

export type SearchField =
  | 'user'
  | 'steered'
  | 'thought'
  | 'assistant'
  | 'tool'
  | 'compaction';

/** One occurrence of the query, in transcript order. */
export interface TranscriptMatch {
  /** `${partId}#${occurrence}`, stable across re-renders and used as the cursor. */
  key: string;
  /**
   * The rendered part this occurrence belongs to. Unique within a session, so
   * a part element can be found from the match alone.
   */
  partId: string;
  turnId: string;
  field: SearchField;
  stepId?: string;
  toolCallId?: string;
  /** Which occurrence within the part, 0-based. */
  occurrence: number;
}

export interface SearchOptions {
  /** Whether reasoning blocks take part. Off by default: it is long and noisy. */
  includeThought: boolean;
  /** Whether tool calls take part: their titles and arguments, not their output. */
  includeTools: boolean;
}

export interface CompactionText {
  summary: string;
  /** How many turns come before the summary, matching the card's position. */
  afterTurns: number;
}

/**
 * Everything that makes two searches the same search.
 *
 * The cursor is keyed by this, so turning a scope on or off starts a fresh
 * list instead of carrying an index into a list that no longer exists.
 */
export function searchCriteriaKey(
  query: string,
  includeThought: boolean,
  includeTools: boolean,
): string {
  return `${query}\u0000${includeThought ? '1' : '0'}${includeTools ? '1' : '0'}`;
}

/**
 * Markdown as the reader sees it, for counting matches the same way the screen
 * shows them.
 *
 * Fenced code keeps its body and loses its fence, links keep their label and
 * lose the target, and structural prefixes (headings, quotes, bullets) are
 * dropped. Emphasis markers are dropped only in their paired form, so a lone
 * `*` stays as the character it probably was.
 */
export function markdownToPlainText(markdown: string): string {
  const lines = markdown.split('\n');
  const output: string[] = [];
  let inFence = false;

  for (const line of lines) {
    if (/^\s*(```|~~~)/.test(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) {
      output.push(line);
      continue;
    }
    output.push(
      line
        .replace(/^\s{0,3}#{1,6}\s+/, '')
        .replace(/^\s{0,3}>\s?/, '')
        .replace(/^\s*(?:[-*+]|\d+\.)\s+/, '')
        .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
        .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
        .replace(/`([^`]*)`/g, '$1')
        .replace(/\*\*(.+?)\*\*/g, '$1')
        .replace(/__(.+?)__/g, '$1')
        .replace(/~~(.+?)~~/g, '$1'),
    );
  }

  return output.join('\n');
}

/** All non-overlapping occurrences of `query` in already-lowercased `text`. */
function countOccurrences(text: string, query: string): number {
  if (!query) return 0;
  let count = 0;
  let from = 0;
  for (;;) {
    const at = text.indexOf(query, from);
    if (at === -1) return count;
    count += 1;
    from = at + query.length;
  }
}

interface Candidate {
  partId: string;
  turnId: string;
  field: SearchField;
  stepId?: string;
  toolCallId?: string;
  text: string;
}

/**
 * One candidate per rendered part, in the order the transcript shows them.
 *
 * A part that is not rendered has no candidate: reasoning behind a closed card
 * is excluded unless the scope asks for it, and a turn still streaming is left
 * out so the count does not move with every token.
 */
function collectCandidates(
  turns: Turn[],
  compaction: CompactionText | undefined,
  options: SearchOptions,
): Candidate[] {
  const candidates: Candidate[] = [];

  turns.forEach((turn, turnIndex) => {
    if (compaction && turnIndex === compaction.afterTurns) {
      candidates.push({
        partId: 'compaction',
        turnId: '',
        field: 'compaction',
        text: markdownToPlainText(compaction.summary),
      });
    }

    if (turn.userInput) {
      candidates.push({
        partId: `${turn.id}:user`,
        turnId: turn.id,
        field: 'user',
        text: turn.userInput,
      });
    }

    (turn.steeredInputs ?? []).forEach((text, index) => {
      if (!text) return;
      candidates.push({
        partId: `${turn.id}:steered:${index}`,
        turnId: turn.id,
        field: 'steered',
        text,
      });
    });

    // A turn with no end reason is still being written. Matching it would make
    // the counter and the order shift under the reader between keystrokes.
    if (turn.endReason === undefined) return;

    for (const step of turn.steps) {
      if (options.includeThought && step.thought) {
        candidates.push({
          partId: `${turn.id}:thought:${step.id}`,
          turnId: turn.id,
          field: 'thought',
          stepId: step.id,
          text: markdownToPlainText(step.thought),
        });
      }
      if (step.assistantText) {
        candidates.push({
          partId: `${turn.id}:assistant:${step.id}`,
          turnId: turn.id,
          field: 'assistant',
          stepId: step.id,
          text: markdownToPlainText(step.assistantText),
        });
      }
      if (options.includeTools) {
        for (const toolCall of step.toolCalls) {
          const text = [toolCall.title ?? '', toolCall.args]
            .filter(Boolean)
            .join('\n');
          if (!text) continue;
          candidates.push({
            partId: `${turn.id}:tool:${toolCall.id}`,
            turnId: turn.id,
            field: 'tool',
            stepId: step.id,
            toolCallId: toolCall.id,
            text,
          });
        }
      }
    }
  });

  // The compaction marker can also sit after the last turn.
  if (compaction && compaction.afterTurns >= turns.length) {
    candidates.push({
      partId: 'compaction',
      turnId: '',
      field: 'compaction',
      text: markdownToPlainText(compaction.summary),
    });
  }

  return candidates;
}

/**
 * Every occurrence of `query`, in the order a reader would encounter them.
 *
 * The query is trimmed and matched case-insensitively; an empty query has no
 * matches rather than matching everything.
 */
export function findTranscriptMatches(
  turns: Turn[],
  compaction: CompactionText | undefined,
  query: string,
  options: SearchOptions,
): TranscriptMatch[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];

  const matches: TranscriptMatch[] = [];
  for (const candidate of collectCandidates(turns, compaction, options)) {
    const count = countOccurrences(candidate.text.toLowerCase(), needle);
    for (let occurrence = 0; occurrence < count; occurrence += 1) {
      matches.push({
        key: `${candidate.partId}#${occurrence}`,
        partId: candidate.partId,
        turnId: candidate.turnId,
        field: candidate.field,
        stepId: candidate.stepId,
        toolCallId: candidate.toolCallId,
        occurrence,
      });
    }
  }
  return matches;
}
