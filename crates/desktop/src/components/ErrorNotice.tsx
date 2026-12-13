// The one way a failure is drawn, wherever it is drawn. The words arrive
// already chosen: which words fit belongs to the failure's source, and this
// only knows how to show them.
import { TriangleAlert } from 'lucide-react';
import { Modal, ModalContent, ModalTrigger } from '@/components/ui/modal';
import { t } from '@/lib/i18n';
import type { ErrorReport } from '@/lib/types';

export interface ErrorAction {
  label: string;
  onSelect: () => void;
}

// `notice` sits in the flow of what it interrupted, one line tall. `card` takes
// the place of what could not be shown at all, and is the only layout that
// states the message itself, because there is nothing else on screen to read.
export function ErrorNotice({
  title,
  report,
  actions = [],
  layout = 'notice',
}: {
  title: string;
  report: ErrorReport;
  actions?: ErrorAction[];
  layout?: 'notice' | 'card';
}) {
  const controls = (
    <span className="flex shrink-0 items-center gap-3">
      {actions.map((action) => (
        <button
          key={action.label}
          type="button"
          onClick={action.onSelect}
          className="cursor-pointer text-[12px] text-muted-foreground transition-colors hover:text-foreground hover:underline"
        >
          {action.label}
        </button>
      ))}
      <Details report={report} />
    </span>
  );

  if (layout === 'card') {
    return (
      <div
        role="alert"
        className="flex w-[min(520px,100%)] flex-col gap-3 rounded-lg border border-border bg-destructive/5 px-4 py-3.5"
      >
        <div className="flex items-start gap-2">
          <TriangleAlert className="mt-px h-4 w-4 shrink-0 text-destructive" />
          <span className="text-[13px] leading-normal text-foreground">
            {title}
          </span>
        </div>
        <p className="m-0 text-xs break-words whitespace-pre-wrap text-muted-foreground select-text">
          {report.message}
        </p>
        <div className="flex justify-end">{controls}</div>
      </div>
    );
  }

  return (
    <div
      role="alert"
      className="flex flex-wrap items-center gap-x-2 gap-y-1 rounded-lg border border-border px-3.5 py-2.5 text-[13px] leading-normal"
    >
      <TriangleAlert className="h-3.5 w-3.5 shrink-0 text-destructive" />
      <span className="text-foreground">{title}</span>
      <span className="ml-auto">{controls}</span>
    </div>
  );
}

// The message is the only place the whole of a refusal survives: the line a
// surface shows is a headline, so what it was built from stays selectable here.
function Details({ report }: { report: ErrorReport }) {
  return (
    <Modal>
      <ModalTrigger asChild>
        <button
          type="button"
          className="cursor-pointer text-[12px] text-muted-foreground transition-colors hover:text-foreground hover:underline"
        >
          {t('error.details')}
        </button>
      </ModalTrigger>
      <ModalContent
        title={t('error.detailsTitle')}
        className="max-h-[80vh] w-[min(560px,90vw)]"
      >
        <div className="min-h-0 flex-1 overflow-y-auto p-4">
          <dl className="m-0 grid grid-cols-[auto_1fr] gap-x-3 gap-y-2 text-xs">
            {report.code !== undefined && (
              <>
                <dt className="text-muted-foreground">{t('error.code')}</dt>
                <dd className="m-0 font-mono select-text">{report.code}</dd>
              </>
            )}
            <dt className="text-muted-foreground">{t('error.message')}</dt>
            <dd className="m-0 font-mono break-words whitespace-pre-wrap select-text">
              {report.message}
            </dd>
          </dl>
        </div>
      </ModalContent>
    </Modal>
  );
}
