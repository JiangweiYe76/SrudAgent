// The mock exists so surfaces a healthy agent never produces can be seen: a
// start that never happened, and a conversation the agent lists but will not
// hand over. Each carries the failure its own surface reads.
import { describe, expect, it } from 'vitest';
import { mockSessions } from './mockSessions';

describe('mock sessions', () => {
  it('carries the failed start the startup surface reports', () => {
    const { startupError } = mockSessions();

    expect(startupError?.source).toBe('startup');
    expect(startupError?.message).toContain('spawn srud-agent ENOENT');
    // Nothing can be done about a binary that is not there.
    expect(startupError?.retryable).toBe(false);
  });

  it('opens on a conversation whose history did not arrive', () => {
    const { sessions, activeId } = mockSessions();

    expect(activeId).toBe(sessions[0].id);
    expect(sessions[0].loadError?.source).toBe('session-load');
    expect(sessions[0].loadError?.message).toContain(
      'failed to read the session log',
    );
    expect(sessions[0].turns).toEqual([]);
  });
});
