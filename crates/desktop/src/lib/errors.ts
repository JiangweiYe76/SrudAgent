// A thrown value, reduced to the shape the error surfaces draw. Everything that
// reports a failure comes through here, so a message reaching a screen has
// already lost the class name and the code prefix its Error carries.
import { RpcFailure } from './acp';
import { t } from './i18n';
import type { ErrorReport, ErrorSource } from './types';

// Failures another attempt cannot change: the spawn looked where the binary
// should be and it was not there, or the OS refuses to run it. Everything else
// can plausibly end differently next time — a port that was taken, a handshake
// that timed out, an agent that was not up yet.
const UNCHANGEABLE = new Set(['ENOENT', 'EACCES', 'EPERM']);

// A refusal that reads like a moment rather than a verdict. A log that failed to
// parse stays unparsable, but one held open by another run does not.
const TRANSIENT =
  /timeout|timed out|network|econnreset|econnrefused|busy|locked/i;

function errnoOf(err: unknown): string {
  const code = (err as { code?: unknown } | null)?.code;
  return typeof code === 'string' ? code : '';
}

function isRetryable(
  err: unknown,
  source: ErrorSource,
  message: string,
): boolean | undefined {
  switch (source) {
    case 'startup':
      return !UNCHANGEABLE.has(errnoOf(err));
    case 'session-load':
      return TRANSIENT.test(message);
    // The same prompt sent again is a different draw at whatever refused it.
    case 'turn':
      return true;
    // Repeating the attempt is the user clicking the same control again, so a
    // button offering it would be the control they already have.
    case 'operation':
      return undefined;
  }
}

export function toErrorReport(err: unknown, source: ErrorSource): ErrorReport {
  // RpcFailure writes the code into its message, which is how `-32603:` ends up
  // in front of a sentence that never contained it. The detail is the sentence.
  const failure = err instanceof RpcFailure ? err : null;
  const message = failure
    ? failure.detail
    : err instanceof Error
      ? err.message
      : String(err);
  const retryable = isRetryable(err, source, message);

  const report: ErrorReport = { source, message };
  if (failure) report.code = failure.code;
  if (retryable !== undefined) report.retryable = retryable;
  return report;
}

// What the startup surface calls the failure. A start fails before there is an
// HTTP status or a JSON-RPC code to read a cause out of, so the words available
// are about the machine: a program that is not where the spawn looked, one the
// system refuses to run, or a start that failed for its own reason.
export function startupTitle(report: ErrorReport): string {
  const message = report.message.toLowerCase();
  if (/enoent|not found|no such file/.test(message)) {
    return t('error.startupMissing');
  }
  if (/eacces|eperm|permission|denied/.test(message)) {
    return t('error.startupPermission');
  }
  return t('error.startupFailed');
}
