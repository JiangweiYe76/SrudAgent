import {
  createContext,
  memo,
  useContext,
  useEffect,
  useRef,
  useState,
  type ComponentProps,
  type ReactNode,
} from 'react';
import ReactMarkdown, {
  defaultUrlTransform,
  type Components,
  type UrlTransform,
} from 'react-markdown';
import remarkGfm from 'remark-gfm';
import remarkMath from 'remark-math';
import rehypeKatex from 'rehype-katex';
import rehypeHighlight from 'rehype-highlight';
import { common } from 'lowlight';
import mermaidLang from '@/lib/highlight/mermaid';
import rehypeCodeLines, { textOf, type HastNode } from '@/lib/rehypeCodeLines';
import rehypeSourceOffsets, {
  rememberMarkdownSource,
} from '@/lib/markdownSource';
import remarkDisplayMath from '@/lib/remarkDisplayMath';
import remarkImagePaths from '@/lib/remarkImagePaths';
import { directImageSrc, markdownImageSrc } from '@/lib/markdownImages';
import { t } from '@/lib/i18n';
import { Mermaid } from '@/components/Mermaid';
import { CodeBlockBar } from '@/components/CodeBlockBar';
import { externalUrl, openExternal } from '@/lib/links';
import { cn } from '@/lib/utils';
// The stylesheet has to come from the KaTeX release `rehype-katex` renders
// with: class names changed between releases, and a mismatch leaves a display
// formula's box too short for its own superscripts, which are then cut off.
// The dependency is kept to the range `rehype-katex` declares for that reason.
import 'katex/dist/katex.min.css';

/**
 * The language a fence declared, read back off its `language-*` class.
 *
 * `rehype-highlight` adds `hljs` to that class list too, so the list is searched
 * rather than indexed. Returns `undefined` for a fence with no language, which is
 * the caller's cue to leave the label out rather than print an empty one.
 */
function languageOf(node: HastNode | undefined): string | undefined {
  const className = (
    node?.children?.[0] as { properties?: { className?: unknown } } | undefined
  )?.properties?.className;
  const classes = Array.isArray(className) ? className.map(String) : [];
  const declared = classes.find((name) => name.startsWith('language-'));
  return declared?.slice('language-'.length).toLowerCase();
}

/**
 * Whether the text is still arriving, for the renderers below.
 *
 * It travels on context rather than as a prop closed over by a per-render
 * renderer. React identifies a component by its function, so a `pre` rebuilt on
 * every render is a different type each time: every fence in the transcript is
 * unmounted and remounted as a new chunk arrives, which resets a diagram's state
 * to "pending" and, since the redraw is cancelled by the next chunk, leaves a
 * finished diagram showing its placeholder for as long as anything else streams.
 */
const Streaming = createContext(false);

/**
 * A fenced block: a titled header carrying the language on the left and a copy
 * button on the right, over the code itself.
 *
 * The header is drawn for every block, labelled or not, so a transcript of blocks
 * keeps one shape instead of stepping in and out as languages come and go.
 *
 * React children are not readable as text, so the text to copy comes from the
 * hast node: syntax highlighting has already rewritten it into spans, which is
 * why `textOf` walks the tree rather than reading one child.
 */
function CodeBlock({
  node,
  children,
  className,
}: {
  node?: HastNode;
  children?: ReactNode;
  className?: string;
}) {
  const streaming = useContext(Streaming);
  const language = languageOf(node);
  const source = node ? textOf(node) : '';

  // A mermaid fence is a diagram, not code. Rendering it as a code block would
  // be the safe default but a useless one: the reader wanted a picture. The
  // children go along so its code view is highlighted and numbered like any
  // other fence, rather than the plain string the renderer needs.
  if (language === 'mermaid') {
    return (
      <Mermaid
        chart={source}
        code={children}
        streaming={streaming}
        className={className}
      />
    );
  }

  return (
    <div className={cn('code-block', className)}>
      <CodeBlockBar label={language ?? t('code.plainText')} text={source} />
      <pre>{children}</pre>
    </div>
  );
}

