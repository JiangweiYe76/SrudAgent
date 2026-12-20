// highlight.js ships the grammars without declarations; only the package entry
// carries types. The grammar modules share one default export signature.
declare module 'highlight.js/lib/languages/*' {
  import type { LanguageFn } from 'highlight.js';

  const language: LanguageFn;
  export default language;
}
