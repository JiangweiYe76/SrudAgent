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

// A Windows drive, which the scheme rule above reads as a protocol of one
// letter: `C:\shot.png` and `C:/shot.png` both name a file.
const DRIVE = /^[a-z]:[\\/]/i;

// The schemes that name a local file in a form only the app can read: `file:`,
// which every tool writes, and `computer:`, which an assistant's own client
// intercepts. Both carry a path, and the path is the part that means anything
// here.
const LOCAL_SCHEMES = /^(computer|file):/i;

/**
 * The path a local-file destination names, or `null` for anything else.
 *
 * Only the form naming no host is taken — `computer:///path`, `file:///path`.
 * A destination naming a host points at another machine, and `localhost` is the
 * exception that names this one. The returned path is still percent-encoded;
 * [`decodePath`] undoes that once.
 */
function schemePath(src: string): string | null {
  if (!LOCAL_SCHEMES.test(src)) return null;

  let url: URL;
  try {
    url = new URL(src);
  } catch {
    return null;
  }
  if (url.host && url.host.toLowerCase() !== 'localhost') return null;

  // A URL path always starts with a slash, which a drive path must not carry:
  // `computer:///C:/shot.png` and `file:///C:/shot.png` both name
  // `C:/shot.png`.
  const pathname = url.pathname;
  if (!pathname.startsWith('/')) return null;
  return DRIVE.test(pathname.slice(1)) ? pathname.slice(1) : pathname;
}

/**
 * The name on disk a destination names.
 *
 * A markdown destination is a URL, and the pipeline percent-encodes it on the
 * way out: a file whose name holds a space reaches this point as `%20`, and a
 * Windows path reaches it with every separator escaped as `%5C`. An assistant
 * that writes its own URL-shaped path gets there the same way, so the escapes
 * have to be undone exactly once before the file can be found. A destination
 * that is not valid encoding is taken as written.
 */
function decodePath(path: string): string {
  try {
    return decodeURIComponent(path);
  } catch {
    return path;
  }
}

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
  // A destination written in a scheme that names a local file is a path; the
  // scheme itself is dropped, since only the path can be read.
  const destination = schemePath(src) ?? src;
  // Decoded before the scheme is read, because the pipeline escapes the
  // characters a Windows path is written with: `C:\shot.png` arrives as
  // `C:%5Cshot.png`, which only looks like a path once the escapes are gone.
  const path = decodePath(destination);
  // Any other scheme — `blob:`, an app protocol — is left alone rather than
  // handed to the host as if it were a path. A drive letter is the one thing
  // the scheme rule would mistake for one.
  if (SCHEME.test(path) && !DRIVE.test(path)) return null;
  // A relative path has nothing to resolve against without a session directory.
  if (base === null && !path.startsWith('/') && !DRIVE.test(path)) return null;

  const key = `${base ?? ''}\u0000${path}`;
  const cached = CACHE.get(key);
  if (cached !== undefined) return cached;

  try {
    const file = await readImageFile(path, MAX_BYTES, base);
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
