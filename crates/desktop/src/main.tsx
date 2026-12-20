import React from 'react';
import ReactDOM from 'react-dom/client';
import App from './App';
import { applyTheme, hydrateTheme, useThemeStore } from './lib/theme';
import { applyZoom, hydrateZoom, useZoomStore } from './lib/zoom';
import { hydrateShortcuts } from './lib/shortcuts';
import { loadSettings } from './lib/settings';

// Read from the stores here rather than left to a render: the window has to be at
// its stored size on the first paint, or it is drawn at the old one and then jumps.
// The settings file is read first for the same reason, and the theme applies
// synchronously; the zoom is a call into the webview, so it is awaited here too —
// a render that starts first would be drawn at the wrong scale and then jump once
// the answer came back.
const settings = await loadSettings();
hydrateTheme(settings.appearance.theme);
hydrateZoom(settings.appearance.zoom);
hydrateShortcuts(settings.shortcuts);

applyTheme(useThemeStore.getState().mode);
await applyZoom(useZoomStore.getState().level);

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);

// The transcript renderer is a chunk of its own so its syntax pipeline and
// KaTeX stay off the first paint path; warming it while the window is idle
// keeps the first message from waiting on it.
//
// WebKit's WKWebView has no `requestIdleCallback`, so the timer is the path
// macOS takes.
const prefetchMarkdown = () => void import('./components/Markdown');
const idleWindow = window as Window & {
  requestIdleCallback?: (
    callback: () => void,
    options?: { timeout: number },
  ) => number;
};
// Called as a member so `this` is the window: WebIDL methods reject a detached
// call with an illegal invocation.
if (typeof idleWindow.requestIdleCallback === 'function') {
  idleWindow.requestIdleCallback(prefetchMarkdown, { timeout: 3000 });
} else {
  setTimeout(prefetchMarkdown, 1500);
}
