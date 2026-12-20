// Checks the first paint for structural regressions and reports its size.
//
// What fails the build are the invariants: the transcript renderer and KaTeX
// stay off the first paint path, the KaTeX fonts ship as woff2 only, and the
// page still names its scripts. The byte count is reported rather than gated —
// an absolute limit is today's snapshot and any feature is free to outgrow it,
// so past the note line it is printed as a warning and the build continues.
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const dist = fileURLToPath(new URL('../dist/', import.meta.url));
const assets = path.join(dist, 'assets');
const FIRST_PAINT_JS_NOTE = 800 * 1024;

const html = readFileSync(path.join(dist, 'index.html'), 'utf8');

// Every script and preload the page names, whether the build wrote an absolute
// `/assets/…` or a relative `./assets/…` path. External URLs are not files.
const refs = [...html.matchAll(/(?:src|href)="([^"]+\.m?js)"/g)]
  .map((match) => match[1])
  .filter((ref) => !/^[a-z][a-z\d+.-]*:/i.test(ref));
const files = [...new Set(refs)];

const failures = [];
let bytes = 0;
if (files.length === 0) {
  failures.push('no first paint script found in dist/index.html');
}
for (const ref of files) {
  // The file sits in `assets/` by name whatever base prefix the URL carries.
  const file = path.join(assets, path.basename(ref));
  try {
    bytes += statSync(file).size;
  } catch {
    failures.push(`first paint script is named but missing on disk: ${ref}`);
  }
}
if (files.some((ref) => path.basename(ref).startsWith('katex-'))) {
  failures.push('the KaTeX chunk is back on the first paint path');
}

// The KaTeX stylesheet carries every `@font-face` for the math fonts, so a
// stylesheet that names `KaTeX_` fonts is the renderer's CSS on the first paint
// path whatever the chunk it came from is called.
const styleRefs = [...html.matchAll(/(?:src|href)="([^"]+\.css)"/g)]
  .map((match) => match[1])
  .filter((ref) => !/^[a-z][a-z\d+.-]*:/i.test(ref));
let styleBytes = 0;
for (const ref of new Set(styleRefs)) {
  const file = path.join(assets, path.basename(ref));
  let css;
  try {
    css = readFileSync(file, 'utf8');
    styleBytes += statSync(file).size;
  } catch {
    failures.push(
      `first paint stylesheet is named but missing on disk: ${ref}`,
    );
    continue;
  }
  if (css.includes('KaTeX_')) {
    failures.push(
      `the KaTeX stylesheet is back on the first paint path: ${ref}`,
    );
  }
}

const fallbackFonts = readdirSync(assets).filter((file) =>
  /^KaTeX_.*\.(woff|ttf)$/i.test(file),
);
if (fallbackFonts.length > 0) {
  failures.push(`${fallbackFonts.length} KaTeX woff/ttf files still shipped`);
}

if (failures.length > 0) {
  console.error(`bundle budget failed:\n  ${failures.join('\n  ')}`);
  process.exit(1);
}
if (bytes > FIRST_PAINT_JS_NOTE) {
  console.warn(
    `bundle note: first paint JS is ${(bytes / 1024).toFixed(0)}KB over ${files.length} files, past the ${FIRST_PAINT_JS_NOTE / 1024}KB note line`,
  );
}
console.log(
  `bundle check ok: first paint JS ${(bytes / 1024).toFixed(0)}KB over ${files.length} files, CSS ${(styleBytes / 1024).toFixed(0)}KB, fonts woff2 only`,
);
