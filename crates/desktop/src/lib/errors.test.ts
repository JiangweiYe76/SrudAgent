// A thrown value is reduced to the one shape the surfaces draw: the agent's own
// sentence, the code kept apart from it, and the source that asked.
import { describe, expect, it } from 'vitest';
import { toErrorReport } from './errors';
import { RpcFailure } from './acp';

describe('toErrorReport', () => {
  it('keeps the detail of an RPC refusal without its code prefix', () => {
    const report = toErrorReport(
      new RpcFailure(-32603, 'cannot load the session: no session record'),
      'session-load',
    );

    expect(report).toEqual({
      source: 'session-load',
      message: 'cannot load the session: no session record',
      code: -32603,
    });
  });

  it('reads the message of an ordinary Error', () => {
    const report = toErrorReport(
      new Error('the agent did not answer'),
      'startup',
    );

    expect(report).toEqual({
      source: 'startup',
      message: 'the agent did not answer',
    });
  });

  it('falls back to the string form for anything else', () => {
    expect(toErrorReport('refused', 'startup')).toEqual({
      source: 'startup',
      message: 'refused',
    });
  });
});
