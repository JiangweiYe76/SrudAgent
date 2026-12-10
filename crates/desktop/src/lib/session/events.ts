import type { Json } from '../acp';
import type { BackgroundJob, McpStatus } from '../types';

import { useSessionStore } from '../sessionStore';

// MCP status that arrived before the session it names was in the store.
//
// `session/new` starts its servers before it answers, so their status can reach
// the window while the request that creates the session is still in flight.
// These are applied when the backend id is linked; the cap keeps a session
// deleted before that from holding memory.
const pendingMcpStatus = new Map<string, McpStatus>();
const MAX_PENDING_MCP_STATUS = 64;

function isMcpConnectionState(value: unknown): value is McpStatus['state'] {
  return value === 'connecting' || value === 'ready' || value === 'failed';
}

function parseMcpStatus(params: Json): McpStatus | null {
  if (!isMcpConnectionState(params.state)) return null;
  const servers = Array.isArray(params.servers)
    ? params.servers.flatMap((entry) => {
        const server = entry as Json | undefined;
        const name = server?.name;
        const state = server?.state;
        if (typeof name !== 'string' || !isMcpConnectionState(state)) return [];
        const error =
          typeof server?.error === 'string' ? server.error : undefined;
        return [{ name, state, ...(error ? { error } : {}) }];
      })
    : [];
  return { state: params.state, servers };
}

export function applyMcpStatus(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  const status = parseMcpStatus(params);
  if (!backendId || !status) return;
  const known = useSessionStore
    .getState()
    .sessions.some((session) => session.backendId === backendId);
  if (!known) {
    if (pendingMcpStatus.size >= MAX_PENDING_MCP_STATUS)
      pendingMcpStatus.clear();
    pendingMcpStatus.set(backendId, status);
    return;
  }
  pendingMcpStatus.delete(backendId);
  useSessionStore.setState((s) => ({
    sessions: s.sessions.map((session) =>
      session.backendId === backendId
        ? { ...session, mcpStatus: status }
        : session,
    ),
  }));
}

function parseJob(value: Json | undefined): BackgroundJob | null {
  if (!value) return null;
  const status = value.status;
  if (
    status !== 'running' &&
    status !== 'completed' &&
    status !== 'failed' &&
    status !== 'killed'
  )
    return null;
  return {
    id: String(value.id ?? ''),
    kind: String(value.kind ?? ''),
    label: String(value.label ?? ''),
    status,
    ...(typeof value.detail === 'string' ? { detail: value.detail } : {}),
  };
}

export function applyJobUpdate(params: Json) {
  const backendId =
    typeof params.sessionId === 'string' ? params.sessionId : '';
  if (!backendId) return;
  const event = typeof params.event === 'string' ? params.event : '';
  const job = parseJob(params.job as Json | undefined);
  const removed = typeof params.jobId === 'string' ? params.jobId : null;

  useSessionStore.setState((s) => {
    let changed = false;
    const sessions = s.sessions.map((session) => {
      if (session.backendId !== backendId) return session;
      const jobs = session.jobs ?? [];
      if (event === 'removed') {
        if (removed === null) return session;
        const next = jobs.filter((entry) => entry.id !== removed);
        if (next.length === jobs.length) return session;
        changed = true;
        return { ...session, jobs: next };
      }
      if (!job) return session;
      const index = jobs.findIndex((entry) => entry.id === job.id);
      changed = true;
      return {
        ...session,
        jobs:
          index === -1
            ? [...jobs, job].slice(-20)
            : jobs.map((entry) => (entry.id === job.id ? job : entry)),
      };
    });
    return changed ? { sessions } : s;
  });
}

export function takePendingMcpStatus(backendId: string): McpStatus | undefined {
  const status = pendingMcpStatus.get(backendId);
  pendingMcpStatus.delete(backendId);
  return status;
}

export function forgetPendingMcpStatus(backendId: string) {
  pendingMcpStatus.delete(backendId);
}
