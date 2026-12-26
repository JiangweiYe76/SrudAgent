// Domain model: session -> turn -> step.

export type TurnEndReason = 'completed' | 'interrupted' | 'blocked' | 'error';

// One model a session may run on, as the agent offers it.
//
// `value` is the agent's own identifier for it — a `providerId/modelId`
// reference — and is what a switch sends back. `name` is only what to show.
export interface ModelChoice {
  value: string;
  name: string;
}

// The models one provider offers, under that provider's heading.
export interface ModelGroup {
  id: string;
  name: string;
  choices: ModelChoice[];
}

// The model selector a session was handed.
//
// `configId` is the id the agent gave this option. ACP reserves the category
// `model` but not the id, so switching has to name the option the agent
// advertised instead of assuming what it is called.
//
// `currentValue` is the reference the session runs on. It can name something no
// group offers — a provider deleted since the session chose it — and is reported
// as it is rather than replaced, so a session whose model has gone reads as
// exactly that instead of as some other model.
export interface ModelOptions {
  configId: string;
  currentValue: string;
  groups: ModelGroup[];
}

// The thinking levels a model declares, in the agent's canonical vocabulary.
export type ThinkingLevel =
  | 'off'
  | 'minimal'
  | 'low'
  | 'medium'
  | 'high'
  | 'xhigh'
  | 'max';

// Every canonical level, weakest to strongest. The agent sends them in this
// order; this is also the order a form offers them in.
export const THINKING_LEVELS: readonly ThinkingLevel[] = [
  'off',
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
];

// What a model declares about thinking: the level it starts on and the levels
// it offers. Levels are keyed by canonical level and map to the value the
// endpoint receives.
export interface ThinkingConfig {
  default: ThinkingLevel;
  levels: Partial<Record<ThinkingLevel, string>>;
}

// The thinking selector a session was handed.
//
// `currentValue` is the canonical level the session sends, not the endpoint's
// wire value: the mapping belongs to the model that declared it.
export interface ThinkingOptions {
  configId: string;
  currentValue: string;
  choices: ModelChoice[];
}

// The sandbox modes a session may run in.
//
// `currentValue` is the level in effect and `choices` is the set the agent
// advertises. A client shows the set as a selector, and a single entry reads as
// the state it already is.
export interface SandboxModeOptions {
  currentValue: string;
  choices: ModelChoice[];
}

// The mode a new session starts on, and the set a client shows before the agent
// has answered with its own.
export const DEFAULT_SANDBOX_MODE: SandboxModeOptions = {
  currentValue: 'workspace-write',
  choices: [
    { value: 'read-only', name: 'Read only' },
    { value: 'workspace-write', name: 'Workspace write' },
    { value: 'full-access', name: 'Full access' },
  ],
};

// Whether a session asks before running a tool that is not read-only.
//
// `currentValue` true means a gated call waits for the user; false lets it run.
// The agent advertises the choice as an ACP boolean config option.
export interface ApprovalOptions {
  configId: string;
  currentValue: boolean;
}

// The approval choice a new session starts on, and the one a draft carries
// until the agent has answered with its own.
export const DEFAULT_APPROVAL: ApprovalOptions = {
  configId: 'approval',
  currentValue: true,
};

// One file change a tool call made, as ACP's diff content block carries it:
// the text before and after, not a patch. Drawing the comparison is the
// renderer's job.
export interface ToolDiff {
  path: string;
  // Null for a file the call created, which has no text before it.
  oldText: string | null;
  newText: string;
}

// One tool invocation issued by a step's model response.
export interface ToolCall {
  id: string;
  name: string;
  /**
   * The agent's one-line description of the call ("Edit main.rs").
   *
   * Falls back to the name for a call the agent never titled. Rendered in the
   * call's row, where a human reads what happened without opening the JSON.
   */
  title?: string;
  args: string;
  /**
   * Whether the model is still writing this call's arguments.
   *
   * True from the moment the agent names the tool, which is before it has the
   * arguments, until the update that carries them. A call whose arguments are a
   * whole file is most of the wait, and without this the row appears only once
   * there is nothing left to wait for.
   */
  pending: boolean;
  /**
   * The file changes the call reports, when it reports any.
   *
   * Absent for a call that made none and for a tool that cannot say from its
   * arguments alone which text it replaced.
   */
  diffs?: ToolDiff[];
  /**
   * Images the tool returned beside its text, in result order.
   *
   * Kept apart from `result`, which is text: the two arrive as separate content
   * blocks and are drawn differently.
   */
  images?: Attachment[];
  result?: string;
  /**
   * Whether the tool ran and failed.
   *
   * Sent alongside the result rather than inferred from it, because the two
   * arrive in different shapes: a failure is prose, a success is JSON, and which
   * one arrived says nothing about which it was until it is parsed.
   */
  isError?: boolean;
}

// One model sampling request-response pair, plus the tool calls it issued.
export interface Step {
  id: string;
  /**
   * The agent's one-based index of this step within its turn.
   *
   * Absent when an update carries no step identity; such content is grouped by
   * the order its chunks arrived instead.
   */
  backendStep?: number;
  // Reasoning streamed before the answer, when the model exposes it.
  thought?: string;
  assistantText: string;
  toolCalls: ToolCall[];
}

// An image attached to a message: pasted into the composer or restored from
// the log, kept as base64.
export interface Attachment {
  id: string;
  mime: string;
  data: string;
}

// A block the agent wrote to describe the session rather than something the user
// said: where and when the session runs, and what has changed since.
export interface ContextBlock {
  // The opening context, a later change to what it described, or a background
  // job that settled.
  kind: 'context' | 'update' | 'job';
  // The block as the model reads it, tags included.
  text: string;
}

