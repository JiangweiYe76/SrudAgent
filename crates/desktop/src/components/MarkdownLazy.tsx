import {
  Component,
  Suspense,
  lazy,
  memo,
  type ComponentProps,
  type ReactNode,
} from 'react';

const Renderer = lazy(() =>
  import('./Markdown').then((module) => ({ default: module.Markdown })),
);

type MarkdownProps = ComponentProps<typeof Renderer>;

/**
 * Catches a renderer chunk that failed to load and shows the message as text.
 *
 * `Suspense` only covers the time the chunk is arriving; a rejected import is a
 * plain render error, and without this boundary the pane goes blank.
 */
class LoadBoundary extends Component<
  { fallback: ReactNode; children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  render() {
    return this.state.failed ? this.props.fallback : this.props.children;
  }
}

/**
 * Renders a message's markdown, loading the renderer on first use.
 *
 * The syntax pipeline, the highlight grammars and KaTeX outweigh the rest of
 * the transcript's code, and the first paint is usually an empty pane, so they
 * live in a chunk loaded on demand. The placeholder keeps the height of one
 * line, the same height for every message, so the pane does not jump while the
 * chunk arrives.
 *
 * `lazy` is called at module scope: a component type created per render is a
 * new type to React, which unmounts and remounts every message on each update.
 */
export const Markdown = memo(function Markdown(props: MarkdownProps) {
  return (
    <LoadBoundary
      fallback={
        <div className="message-markdown whitespace-pre-wrap">
          {props.children}
        </div>
      }
    >
      <Suspense fallback={<div className="message-markdown h-6" aria-hidden />}>
        <Renderer {...props} />
      </Suspense>
    </LoadBoundary>
  );
});
