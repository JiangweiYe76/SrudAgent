import type {
  Attachment,
  ContextBlock,
  ToolCall,
  ToolDiff,
  TurnEndReason,
} from '../types';
import type { Json } from '../acp';
import { uid } from './ids';

// ACP stop reasons mapped onto the UI's turn-end vocabulary.
export function mapStopReason(reason: string): TurnEndReason {
  if (reason === 'cancelled') return 'interrupted';
  if (reason === 'blocked') return 'blocked';
  return 'completed';
}

export function textOf(block: unknown): string | null {
  const b = block as Json | undefined;
  if (b && b.type === 'text' && typeof b.text === 'string') return b.text;
  return null;
}

export function imageOf(block: unknown): Attachment | null {
  const b = block as Json | undefined;
  if (
    b &&
    b.type === 'image' &&
    typeof b.data === 'string' &&
    typeof b.mimeType === 'string'
  ) {
    return { id: uid('img'), mime: b.mimeType, data: b.data };
  }
  return null;
}

// The result text of a tool_call_update: content blocks first, raw output
// as a fallback.
export function resultOf(update: Json): string {
  const items = update.content as Json[] | undefined;
  if (Array.isArray(items)) {
    const text = items
      .map((item) => textOf(item) ?? textOf(item?.content))
      .filter((s): s is string => s !== null)
      .join('\n');
    if (text) return text;
  }
  return update.rawOutput === undefined ? '' : JSON.stringify(update.rawOutput);
}

// The images a tool_call_update reports, in result order.
//
// ACP wraps each content block in a `content` entry, so a block is read flat
// as well as nested. Returns null when the update carries no content
// collection at all: absent means "leave what is there", an empty list means
// "the call reports no images".
export function imagesOf(update: Json): Attachment[] | null {
  const items = update.content as Json[] | undefined;
  if (!Array.isArray(items)) return null;
  return items
    .map(
      (item) => imageOf(item) ?? imageOf((item as Json | undefined)?.content),
    )
    .filter((image): image is Attachment => image !== null);
}

// The file changes a tool call reports from its content blocks.
//
// Returns null when the update carries no content collection at all: ACP
// updates replace collections rather than extend them, so absent means "leave
// what is there" while an empty list means "the call reports no changes".
export function diffsOf(update: Json): ToolDiff[] | null {
  const items = update.content as Json[] | undefined;
  if (!Array.isArray(items)) return null;
  return items
    .filter((item) => (item as Json | undefined)?.type === 'diff')
    .map((item) => {
      const block = item as Json;
      return {
        path: String(block.path ?? ''),
        oldText: typeof block.oldText === 'string' ? block.oldText : null,
        newText: String(block.newText ?? ''),
      };
    });
}

// Whether a tool call is still being written out by the model.
//
// ACP's `pending` is documented as a call whose input is streaming, and it is the
// default, so an agent that leaves it unset is saying the same thing by saying
// nothing — which is what SrudAgent's own announcement does.
//
// An unset status is read as pending only when there is no input either. A call
// that arrived whole without a status has plainly stopped waiting for its
// arguments, and treating it as pending would put the waiting mark over a
// complete one.
export function isPending(update: Json): boolean {
  const status = update.status;
  if (status === 'pending') return true;
  if (status !== undefined) return false;
  return update.rawInput === undefined;
}

// The parts of a call a `tool_call` update describes.
//
// A call arrives as an announcement with a name and no input, and the input comes
// later — either as an update or, from a replayed log, in the same update. Which
// is why `args` is empty rather than absent for one that has none yet.
export function toolCallFields(update: Json, id: string): ToolCall {
  const name = String(update.name ?? update.title ?? 'tool');
  const call: ToolCall = {
    id,
    name,
    title: typeof update.title === 'string' ? update.title : name,
    args: update.rawInput === undefined ? '' : JSON.stringify(update.rawInput),
    pending: isPending(update),
  };
  // Set only when the update carries content, so a call described further by a
  // content-less update keeps the diffs it already reported.
  const diffs = diffsOf(update);
  if (diffs) call.diffs = diffs;
  return call;
}

// The `_meta.srud` an update carries, if any.
export function srudMeta(params: Json): Json {
  const meta = params._meta as Json | undefined;
  return (meta?.srud as Json | undefined) ?? meta ?? {};
}

/**
 * The step an update belongs to, when the agent numbers its steps.
 */
export function stepIndexOf(params: Json): number | null {
  const step = srudMeta(params).stepIndex;
  return typeof step === 'number' && Number.isInteger(step) && step > 0
    ? step
    : null;
}

// The turn an update belongs to, when it says.
export function turnIdOf(params: Json): string | null {
  const id = srudMeta(params).turnId;
  return typeof id === 'string' ? id : null;
}

// The tags the agent opens one of its own context blocks with. They arrive as
// user messages because that is what they are in history; the tag is what tells
// them apart from something the user typed.
const CONTEXT_OPEN = '<env-context>';
const CONTEXT_UPDATE_OPEN = '<env-context-update>';
const JOB_RESULT_OPEN = '<job-result>';

// Which context block a user message is, when it is one.
export function contextKindOf(text: string): ContextBlock['kind'] | null {
  if (text.startsWith(CONTEXT_OPEN)) return 'context';
  if (text.startsWith(CONTEXT_UPDATE_OPEN)) return 'update';
  if (text.startsWith(JOB_RESULT_OPEN)) return 'job';
  return null;
}

// The number an update was assigned in its session's stream, when the agent
// numbers it. Absent means the agent does not number updates, and then nothing
// can be said about what was missed.
export function seqOf(params: Json): number | null {
  const seq = srudMeta(params).seq;
  return typeof seq === 'number' && Number.isInteger(seq) && seq > 0
    ? seq
    : null;
}

// The turn an update says was discarded, when it says so. A discard rides on an
// otherwise empty `session_info_update`, because ACP has no update that takes a
// turn back.
export function discardedTurn(params: Json): string | null {
  const id = srudMeta(params).turnDiscarded;
  return typeof id === 'string' ? id : null;
}
