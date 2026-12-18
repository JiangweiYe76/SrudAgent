// A thrown value, reduced to the shape the error surfaces draw. Everything that
// reports a failure comes through here, so a message reaching a screen has
// already lost the class name and the code prefix its Error carries.
import { RpcFailure } from './acp';
import type { ErrorReport, ErrorSource } from './types';

export function toErrorReport(err: unknown, source: ErrorSource): ErrorReport {
  // RpcFailure writes the code into its message, which is how `-32603:` ends up
  // in front of a sentence that never contained it. The detail is the sentence.
  const failure = err instanceof RpcFailure ? err : null;
  const message = failure
    ? failure.detail
    : err instanceof Error
      ? err.message
      : String(err);

  const report: ErrorReport = { source, message };
  if (failure) report.code = failure.code;
  return report;
}