/**
 * A table inside a scroll container.
 *
 * A wide table would otherwise widen the whole message column and push the
 * answer off screen; the table keeps its natural width and this scrolls instead.
 */
function TableBlock({ children }: { children?: ReactNode }) {
  return (
    <div className="table-scroll">
      <table>{children}</table>
    </div>
  );
}

/**
 * A link, opened in the user's own browser rather than inside the app.
 *
 * The default is prevented either way, and that is the whole point: a click the
 * webview acts on navigates the webview, which replaces the entire application with
 * whatever page the model happened to link. A link whose scheme is not web content
 * is left inert rather than opened — `href` is dropped as well, so it cannot be
 * revived by a middle click or by "open in new tab".
 *
 * `rel` is set even though there is no navigation left to leak a referrer to; it is
 * the default the browser would have applied anyway, and this element is created in
 * one place where that guarantee is cheap to keep.
 */
function Link({
  href,
  children,
  className,
}: {
  href?: string;
  children?: ReactNode;
  className?: string;
}) {
  const url = externalUrl(href);

  return (
    <a
      href={url ?? undefined}
      rel="noreferrer noopener"
      className={className}
      onClick={(event) => {
        event.preventDefault();
        if (url) void openExternal(url);
      }}
    >
      {children}
    </a>
  );
}

/**
 * The directory a message's relative image paths resolve against.
 *
 * How a session works in one directory and an answer may name a file in it. It
 * travels on context because the Markdown components are built once, at module
 * scope, rather than per render — see `Streaming` for why that matters.
 */
const ImageBase = createContext<string | null>(null);

/**
 * Supplies the directory Markdown image paths resolve against.
 *
 * `null` — the default — renders only remote and inline images, which is right
 * for text that is not part of a session.
 */
export function MarkdownImageBase({
  base,
  children,
}: {
  base: string | null;
  children: ReactNode;
}) {
  return <ImageBase.Provider value={base}>{children}</ImageBase.Provider>;
}

/**
 * An image named by a message.
 *
 * The destination is resolved before it reaches `<img>`: a remote or `data:`
 * URL is used as it is, and a local path is read through the host, which is the
 * only side that can open one. Until it resolves the alt text stands in, so the
 * reader learns what the image was without a broken box; a path that resolves
 * to nothing keeps the alt text rather than an empty frame.
 */
function Image({
  src,
  alt,
  title,
}: {
  src?: string;
  alt?: string;
  title?: string;
}) {
  const base = useContext(ImageBase);
  // A remote or inline destination is ready immediately, so it is shown on the
  // first render; a local path has to be read first and starts as the alt text.
  const [url, setUrl] = useState<string | null>(() =>
    src ? directImageSrc(src) : null,
  );
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    if (!src) {
      setFailed(true);
      return;
    }
    const direct = directImageSrc(src);
    let live = true;
    setUrl(direct);
    setFailed(false);
    // Nothing to resolve: the destination is already loadable.
    if (direct !== null) return;
    void markdownImageSrc(src, base).then((resolved) => {
      if (!live) return;
      if (resolved === null) setFailed(true);
      else setUrl(resolved);
    });
    return () => {
      live = false;
    };
  }, [src, base]);

  if (failed) {
    return (
      <span
        className="markdown-image-missing"
        role="img"
        aria-label={alt ?? src}
      >
        {alt?.trim() || src}
      </span>
    );
  }
  if (url === null) {
    return <span className="markdown-image-missing">{alt ?? ''}</span>;
  }
  return (
    <img
      src={url}
      alt={alt ?? ''}
      title={title}
      className="markdown-image"
      decoding="async"
      loading="lazy"
      // Bytes the webview will not decode — a mislabelled file, a truncated
      // one — leave an empty frame that reads as a picture with nothing in it.
      // The alt text is the honest result.
      onError={() => setFailed(true)}
    />
  );
}