// Why a turn could not finish. The code stays apart from the message so the UI
// can show a mapped headline and keep the raw pair for details.
export interface TurnError {
  code?: number;
  message: string;
}

// What failed. The source decides how a failure is worded and where it belongs
// on screen, so a failure may not be reported under a source other than its
// own.
export type ErrorSource = 'startup' | 'session-load';

// A failure in the one shape the surfaces draw. It carries no headline and no
// styling: which words fit belongs to the source, not to the report.
export interface ErrorReport {
  source: ErrorSource;
  // What could not be done, in the words of whoever refused. Never a class name
  // and never a code prefix, because that is how an Error names itself, not how
  // the cause reads.
  message: string;
  // The JSON-RPC code, when the agent answered with one.
  code?: number;
}

// One user input and the full agent processing it triggers.
export interface Turn {
  id: string;
  userInput: string;
  // Blocks the agent wrote ahead of the input to describe the session, in the
  // order they were recorded. They are not something the user said, so they are
  // rendered as their own cards rather than as input.
  contextBlocks?: ContextBlock[];
  // Images sent with the text above, in the order they were attached.
  images?: Attachment[];
  // Steered messages injected into this turn while it was running. Each is a
  // distinct user message and is rendered as its own bubble, in arrival order,
  // after `userInput` — they are not merged into it.
  steeredInputs?: string[];
  // The agent's own id for this turn, once an update has named it. Set for a
  // turn opened live as soon as its first update arrives, and the only thing
  // that puts a replayed update in the turn it belongs to.
  backendTurnId?: string;
  steps: Step[];
  // Absent while the turn is still running.
  endReason?: TurnEndReason;
  // Why the turn ended with `error`, once one has arrived. Absent on a finished
  // turn, and absent after a reload that carried no error text.
  error?: TurnError;
  createdAt: number;
  endedAt?: number;
}

// The token usage a session has reported, as the latest `usage` update and the
// running totals seen across the session's steps.
export interface UsageState {
  // Tokens currently in the model's context, from the newest report.
  used: number;
  // The configured context window, from the newest report.
  size: number;
  // Sums over every step that reported, for the detail view and the cache rate.
  inputTokens: number;
  outputTokens: number;
  cachedInputTokens: number;
  cacheWriteInputTokens: number;
  reasoningOutputTokens: number;
  // Steps that reported how long their tokens took, and what those spans add up
  // to. A step with no token reports nothing, and is left out of these rather
  // than counted as instant.
  timedSteps: number;
  firstTokenMs: number;
  decodeMs: number;
  // Output produced by the timed steps, so throughput is read from the same
  // steps the time came from.
  timedOutputTokens: number;
}

/** One MCP server's connection state, as the agent reports it. */
export interface McpServerStatus {
  name: string;
  state: 'connecting' | 'ready' | 'failed';
  /** What went wrong, when the server failed. */
  error?: string;
}

/** How far a session's MCP servers have got. */
export interface McpStatus {
  state: 'connecting' | 'ready' | 'failed';
  servers: McpServerStatus[];
}

/** One background job as the session reports it. */
export interface BackgroundJob {
  id: string;
  kind: string;
  label: string;
  status: 'running' | 'completed' | 'failed' | 'killed';
  detail?: string;
  // Set by this client while a stop it asked for is on its way. The agent's
  // own `settled` event clears it by replacing the job with its terminal state.
  stopping?: boolean;
}

export interface Session {
  id: string;
  // The backend session id, once the session exists on the agent. Null until
  // then: clicks alone create neither a backend session nor a workspace
  // directory.
  backendId: string | null;
  // The directory the session works in: a draft holds the one the user chose,
  // when there is one, and a created session holds the one the agent reported.
  // Loadable sessions need it because ACP has the client confirm it.
  cwd: string;
  // Whether the conversation is on screen. False for a session the agent listed
  // but this client has not loaded, so its turns are still to come.
  loaded: boolean;
  // Why this conversation could not be opened, when it could not. Its turns are
  // missing rather than absent, and drawing it as a new chat would say the
  // opposite; the reason stays with the session so it lands where it happened
  // instead of on the whole app.
  loadError?: ErrorReport;
  // The agent's title, from the first message or a user rename. Absent until
  // the agent announces one.
  title: string | null;
  // Which model this conversation runs on. Null for a session the agent offers
  // no choice for — a host that configured no provider — and for one created
  // before the agent listed anything.
  model: ModelOptions | null;
  // Which thinking level this conversation sends. Null when the selected model
  // declares no thinking control.
  thinking?: ThinkingOptions | null;
  // The provider catalog version the two selectors above were read from. A
  // catalog that has moved on since leaves them stale.
  optionsVersion: number;
  // The sandbox mode this conversation runs in. Null for a draft and for a
  // session the agent has not loaded yet.
  sandboxMode?: SandboxModeOptions | null;
  // Whether this conversation asks before running a tool that is not
  // read-only. Null for a session whose agent offered no such option.
  approval?: ApprovalOptions | null;
  // The MCP servers this session runs with, and how far their connections got.
  // Absent until the agent reports them.
  mcpStatus?: McpStatus;
  // Background jobs the agent reported for this session, newest last.
  jobs?: BackgroundJob[];
  turns: Turn[];
  // Token usage, once a step has reported any. Absent for a session whose
  // model has no configured window — the agent sends nothing to show.
  usage?: UsageState;
  // The summary a compaction left in place of the history before it. Absent
  // until the session has been compacted. The turns before it stay on screen;
  // `compactionAfter` says how many of them come first.
  compaction?: string;
  compactionAfter?: number;
  // True while the agent is summarizing this session's history.
  compacting?: boolean;
  // Follow-up messages queued while a turn is running.
  followups?: string[];
  createdAt: number;
  updatedAt: number;
}
