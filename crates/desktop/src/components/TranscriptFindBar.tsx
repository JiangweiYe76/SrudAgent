import {
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  type Ref,
} from 'react';
import {
  Brain,
  ChevronDown,
  ChevronUp,
  Search,
  Wrench,
  X,
  type LucideIcon,
} from 'lucide-react';
import { t } from '@/lib/i18n';
import { cn } from '@/lib/utils';

/** What a host can ask the bar to do. */
export interface TranscriptFindBarHandle {
  /** Puts the caret in the query and selects what is there. */
  focus: () => void;
}

interface TranscriptFindBarProps {
  query: string;
  /** Whether reasoning takes part in the search. */
  includeThought: boolean;
  /** Whether tool calls take part: their titles and arguments. */
  includeTools: boolean;
  matchCount: number;
  /** Index of the match being visited, or -1 when there is none. */
  currentIndex: number;
  onQueryChange: (query: string) => void;
  onToggleThought: () => void;
  onToggleTools: () => void;
  onNavigate: (delta: 1 | -1) => void;
  onClose: () => void;
  ref?: Ref<TranscriptFindBarHandle>;
}

// A button carrying only an icon: the title and label say what it does, and the
// pressed state is what marks a toggle as on.
function IconButton({
  icon: Icon,
  label,
  onClick,
  pressed,
  disabled,
}: {
  icon: LucideIcon;
  label: string;
  onClick: () => void;
  pressed?: boolean;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      title={label}
      aria-label={label}
      aria-pressed={pressed}
      disabled={disabled}
      className={cn(
        'flex cursor-pointer items-center rounded p-1 transition-colors hover:bg-item-hover',
        pressed ? 'text-accent' : 'text-muted-foreground hover:text-foreground',
        disabled && 'cursor-default opacity-40 hover:bg-transparent',
      )}
    >
      <Icon className="h-3.5 w-3.5" />
    </button>
  );
}

/**
 * The in-conversation find bar.
 *
 * It is chrome over the transcript rather than part of it: the list owns what is
 * on screen, so the bar only reports what to look for and which match was asked
 * for.
 */
export function TranscriptFindBar({
  query,
  includeThought,
  includeTools,
  matchCount,
  currentIndex,
  onQueryChange,
  onToggleThought,
  onToggleTools,
  onNavigate,
  onClose,
  ref,
}: TranscriptFindBarProps) {
  const inputRef = useRef<HTMLInputElement>(null);

  const focus = useCallback(() => {
    inputRef.current?.focus();
    inputRef.current?.select();
  }, []);

  useImperativeHandle(ref, () => ({ focus }), [focus]);

  // Opening the bar is the user asking to type a query, so the caret belongs in
  // the field from the first frame.
  useEffect(() => {
    focus();
  }, [focus]);

  const step = (delta: 1 | -1) => {
    onNavigate(delta);
    focus();
  };

  const trimmed = query.trim();
  const counter = !trimmed
    ? ''
    : matchCount === 0
      ? '0/0'
      : `${currentIndex + 1}/${matchCount}`;

  return (
    <div
      className="absolute top-5 right-5 z-20 flex w-[420px] max-w-[calc(100%-2.5rem)] items-center gap-1 rounded-lg border border-border bg-background px-2 py-1.5"
      role="search"
    >
      <Search className="ml-1 h-3.5 w-3.5 shrink-0 text-muted-foreground" />
      <input
        ref={inputRef}
        value={query}
        onChange={(event) => onQueryChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === 'Escape') {
            event.preventDefault();
            // The bar owns this Escape while it is open: nothing behind it
            // should close as well.
            event.stopPropagation();
            onClose();
            return;
          }
          if (event.key !== 'Enter') return;
          // Committing an IME composition with Enter must not also step through
          // matches — the reader is still typing the query.
          const native = event.nativeEvent;
          if (native.isComposing || native.keyCode === 229) return;
          event.preventDefault();
          step(event.shiftKey ? -1 : 1);
        }}
        placeholder={t('find.placeholder')}
        aria-label={t('find.placeholder')}
        className="min-w-0 flex-1 bg-transparent px-1 py-0.5 text-[13px] text-foreground outline-none placeholder:text-muted-foreground"
      />
      <span
        className="w-12 shrink-0 text-center font-mono text-[11px] text-muted-foreground"
        aria-live="polite"
      >
        {counter}
      </span>
      <IconButton
        icon={Brain}
        label={t('find.thought')}
        pressed={includeThought}
        onClick={() => {
          onToggleThought();
          focus();
        }}
      />
      <IconButton
        icon={Wrench}
        label={t('find.tools')}
        pressed={includeTools}
        onClick={() => {
          onToggleTools();
          focus();
        }}
      />
      <IconButton
        icon={ChevronUp}
        label={t('find.previous')}
        onClick={() => step(-1)}
        disabled={matchCount === 0}
      />
      <IconButton
        icon={ChevronDown}
        label={t('find.next')}
        onClick={() => step(1)}
        disabled={matchCount === 0}
      />
      <IconButton icon={X} label={t('find.close')} onClick={onClose} />
    </div>
  );
}
