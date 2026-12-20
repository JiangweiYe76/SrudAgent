import { defineConfig, type Plugin } from 'vite';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';
import { fileURLToPath } from 'node:url';

/**
 * Drops the fallback formats from KaTeX's stylesheet fonts.
 *
 * Each `@font-face` lists woff2 first, which WebKit reads; the woff and ttf
 * copies beside it are never requested, but are emitted as assets anyway.
 * The stylesheet keeps its `url()` lines: the browser stops at the first format
 * it supports.
 */
function woff2OnlyFonts(): Plugin {
  return {
    name: 'srud:woff2-only-fonts',
    enforce: 'post',
    generateBundle(_options, bundle) {
      for (const [fileName, output] of Object.entries(bundle)) {
        if (
          output.type === 'asset' &&
          /\/KaTeX_[^/]+\.(woff|ttf)$/i.test(fileName)
        ) {
          delete bundle[fileName];
        }
      }
    },
  };
}

export default defineConfig({
  plugins: [react(), tailwindcss(), woff2OnlyFonts()],
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('./src', import.meta.url)),
    },
  },
  server: {
    // Bind to IPv4 explicitly: on Windows, Node resolves `localhost` to `::1`,
    // which leaves the dev server unreachable from the WebView.
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
  },
});
