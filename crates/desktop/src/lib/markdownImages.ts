import { readImageFile } from './acp';

/**
 * The largest image an answer may pull in.
 *
 * A message is model output, and a path in it is only a request: this cap is
 * what keeps one answer from loading a file too large for the transcript to
 * scroll. It matches the tool that reads images into a turn.
 */
const MAX_BYTES = 20 * 1024 * 1024;

// Data URLs already built, keyed by the base directory and the path as written.
// A transcript re-renders on every chunk, and each re-render would otherwise
// start another read of the same file. Only successes are kept: a file written
// after the message arrived should appear once it exists.
const CACHE = new Map<string, string>();

// A URL scheme at the start of a destination: `https:`, `mailto:`, `data:`.
const SCHEME = /^[a-z][a-z0-9+.-]*:/i;

/**
 * Whether a Markdown image destination can be loaded without reading a file.
 *
 * Remote images and inline data are returned as they are. Everything else is a
 * local path, which a webview cannot load on its own — those go through the
 * host, which is also where the decision about what may be read belongs.
 */
function passThrough(src: string): boolean {
  return /^(https?:)?\/\//i.test(src) || src.startsWith('data:');
}

/**
 * The destination itself, when an `<img>` can load it without reading a file.
 *
 * Remote images and inline data are ready as they are, so a caller can show one
 * on the first render instead of waiting for a resolution step.
 */
export function directImageSrc(src: string): string | null {
  return passThrough(src) ? src : null;
}

/**
 * Resolves a Markdown image destination to something an `<img>` can show.
 *
 * `base` is the directory the session works in, against which a relative path
 * resolves. `null` means there is no such directory — a message rendered
 * outside a session — and only remote or inline images resolve then.
 *
 * A path the host refuses, a file that is not an image, and one that is too
 * large all come back as `null`: the caller shows the alt text instead of a
 * broken image.
 */
export async function markdownImageSrc(
  src: string,
  base: string | null,
): Promise<string | null> {
  if (!src) return null;
  const direct = directImageSrc(src);
  if (direct !== null) return direct;
  // Any other scheme — `file:`, `blob:`, an app protocol — is left alone rather
  // than handed to the host as if it were a path.
  if (SCHEME.test(src)) return null;
  // A relative path has nothing to resolve against without a session directory.
  if (base === null && !src.startsWith('/')) return null;

  const key = `${base ?? ''}\u0000${src}`;
  const cached = CACHE.get(key);
  if (cached !== undefined) return cached;

  try {
    const file = await readImageFile(src, MAX_BYTES, base);
    const url = `data:${file.mime};base64,${file.data}`;
    CACHE.set(key, url);
    return url;
  } catch {
    return null;
  }
}

/** Drops every cached URL. Only a test needs this. */
export function forgetMarkdownImages(): void {
  CACHE.clear();
}
