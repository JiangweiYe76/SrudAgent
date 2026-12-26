import { memo, useState } from 'react';
import {
  Boxes,
  Info,
  Keyboard,
  Minus,
  Monitor,
  Moon,
  Palette,
  Plus,
  SlidersHorizontal,
  Sun,
  type LucideIcon,
} from 'lucide-react';
import { t } from '@/lib/i18n';
import { cn } from '@/lib/utils';
import { Button } from '@/components/ui/button';
import { Field } from '@/components/ui/field';
import { Modal, ModalContent } from '@/components/ui/modal';
import { ProvidersPanel } from '@/components/ProvidersPanel';
import { ShortcutsPanel } from '@/components/ShortcutsPanel';
import {
  MAX_PARALLEL_TOOL_CALLS,
  maxParallelToolCalls,
  saveMaxParallelToolCalls,
} from '@/lib/settings';
import { useThemeStore, type ThemeMode } from '@/lib/theme';
import { percentOf, useZoomStore, ZOOM_LEVELS } from '@/lib/zoom';

interface SettingsModalProps {
  open: boolean;
  onClose: () => void;
}

type Section = 'advanced' | 'appearance' | 'shortcuts' | 'models' | 'about';

const SECTIONS: {
  id: Section;
  label: Parameters<typeof t>[0];
  Icon: LucideIcon;
}[] = [
  { id: 'appearance', label: 'settings.appearance', Icon: Palette },
  { id: 'shortcuts', label: 'settings.shortcuts', Icon: Keyboard },
  { id: 'models', label: 'settings.models', Icon: Boxes },
  { id: 'advanced', label: 'settings.advanced', Icon: SlidersHorizontal },
  { id: 'about', label: 'settings.about', Icon: Info },
];

const THEME_OPTIONS: {
  mode: ThemeMode;
  label: Parameters<typeof t>[0];
  Icon: LucideIcon;
}[] = [
  { mode: 'system', label: 'settings.theme.system', Icon: Monitor },
  { mode: 'light', label: 'settings.theme.light', Icon: Sun },
  { mode: 'dark', label: 'settings.theme.dark', Icon: Moon },
];

// The heading over each section's own content.
const TITLES: Record<Section, Parameters<typeof t>[0]> = {
  advanced: 'settings.advanced',
  appearance: 'settings.appearance',
  shortcuts: 'settings.shortcuts',
  models: 'settings.models',
  about: 'settings.about',
};

