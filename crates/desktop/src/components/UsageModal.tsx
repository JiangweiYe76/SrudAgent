import { Loader2 } from 'lucide-react';
import { t } from '@/lib/i18n';
import type { UsageState } from '@/lib/types';
import { Button } from '@/components/ui/button';
import { Modal, ModalContent } from '@/components/ui/modal';

interface UsageModalProps {
  usage: UsageState;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  // True while a turn runs: a compaction is refused beside one.
  busy?: boolean;
  // True while the agent is summarizing this session's history.
  compacting?: boolean;
  // Replaces the history with a summary of it, so later turns run in a smaller
  // context. Absent when the session offers no such action.
  onCompact?: () => void;
}

// The full picture behind the ring: how much of the window is in use, how
// much of the input the cache served, and every accumulated count.
export function UsageModal({
  usage,
  open,
  onOpenChange,
  busy = false,
  compacting = false,
  onCompact,
}: UsageModalProps) {
  const contextPct =
    usage.size > 0 ? Math.round((usage.used / usage.size) * 100) : 0;
  const cachePct =
    usage.inputTokens > 0
      ? Math.round((usage.cachedInputTokens / usage.inputTokens) * 100)
      : null;
  // Averages over the steps that timed their tokens, so a slow first token and
  // the rate afterwards are read from the same steps they happened in.
  const avgFirstToken =
    usage.timedSteps > 0 ? usage.firstTokenMs / usage.timedSteps : null;
  const throughput =
    usage.decodeMs > 0
      ? (usage.timedOutputTokens * 1000) / usage.decodeMs
      : null;
  const rows: [string, string][] = [
    [t('usage.input'), usage.inputTokens.toLocaleString()],
    [t('usage.output'), usage.outputTokens.toLocaleString()],
    [t('usage.cached'), usage.cachedInputTokens.toLocaleString()],
    [t('usage.cacheWrite'), usage.cacheWriteInputTokens.toLocaleString()],
    [t('usage.reasoning'), usage.reasoningOutputTokens.toLocaleString()],
  ];
  if (avgFirstToken !== null) {
    rows.push([
      t('usage.avgFirstToken'),
      `${(avgFirstToken / 1000).toFixed(2)}s`,
    ]);
  }
  if (throughput !== null) {
    rows.push([t('usage.throughput'), `${Math.round(throughput)} tok/s`]);
  }
  return (
    <Modal open={open} onOpenChange={onOpenChange}>
      <ModalContent title={t('usage.title')} className="w-[360px]">
        <div className="flex flex-col p-4">
          <div className="grid grid-cols-2 gap-3">
            <Stat
              label={t('usage.context')}
              value={`${contextPct}%`}
              detail={`${usage.used.toLocaleString()} / ${usage.size.toLocaleString()}`}
            />
            <Stat
              label={t('usage.cacheHit')}
              value={cachePct === null ? '—' : `${cachePct}%`}
              detail={
                cachePct === null
                  ? undefined
                  : `${usage.cachedInputTokens.toLocaleString()} / ${usage.inputTokens.toLocaleString()}`
              }
            />
          </div>
          <div className="mt-3 flex flex-col">
            {rows.map(([label, value]) => (
              <div
                key={label}
                className="flex items-center justify-between border-b border-border/60 py-1.5 text-xs last:border-none"
              >
                <span className="text-muted-foreground">{label}</span>
                <span className="tabular-nums">{value}</span>
              </div>
            ))}
          </div>
          <p className="m-0 mt-3 text-[11px] text-muted-foreground">
            {t('usage.note')}
          </p>
          {onCompact && (
            <Button
              variant="outline"
              className="mt-3 self-start"
              disabled={busy || compacting}
              onClick={onCompact}
            >
              {compacting && (
                <Loader2 className="h-3.5 w-3.5 animate-spin" aria-hidden />
              )}
              {t(compacting ? 'usage.compacting' : 'usage.compact')}
            </Button>
          )}
        </div>
      </ModalContent>
    </Modal>
  );
}

function Stat({
  label,
  value,
  detail,
}: {
  label: string;
  value: string;
  detail?: string;
}) {
  return (
    <div className="flex flex-col gap-0.5 rounded-lg bg-item-hover/50 px-3 py-2">
      <span className="text-[11px] text-muted-foreground">{label}</span>
      <span className="text-lg font-semibold tabular-nums">{value}</span>
      {detail && (
        <span className="text-[11px] text-muted-foreground tabular-nums">
          {detail}
        </span>
      )}
    </div>
  );
}
