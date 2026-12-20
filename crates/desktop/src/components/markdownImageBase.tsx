import { createContext, type ReactNode } from 'react';

/**
 * The directory a message's relative image paths resolve against.
 *
 * It travels on context because the Markdown components are built once, at
 * module scope, rather than per render — see `Streaming` in `Markdown` for why
 * that matters. The context is declared here, apart from the renderer, so a
 * transcript can supply the directory without importing the syntax pipeline.
 */
export const ImageBase = createContext<string | null>(null);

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
