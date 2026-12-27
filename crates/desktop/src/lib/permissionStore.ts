import { create } from 'zustand';
import { rpcRespond, type Json, type RequestId } from './acp';

/** One choice the agent offered for a permission request. */
export interface PermissionOption {
  optionId: string;
  name: string;
  kind: string;
}

/** The tool call a permission request is about. */
export interface PermissionToolCall {
  toolCallId?: string;
  title?: string;
  name?: string;
  rawInput?: unknown;
}

/** A `session/request_permission` the agent is waiting on. */
export interface PermissionPrompt {
  id: RequestId;
  sessionId: string;
  toolCall: PermissionToolCall;
  options: PermissionOption[];
}

interface PermissionState {
  prompts: PermissionPrompt[];
  /** Adds a request from the agent to the queue. */
  ask: (prompt: PermissionPrompt) => void;
  /** Answers one waiting request; `null` cancels it. */
  answer: (id: RequestId, optionId: string | null) => void;
  /** Cancels every request a session has waiting. */
  cancelSession: (sessionId: string) => void;
  /** Drops a session's requests without answering them. */
  clearSession: (sessionId: string) => void;
  /** Cancels every waiting request. */
  cancelAll: () => void;
}

function isJson(value: unknown): value is Json {
  return typeof value === 'object' && value !== null;
}

/** Reads a request's params, or null when they are not one this client shows. */
export function permissionPromptOf(
  id: RequestId,
  params: Json,
): PermissionPrompt | null {
  const sessionId = params.sessionId;
  const toolCall = params.toolCall;
  const raw = params.options;
  if (typeof sessionId !== 'string' || !isJson(toolCall)) return null;
  const options: PermissionOption[] = Array.isArray(raw)
    ? raw.flatMap((entry) => {
        if (!isJson(entry) || typeof entry.optionId !== 'string') return [];
        return [
          {
            optionId: entry.optionId,
            name: typeof entry.name === 'string' ? entry.name : entry.optionId,
            kind: typeof entry.kind === 'string' ? entry.kind : '',
          },
        ];
      })
    : [];
  if (options.length === 0) return null;
  return {
    id,
    sessionId,
    toolCall: {
      toolCallId:
        typeof toolCall.toolCallId === 'string'
          ? toolCall.toolCallId
          : undefined,
      title: typeof toolCall.title === 'string' ? toolCall.title : undefined,
      name: typeof toolCall.name === 'string' ? toolCall.name : undefined,
      rawInput: toolCall.rawInput,
    },
    options,
  };
}

function send(id: RequestId, optionId: string | null): void {
  const result: Json =
    optionId === null
      ? { outcome: { outcome: 'cancelled' } }
      : { outcome: { outcome: 'selected', optionId } };
  // A failed reply means the agent no longer has this request — the turn was
  // stopped or the connection replaced it — so there is nothing left to settle.
  void rpcRespond(id, result).catch(() => {});
}

export const usePermissionStore = create<PermissionState>((set, get) => ({
  prompts: [],

  ask: (prompt) => set((state) => ({ prompts: [...state.prompts, prompt] })),

  answer: (id, optionId) => {
    const { prompts } = get();
    if (!prompts.some((prompt) => prompt.id === id)) return;
    set({ prompts: prompts.filter((prompt) => prompt.id !== id) });
    send(id, optionId);
  },

  cancelSession: (sessionId) => {
    const { prompts } = get();
    const dropped = prompts.filter((prompt) => prompt.sessionId === sessionId);
    if (dropped.length === 0) return;
    set({
      prompts: prompts.filter((prompt) => prompt.sessionId !== sessionId),
    });
    for (const prompt of dropped) send(prompt.id, null);
  },

  clearSession: (sessionId) => {
    const { prompts } = get();
    const rest = prompts.filter((prompt) => prompt.sessionId !== sessionId);
    if (rest.length !== prompts.length) set({ prompts: rest });
  },

  cancelAll: () => {
    const { prompts } = get();
    if (prompts.length === 0) return;
    set({ prompts: [] });
    for (const prompt of prompts) send(prompt.id, null);
  },
}));
