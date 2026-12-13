// Painting a search match inside one rendered part.
//
// The match list comes from the turns themselves (see `transcriptSearch`); this
// module only answers "where does this query occur on screen". Only the part
// that was navigated to is walked, so the cost follows the size of that part
// rather than the length of the conversation.

const HIGHLIGHT_ALL = 'transcript-find';
const HIGHLIGHT_CURRENT = 'transcript-find-current';

// Parts of a card that are controls rather than content: a match in a copy
// button's label or in KaTeX's aria-hidden HTML twin is not a match the reader
// can see, and counting it would desynchronize the counter from the highlight.
const EXCLUDED_SELECTOR =
  'button,[role="button"],[aria-hidden="true"],[data-find-exclude],script,style';

interface HighlightRegistry {
  set(name: string, highlight: unknown): void;
  delete(name: string): void;
}

function registry(): HighlightRegistry | null {
  const api = (globalThis as { CSS?: { highlights?: HighlightRegistry } }).CSS;
  return api?.highlights ?? null;
}

/** Whether the runtime paints `::highlight()` ranges. */
export function supportsCustomHighlights(): boolean {
  return (
    registry() !== null &&
    typeof (globalThis as { Highlight?: unknown }).Highlight === 'function'
  );
}

function createNodeFilter(): NodeFilter {
  return {
    acceptNode(node) {
      const parent = node.parentElement;
      if (!parent || parent.closest(EXCLUDED_SELECTOR)) {
        return NodeFilter.FILTER_REJECT;
      }
      return NodeFilter.FILTER_ACCEPT;
    },
  };
}

/**
 * Every occurrence of `query` inside `element`, as DOM ranges.
 *
 * Text nodes are joined before matching so a phrase that spans an element
 * boundary (bold word followed by plain text) is still one match.
 */
export function findRangesInElement(
  element: HTMLElement,
  query: string,
): Range[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];

  const walker = document.createTreeWalker(
    element,
    NodeFilter.SHOW_TEXT,
    createNodeFilter(),
  );
  const nodes: { node: Text; start: number }[] = [];
  let text = '';
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const current = node as Text;
    nodes.push({ node: current, start: text.length });
    text += current.nodeValue ?? '';
  }

  const haystack = text.toLowerCase();
  const ranges: Range[] = [];
  let from = 0;
  for (;;) {
    const at = haystack.indexOf(needle, from);
    if (at === -1) break;
    const end = at + needle.length;
    from = end;

    let startNode: Text | null = null;
    let startOffset = 0;
    let endNode: Text | null = null;
    let endOffset = 0;
    for (const entry of nodes) {
      const length = entry.node.nodeValue?.length ?? 0;
      if (
        startNode === null &&
        at >= entry.start &&
        at < entry.start + length
      ) {
        startNode = entry.node;
        startOffset = at - entry.start;
      }
      if (end > entry.start && end <= entry.start + length) {
        endNode = entry.node;
        endOffset = end - entry.start;
        break;
      }
    }
    if (!startNode || !endNode) continue;

    const range = document.createRange();
    range.setStart(startNode, startOffset);
    range.setEnd(endNode, endOffset);
    ranges.push(range);
  }
  return ranges;
}

function sameRange(a: Range, b: Range): boolean {
  return (
    a.startContainer === b.startContainer &&
    a.startOffset === b.startOffset &&
    a.endContainer === b.endContainer &&
    a.endOffset === b.endOffset
  );
}

/** Paints every match, with the one being visited distinguished. */
export function paintFindHighlights(
  ranges: Range[],
  current: Range | null,
): void {
  if (!supportsCustomHighlights()) {
    // No registry: show where the reader is by selecting the match, which every
    // engine paints. The rest stay unmarked rather than pretending otherwise.
    const selection = window.getSelection();
    if (!selection) return;
    if (!current || !current.startContainer.isConnected) {
      if (selection.rangeCount > 0) selection.removeAllRanges();
      return;
    }
    // Re-selecting what is already selected makes the highlight blink on every
    // repaint, so an unchanged match is left alone.
    const existing =
      selection.rangeCount === 1 ? selection.getRangeAt(0) : null;
    if (existing && sameRange(existing, current)) return;
    selection.removeAllRanges();
    selection.addRange(current);
    return;
  }

  const highlight = (
    globalThis as { Highlight?: new (...r: Range[]) => unknown }
  ).Highlight;
  const highlights = registry();
  if (!highlight || !highlights) return;

  if (ranges.length > 0) {
    highlights.set(HIGHLIGHT_ALL, new highlight(...ranges));
  } else {
    highlights.delete(HIGHLIGHT_ALL);
  }
  if (current) {
    highlights.set(HIGHLIGHT_CURRENT, new highlight(current));
  } else {
    highlights.delete(HIGHLIGHT_CURRENT);
  }
}

/** Removes the marks a search left behind, including the fallback selection. */
export function clearFindHighlights(): void {
  const highlights = registry();
  highlights?.delete(HIGHLIGHT_ALL);
  highlights?.delete(HIGHLIGHT_CURRENT);
  if (!supportsCustomHighlights()) {
    window.getSelection()?.removeAllRanges();
  }
}
