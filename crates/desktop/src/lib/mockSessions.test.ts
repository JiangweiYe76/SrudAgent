// The mock exists so surfaces a healthy agent never produces can be seen. A
// start that never happened is one of them, and this field is what its surface
// reads.
import { describe, expect, it } from 'vitest';
import { mockSessions } from './mockSessions';

describe('mock sessions', () => {
  it('carries the failed start the startup surface reports', () => {
    const { sessions, activeId, startupError } = mockSessions();

    expect(sessions.length).toBeGreaterThan(0);
    expect(activeId).toBe(sessions[0].id);
    expect(startupError?.source).toBe('startup');
    expect(startupError?.message).toContain('spawn srud-agent ENOENT');
    // Nothing can be done about a binary that is not there.
    expect(startupError?.retryable).toBe(false);
  });
});
