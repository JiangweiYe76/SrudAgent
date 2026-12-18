// The failures that take the place of what could not be shown, stated once: one
// frame, one row per cause. Closing is not among the things a row can do —
// there is nothing under the frame to get back to.
import { ErrorNotice, type ErrorAction } from './ErrorNotice';
import type { ErrorReport } from '@/lib/types';

export interface ErrorRow {
  key: string;
  report: ErrorReport;
  title: string;
  actions: ErrorAction[];
}

export function ErrorPanel({ rows }: { rows: ErrorRow[] }) {
  return (
    // Centred while the rows fit, scrolling from the top once they do not:
    // `justify-center` alone would put the first row out of reach on overflow.
    <div className="flex min-h-0 flex-1 flex-col items-center overflow-y-auto p-6">
      <div className="my-auto w-[min(520px,100%)] shrink-0 divide-y divide-border rounded-lg border border-border bg-destructive/5">
        {rows.map((row) => (
          <ErrorNotice
            key={row.key}
            title={row.title}
            report={row.report}
            actions={row.actions}
            showMessage
          />
        ))}
      </div>
    </div>
  );
}
