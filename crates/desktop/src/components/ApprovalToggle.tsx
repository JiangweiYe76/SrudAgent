import { ShieldCheck, ShieldOff } from 'lucide-react';
import type { ApprovalOptions } from '@/lib/types';
import { cn } from '@/lib/utils';
import { t } from '@/lib/i18n';

interface ApprovalToggleProps {
  approval: ApprovalOptions | null | undefined;
  // Set while a turn runs: the choice applies from the next turn boundary.
  disabled?: boolean;
  onChange?: (ask: boolean) => void;
}

/**
 * Whether a session asks before running a tool that writes or executes.
 *
 * A button rather than a checkbox: it sits in the composer's status row beside
 * the sandbox mode, and its label is the state currently in effect. Renders
 * nothing when the agent offered no approval option.
 */
export function ApprovalToggle({
  approval,
  disabled,
  onChange,
}: ApprovalToggleProps) {
  if (!approval) return null;
  const ask = approval.currentValue;

  return (
    <button
      type="button"
      disabled={disabled}
      aria-pressed={ask}
      title={ask ? t('approval.hintAsk') : t('approval.hintAuto')}
      onClick={() => onChange?.(!ask)}
      className={cn(
        'flex cursor-pointer items-center gap-1.5 rounded-md px-2 py-1 text-[13px] font-normal transition-colors',
        'text-muted-foreground hover:bg-item-hover hover:text-foreground',
        'focus-visible:bg-item-hover focus-visible:outline-none',
        'disabled:pointer-events-none disabled:opacity-50',
      )}
    >
      {ask ? (
        <ShieldCheck className="h-3.5 w-3.5 shrink-0" />
      ) : (
        <ShieldOff className="h-3.5 w-3.5 shrink-0" />
      )}
      <span className="truncate">
        {ask ? t('approval.ask') : t('approval.auto')}
      </span>
    </button>
  );
}
