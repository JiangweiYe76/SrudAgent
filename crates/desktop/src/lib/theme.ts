import { useEffect } from 'react';
import { create } from 'zustand';
import { saveAppearance } from './settings';
import type { ThemeMode } from './settings';

export type { ThemeMode };

const DARK_QUERY = '(prefers-color-scheme: dark)';

function prefersDark(): boolean {
  return window.matchMedia(DARK_QUERY).matches;
}

interface ThemeState {
  mode: ThemeMode;
  setMode: (mode: ThemeMode) => void;
}

export const useThemeStore = create<ThemeState>((set) => ({
  mode: 'system',
  setMode: (mode) => {
    set({ mode });
    void saveAppearance({ theme: mode });
  },
}));

/** Adopts the theme the settings file held, before the first render. */
export function hydrateTheme(mode: string): void {
  const valid =
    mode === 'light' || mode === 'dark' || mode === 'system' ? mode : 'system';
  useThemeStore.setState({ mode: valid });
}

export function applyTheme(mode: ThemeMode): void {
  const dark = mode === 'dark' || (mode === 'system' && prefersDark());
  const root = document.documentElement;
  root.classList.toggle('dark', dark);
  root.style.colorScheme = dark ? 'dark' : 'light';
}

export function useTheme(): ThemeMode {
  const mode = useThemeStore((s) => s.mode);

  useEffect(() => {
    applyTheme(mode);
    if (mode !== 'system') return;

    const media = window.matchMedia(DARK_QUERY);
    const onChange = () => applyTheme('system');
    media.addEventListener('change', onChange);
    return () => media.removeEventListener('change', onChange);
  }, [mode]);

  return mode;
}