const components: Components = {
  pre: CodeBlock,
  table: TableBlock,
  a: Link,
  img: Image,
};

type MarkdownOptions = ComponentProps<typeof ReactMarkdown>;

// `rehype-highlight` drops its default grammar set when `languages` is given.
// The map carries the common grammars plus mermaid.
const HIGHLIGHT_LANGUAGES = { ...common, mermaid: mermaidLang };

/**
 * The destinations an image's `src` keeps for the component to resolve.
 *
 * The default rule accepts web schemes only, which drops the ways a message
 * names an image the webview can reach on its own: the `data:` URL an inline
 * image is written as, the `file:` URL and `computer:` scheme a local file is
 * written with, and a Windows drive path, whose `C:` reads as a one-letter
 * protocol. The component reads all of them itself — bytes, a path, a path — so
 * none of them ever reaches the webview as a URL it would load on its own.
 * Every other destination keeps the default rule, so a `data:` or `file:`
 * **link** still stays empty.
 */
const KEPT_SRC = /^(data:image\/|computer:|file:)/i;

// A drive path, which the pipeline escapes to `C:%5C…` on the way out.
const DRIVE_SRC = /^[a-z]:([\\/]|%5c)/i;

const URL_TRANSFORM: UrlTransform = (url, key) => {
  if (key === 'src' && (KEPT_SRC.test(url) || DRIVE_SRC.test(url))) return url;
  return defaultUrlTransform(url);
};

// `remark-math` reads `$$…$$` as display math only when the delimiters sit on
// their own lines. The extra plugin gives a one-line formula the same centered
// block instead of leaving it inline.
const REMARK_PLUGINS: NonNullable<MarkdownOptions['remarkPlugins']> = [
  remarkGfm,
  remarkMath,
  remarkDisplayMath,
  remarkImagePaths,
];

// Order matters: highlighting rewrites tokens into spans, so the lines have to
// be split afterwards or a break inside a multi-line string would drag half a
// token onto the next line. Source offsets run before KaTeX and the highlighter:
// both replace the nodes they format, and the replacements carry no position.
// `detect` stays off: guessing a language from the code's contents mislabels
// prose and costs time on every re-render.
const REHYPE_PLUGINS: NonNullable<MarkdownOptions['rehypePlugins']> = [
  rehypeSourceOffsets,
  rehypeKatex,
  [rehypeHighlight, { detect: false, languages: HIGHLIGHT_LANGUAGES }],
  [rehypeCodeLines, {}],
];

/**
 * Renders a message's markdown.
 *
 * `streaming` says the text is still arriving. It matters because CommonMark
 * treats a fence left open at the end of the input as a finished block, so a
 * half-written diagram is handed over as if it were complete — see `Mermaid`,
 * which is the only thing that has to act on this.
 *
 * Raw HTML is deliberately not enabled: assistant text is model output, and
 * `rehype-raw` would turn it into live DOM. Syntax highlighting is
 * `rehype-highlight` rather than Shiki because it runs synchronously — a
 * half-streamed fence would flash unstyled while an async highlighter resolves.
 */
export const Markdown = memo(function Markdown({
  children,
  className,
  streaming = false,
}: {
  children: string;
  className?: string;
  streaming?: boolean;
}) {
  const rootRef = useRef<HTMLDivElement>(null);

  // The copy event has only the DOM to work from, so the source the offsets
  // point into is remembered beside it. Re-registered as tokens arrive, since
  // the offsets are rendered from the current text.
  useEffect(() => {
    const root = rootRef.current;
    if (root) rememberMarkdownSource(root, children);
  }, [children]);

  return (
    <div ref={rootRef} className={cn('message-markdown', className)}>
      <Streaming.Provider value={streaming}>
        <ReactMarkdown
          remarkPlugins={REMARK_PLUGINS}
          rehypePlugins={REHYPE_PLUGINS}
          components={components}
          urlTransform={URL_TRANSFORM}
        >
          {children}
        </ReactMarkdown>
      </Streaming.Provider>
    </div>
  );
});
