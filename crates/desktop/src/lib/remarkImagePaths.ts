// Restores an image whose destination contains spaces.
//
// CommonMark ends an image destination at the first space unless the whole
// destination is written in angle brackets, so `![shot](/home/me/a shot.png)`
// is not an image at all: the renderer receives it as text and the reader gets
// the raw markup instead of the picture. A model quoting a path it just read
// has no reason to know that rule, so the pattern is rebuilt here, before the
// markdown is converted.
//
// Only destinations that look like a path are taken, so prose that happens to
// follow an exclamation mark keeps its own reading.

interface MarkdownNode {
  type: string;
  value?: string;
  url?: string;
  alt?: string;
  title?: string | null;
  children?: MarkdownNode[];
  [key: string]: unknown;
}

// `![alt](destination)` with no angle brackets. A destination holding `)`
// cannot be recovered and is left as it is.
const IMAGE = /!\[([^\]]*)\]\(([^)\n]+)\)/g;

// A path this plugin is willing to rebuild: rooted, or ending in an extension an
// image is written with.
const PATH = /^(\.{0,2}\/|[A-Za-z]:[\\/])/;
const IMAGE_EXT = /\.(png|jpe?g|gif|webp|bmp|svg|avif)$/i;

function looksLikePath(destination: string): boolean {
  return PATH.test(destination) || IMAGE_EXT.test(destination);
}

/** Splits one text node into the images it holds and the text between them. */
function split(value: string): MarkdownNode[] {
  const nodes: MarkdownNode[] = [];
  let last = 0;

  for (const match of value.matchAll(IMAGE)) {
    const [whole, alt, destination] = match;
    // A destination with no space already parsed as an image; only the ones the
    // parser gave up on are left in the text.
    if (!destination.includes(' ') || !looksLikePath(destination)) continue;

    const start = match.index ?? 0;
    if (start > last) {
      nodes.push({ type: 'text', value: value.slice(last, start) });
    }
    nodes.push({
      type: 'image',
      url: destination.trim(),
      alt: alt ?? '',
      title: null,
    });
    last = start + whole.length;
  }

  if (nodes.length === 0) return [];
  if (last < value.length) {
    nodes.push({ type: 'text', value: value.slice(last) });
  }
  return nodes;
}

function rewrite(node: MarkdownNode): void {
  if (!node.children) return;

  const next: MarkdownNode[] = [];
  for (const child of node.children) {
    if (child.type === 'text' && typeof child.value === 'string') {
      const parts = split(child.value);
      if (parts.length > 0) {
        next.push(...parts);
        continue;
      }
    }
    rewrite(child);
    next.push(child);
  }
  node.children = next;
}

/**
 * Reads `![alt](path with spaces.png)` as an image of the whole path.
 *
 * Returns a transformer, as `unified` expects from a remark plugin.
 */
export default function remarkImagePaths(): (tree: MarkdownNode) => void {
  return (tree) => {
    rewrite(tree);
  };
}
