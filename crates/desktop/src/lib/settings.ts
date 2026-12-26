// What the app remembers about the window: the theme, the zoom, and the key
// bindings. Kept in `settings.json` under the configuration directory, beside
// the provider and MCP files, so a webview data reset does not lose them and
// they can be edited or copied by hand.

import { invoke } from '@tauri-apps/api/core';

/** Which theme the window is drawn in. */
export type ThemeMode = 'light' | 'dark' | 'system';

/** What `settings.json` holds. */
export interface SettingsDocument {
  appearance: {
    theme: ThemeMode;
    /** A scale factor, matched against the offered levels when it is applied. */
    zoom: number;
  };
  /** Key bindings by action id; entries that no longer parse are ignored. */
  shortcuts: Record<string, string>;
  /** How many read-only tool calls one step may run at the same time. */
  maxParallelToolCalls: number;
}

const DEFAULT_THEME: ThemeMode = 'system';
const DEFAULT_ZOOM = 1;
export const DEFAULT_MAX_PARALLEL_TOOL_CALLS = 10;
export const MAX_PARALLEL_TOOL_CALLS = 64;

/** What the file may hold: any field can be missing or of the wrong type. */
interface StoredSettings {
  appearance?: { theme?: unknown; zoom?: unknown };
  shortcuts?: unknown;
  maxParallelToolCalls?: unknown;
}

/** Where the document is kept. */
type Host = 'file' | 'local';

// The browser mock runs without a host to write a file, so it keeps the same
// document in webview storage.
const LOCAL_KEY = 'srud.settings';

// Keys read once from webview storage when there is no settings file yet.
const LEGACY_THEME = 'srud.theme';
const LEGACY_ZOOM = 'srud.zoom';
const LEGACY_SHORTCUTS = 'srud.shortcuts';

function defaults(): SettingsDocument {
  return {
    appearance: { theme: DEFAULT_THEME, zoom: DEFAULT_ZOOM },
    shortcuts: {},
    maxParallelToolCalls: DEFAULT_MAX_PARALLEL_TOOL_CALLS,
  };
}

// The document every edit updates in place, so one save carries the sections it
// did not touch instead of overwriting them with defaults.
let current: SettingsDocument = defaults();

// Where the last read found the document.
let host: Host = 'file';

// Writes run one after another: two quick edits each capture the document, and
// an older write that reached the disk last would otherwise undo the newer one.
let writes: Promise<void> = Promise.resolve();

/**
 * Reads the settings, taking over what still sits in webview storage when there
 * is no file yet.
 *
 * Called once before the first render, so the stores can be filled from it
 * before anything is drawn.
 */
export async function loadSettings(): Promise<SettingsDocument> {
  const stored = await read();
  if (stored !== null) {
    current = normalize(stored);
    return current;
  }

  const migrated = legacySettings();
  if (migrated !== null) {
    current = migrated;
    await persist();
    forgetLegacy();
  }
  return current;
}

/** Records a change to the theme or the zoom. */
export function saveAppearance(
  patch: Partial<SettingsDocument['appearance']>,
): Promise<void> {
  current = { ...current, appearance: { ...current.appearance, ...patch } };
  return persist();
}

/** Records the key bindings as a whole, since rebinding one can free another. */
export function saveShortcuts(
  shortcuts: Record<string, string>,
): Promise<void> {
  current = { ...current, shortcuts };
  return persist();
}

/** The stored limit on read-only tool calls running at once. */
export function maxParallelToolCalls(): number {
  return current.maxParallelToolCalls;
}

/** Records the parallel tool call limit. */
export function saveMaxParallelToolCalls(value: number): Promise<void> {
  current = {
    ...current,
    maxParallelToolCalls: normalizeParallelToolCalls(value),
  };
  return persist();
}

/** Reads the document from the file, or from local storage without a host. */
async function read(): Promise<StoredSettings | null> {
  try {
    return await invoke<StoredSettings | null>('settings_load');
  } catch (error) {
    host = 'local';
    console.warn(
      'settings file unavailable; keeping the settings in local storage',
      error,
    );
    const raw = localStorage.getItem(LOCAL_KEY);
    if (raw === null) return null;
    try {
      return JSON.parse(raw) as StoredSettings;
    } catch {
      return null;
    }
  }
}

function persist(): Promise<void> {
  const document = current;
  writes = writes.then(() => write(document));
  return writes;
}

async function write(document: SettingsDocument): Promise<void> {
  try {
    if (host === 'local') {
      localStorage.setItem(LOCAL_KEY, JSON.stringify(document));
      return;
    }
    await invoke('settings_save', { document });
  } catch (error) {
    // Reported rather than thrown: the change already took effect in the
    // window, and only what the next launch reads is affected.
    console.warn('settings could not be written', error);
  }
}

/** Fills in what the document leaves out, and drops what it cannot hold. */
function normalize(raw: StoredSettings): SettingsDocument {
  const theme = raw.appearance?.theme;
  const zoom = raw.appearance?.zoom;

  const shortcuts: Record<string, string> = {};
  if (typeof raw.shortcuts === 'object' && raw.shortcuts !== null) {
    for (const [id, binding] of Object.entries(raw.shortcuts)) {
      if (typeof binding === 'string') shortcuts[id] = binding;
    }
  }

  return {
    appearance: {
      theme:
        theme === 'light' || theme === 'dark' || theme === 'system'
          ? theme
          : DEFAULT_THEME,
      zoom:
        typeof zoom === 'number' && Number.isFinite(zoom) ? zoom : DEFAULT_ZOOM,
    },
    shortcuts,
    maxParallelToolCalls: normalizeParallelToolCalls(raw.maxParallelToolCalls),
  };
}

/** Keeps the parallel limit a whole number in the range the setting offers. */
function normalizeParallelToolCalls(value: unknown): number {
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    return DEFAULT_MAX_PARALLEL_TOOL_CALLS;
  }
  const whole = Math.trunc(value);
  if (whole < 1) return 1;
  return Math.min(whole, MAX_PARALLEL_TOOL_CALLS);
}

/** What webview storage still holds, or null when it holds nothing. */
function legacySettings(): SettingsDocument | null {
  const theme = localStorage.getItem(LEGACY_THEME);
  const zoom = localStorage.getItem(LEGACY_ZOOM);
  const shortcuts = localStorage.getItem(LEGACY_SHORTCUTS);
  if (theme === null && zoom === null && shortcuts === null) return null;

  let bindings: Record<string, string> = {};
  if (shortcuts !== null) {
    try {
      const parsed: unknown = JSON.parse(shortcuts);
      if (typeof parsed === 'object' && parsed !== null) {
        for (const [id, binding] of Object.entries(parsed)) {
          if (typeof binding === 'string') bindings[id] = binding;
        }
      }
    } catch {
      // A value that no longer parses costs the bindings it held, not the rest.
      bindings = {};
    }
  }

  return normalize({
    appearance: {
      theme: theme ?? undefined,
      zoom: zoom === null ? undefined : Number(zoom),
    },
    shortcuts: bindings,
  });
}

function forgetLegacy(): void {
  localStorage.removeItem(LEGACY_THEME);
  localStorage.removeItem(LEGACY_ZOOM);
  localStorage.removeItem(LEGACY_SHORTCUTS);
}