export const SettingsModal = memo(function SettingsModal({
  open,
  onClose,
}: SettingsModalProps) {
  const mode = useThemeStore((s) => s.mode);
  const setMode = useThemeStore((s) => s.setMode);
  const level = useZoomStore((s) => s.level);
  const setLevel = useZoomStore((s) => s.setLevel);
  const [section, setSection] = useState<Section>('appearance');
  const [maxParallel, setMaxParallel] = useState(() =>
    String(maxParallelToolCalls()),
  );

  /** Clamps the typed value and saves it when it differs from the stored one. */
  const commitMaxParallel = (raw: string) => {
    const value = Number(raw);
    const next = Number.isFinite(value)
      ? Math.min(Math.max(Math.trunc(value), 1), MAX_PARALLEL_TOOL_CALLS)
      : maxParallelToolCalls();
    setMaxParallel(String(next));
    if (next !== maxParallelToolCalls()) {
      void saveMaxParallelToolCalls(next);
    }
  };

  const stepMaxParallel = (delta: number) => {
    const value = Number(maxParallel);
    const current = Number.isFinite(value)
      ? Math.min(Math.max(Math.trunc(value), 1), MAX_PARALLEL_TOOL_CALLS)
      : maxParallelToolCalls();
    commitMaxParallel(String(current + delta));
  };

  return (
    <Modal open={open} onOpenChange={(next) => !next && onClose()}>
      <ModalContent title={t('settings.title')} className="h-[640px] w-[960px]">
        <div className="flex min-h-0 flex-1">
          <nav className="flex w-[200px] shrink-0 flex-col gap-0.5 border-r border-border bg-muted p-2">
            {SECTIONS.map(({ id, label, Icon }) => (
              <button
                key={id}
                onClick={() => setSection(id)}
                aria-current={section === id}
                className={cn(
                  'flex cursor-pointer items-center gap-2 rounded-lg px-3 py-2 text-left text-[13px] transition-colors',
                  section === id
                    ? 'bg-item-hover text-foreground'
                    : 'text-muted-foreground hover:bg-item-hover hover:text-foreground',
                )}
              >
                <Icon className="h-4 w-4 shrink-0" />
                {t(label)}
              </button>
            ))}
          </nav>

          {/* Each section scrolls on its own beneath the shared heading. The
              models section does not scroll here at all: its panel is a pair
              of lists that manage their own scrolling. */}
          <div className="flex min-h-0 flex-1 flex-col p-5">
            <span className="shrink-0 text-sm font-semibold">
              {t(TITLES[section])}
            </span>

            {section === 'advanced' ? (
              <div className="mt-3 min-h-0 flex-1 overflow-y-auto">
                <Field
                  as="div"
                  label={t('settings.parallelToolCalls')}
                  hint={
                    <span className="text-xs text-muted-foreground">
                      {t('settings.parallelToolCalls.hint')}
                    </span>
                  }
                >
                  <div className="mt-1 flex items-center gap-1.5">
                    <Button
                      type="button"
                      variant="outline"
                      size="icon"
                      aria-label={t('settings.parallelToolCalls.decrease')}
                      disabled={Number(maxParallel) <= 1}
                      onClick={() => stepMaxParallel(-1)}
                      className="rounded-md text-muted-foreground"
                    >
                      <Minus className="h-3.5 w-3.5" />
                    </Button>
                    <input
                      type="number"
                      min={1}
                      max={MAX_PARALLEL_TOOL_CALLS}
                      value={maxParallel}
                      aria-label={t('settings.parallelToolCalls')}
                      onChange={(event) => setMaxParallel(event.target.value)}
                      onBlur={() => commitMaxParallel(maxParallel)}
                      onKeyDown={(event) => {
                        if (event.key === 'Enter') event.currentTarget.blur();
                      }}
                      className="h-8 w-16 rounded-md border border-border bg-background text-center text-[13px] outline-none transition-colors [appearance:textfield] focus-visible:border-accent [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
                    />
                    <Button
                      type="button"
                      variant="outline"
                      size="icon"
                      aria-label={t('settings.parallelToolCalls.increase')}
                      disabled={Number(maxParallel) >= MAX_PARALLEL_TOOL_CALLS}
                      onClick={() => stepMaxParallel(1)}
                      className="rounded-md text-muted-foreground"
                    >
                      <Plus className="h-3.5 w-3.5" />
                    </Button>
                  </div>
                </Field>
              </div>
            ) : section === 'appearance' ? (
              <div className="mt-3 min-h-0 flex-1 overflow-y-auto">
                <div className="flex flex-col gap-6">
                  <div className="flex flex-col gap-3">
                    <div className="flex flex-col gap-1">
                      <span className="text-sm">{t('settings.theme')}</span>
                      <span className="text-xs text-muted-foreground">
                        {t('settings.theme.hint')}
                      </span>
                    </div>

                    <div className="flex gap-2">
                      {THEME_OPTIONS.map(({ mode: option, label, Icon }) => (
                        <button
                          key={option}
                          onClick={() => setMode(option)}
                          aria-pressed={mode === option}
                          className={cn(
                            'flex flex-1 cursor-pointer flex-col items-center gap-1.5 rounded-lg border px-2 py-3 text-[13px] transition-colors',
                            mode === option
                              ? 'border-accent bg-item-hover text-accent'
                              : 'border-border text-muted-foreground hover:bg-item-hover hover:text-foreground',
                          )}
                        >
                          <Icon className="h-4 w-4" />
                          {t(label)}
                        </button>
                      ))}
                    </div>
                  </div>

                  <div className="flex flex-col gap-3">
                    <div className="flex flex-col gap-1">
                      <span className="text-sm">{t('settings.zoom')}</span>
                      <span className="text-xs text-muted-foreground">
                        {t('settings.zoom.hint')}
                      </span>
                    </div>

                    <div className="flex gap-2">
                      {ZOOM_LEVELS.map((option) => (
                        <button
                          key={option}
                          onClick={() => setLevel(option)}
                          aria-pressed={level === option}
                          className={cn(
                            'flex flex-1 cursor-pointer items-center justify-center rounded-lg border px-2 py-3 text-[13px] transition-colors',
                            level === option
                              ? 'border-accent bg-item-hover text-accent'
                              : 'border-border text-muted-foreground hover:bg-item-hover hover:text-foreground',
                          )}
                        >
                          {percentOf(option)}
                        </button>
                      ))}
                    </div>
                  </div>
                </div>
              </div>
            ) : section === 'shortcuts' ? (
              <div className="mt-3 min-h-0 flex-1 overflow-y-auto">
                <ShortcutsPanel />
              </div>
            ) : section === 'models' ? (
              <div className="mt-3 flex min-h-0 flex-1 flex-col">
                <ProvidersPanel />
              </div>
            ) : (
              <div className="mt-3 min-h-0 flex-1 overflow-y-auto">
                <p className="m-0 text-sm text-muted-foreground">
                  {t('settings.about.line')}
                </p>
              </div>
            )}
          </div>
        </div>
      </ModalContent>
    </Modal>
  );
});
