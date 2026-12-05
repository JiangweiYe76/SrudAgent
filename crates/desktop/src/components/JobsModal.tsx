import {
  Ban,
  CheckCircle2,
  Loader2,
  Square,
  Terminal,
  TriangleAlert,
} from 'lucide-react';
import { t } from '@/lib/i18n';
import type { BackgroundJob } from '@/lib/types';
import { Button } from '@/components/ui/button';
import { Modal, ModalContent } from '@/components/ui/modal';

interface JobsModalProps {
  jobs?: BackgroundJob[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
  // Asks the agent to stop a running job. Absent when the session offers no
  // way to send the request.
  onStop?: (job: BackgroundJob) => void;
}

const STATUS_LABEL = {
  running: 'jobs.running',
  completed: 'jobs.completed',
  failed: 'jobs.failed',
  killed: 'jobs.killed',
} as const;

// The background jobs this session has started, still running ones first so the
// list opens on what is going on now. The completed ones stay: their result is
// in the conversation, but the command that produced it is still worth reading.
export function JobsModal({
  jobs = [],
  open,
  onOpenChange,
  onStop,
}: JobsModalProps) {
  const ordered = [...jobs].sort((left, right) => rank(left) - rank(right));
  return (
    <Modal open={open} onOpenChange={onOpenChange}>
      <ModalContent title={t('jobs.title')} className="w-[520px]">
        {ordered.length === 0 ? (
          <p className="m-0 px-4 py-6 text-center text-xs text-muted-foreground">
            {t('jobs.empty')}
          </p>
        ) : (
          <ul className="m-0 flex max-h-[min(28rem,60dvh)] list-none flex-col gap-0.5 overflow-y-auto overscroll-contain p-2">
            {ordered.map((job) => (
              <li
                key={job.id}
                className="flex items-start gap-2 rounded-md px-2 py-2 hover:bg-item-hover/60"
              >
                <StatusIcon status={job.status} />
                <div className="min-w-0 flex-1">
                  <div className="flex items-baseline gap-2">
                    <span
                      className="truncate font-mono text-xs"
                      title={job.label}
                    >
                      {job.label}
                    </span>
                    <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
                      {job.id}
                    </span>
                  </div>
                  <div className="mt-0.5 flex min-w-0 gap-2 text-[11px] text-muted-foreground">
                    <span className="shrink-0">
                      {t(STATUS_LABEL[job.status])}
                    </span>
                    <span className="shrink-0">{job.kind}</span>
                    {job.detail && (
                      <span className="truncate" title={job.detail}>
                        {job.detail}
                      </span>
                    )}
                  </div>
                </div>
                {job.status === 'running' && onStop && (
                  <Button
                    variant="outline"
                    className="h-7 shrink-0 px-2 text-xs"
                    disabled={job.stopping}
                    onClick={() => onStop(job)}
                    title={t(job.stopping ? 'jobs.stopping' : 'jobs.stop')}
                  >
                    {job.stopping ? (
                      <Loader2 className="h-3 w-3 animate-spin" aria-hidden />
                    ) : (
                      <Square className="h-3 w-3 fill-current" aria-hidden />
                    )}
                    {t(job.stopping ? 'jobs.stopping' : 'jobs.stop')}
                  </Button>
                )}
              </li>
            ))}
          </ul>
        )}
      </ModalContent>
    </Modal>
  );
}

// Running jobs above the finished ones; the array order inside each group is
// kept, so a group reads oldest first.
function rank(job: BackgroundJob): number {
  return job.status === 'running' ? 0 : 1;
}

function StatusIcon({ status }: { status: BackgroundJob['status'] }) {
  const className = 'mt-0.5 h-3.5 w-3.5 shrink-0';
  switch (status) {
    case 'running':
      return (
        <Loader2
          className={`${className} animate-spin text-muted-foreground`}
          aria-hidden
        />
      );
    case 'completed':
      return (
        <CheckCircle2
          className={`${className} text-muted-foreground`}
          aria-hidden
        />
      );
    case 'failed':
      return (
        <TriangleAlert
          className={`${className} text-destructive`}
          aria-hidden
        />
      );
    case 'killed':
      return (
        <Ban className={`${className} text-muted-foreground`} aria-hidden />
      );
    default:
      return <Terminal className={className} aria-hidden />;
  }
}
