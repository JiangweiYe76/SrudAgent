// The mock exists so surfaces a healthy agent never produces can be seen. The
// app-level error banner is one of them, and this field is its only cause.
import { describe, expect, it } from 'vitest';
import { mockSessions } from './mockSessions';

describe('mock sessions', () => {
  it('carries the failure the app-level banner reports', () => {
    const { sessions, activeId, initError } = mockSessions();

    expect(sessions.length).toBeGreaterThan(0);
    expect(activeId).toBe(sessions[0].id);
    expect(initError).toContain('failed to read the session log');
  });
});
