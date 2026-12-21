import {
  Fragment,
  memo,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
  type Ref,
} from 'react';
import {
  Brain,
  Check,
  ChevronDown,
  Copy,
  Info,
  Loader2,
  RotateCcw,
  Terminal,
  Wrench,
} from 'lucide-react';
import type {
  Attachment,
  ContextBlock,
  Step,
  ToolCall,
  Turn,
} from '@/lib/types';
import type { TranscriptMatch } from '@/lib/transcriptSearch';
import {
  clearFindHighlights,
  findRangesInElement,
  paintFindHighlights,
} from '@/lib/transcriptFindDom';
import { t } from '@/lib/i18n';
import { imageSrc } from '@/lib/images';
import { Markdown } from '@/components/MarkdownLazy';
import { MarkdownImageBase } from '@/components/markdownImageBase';
import { JsonBlock } from '@/components/JsonBlock';
import { DiffBlock } from '@/components/DiffBlock';
import { TurnErrorNotice } from '@/components/TurnErrorNotice';
import { MessageContextMenu } from '@/components/MessageContextMenu';
import { ImagePreview } from '@/components/ImagePreview';
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible';

interface MessageListProps {
  // The directory this session works in, which an answer's relative image
  // paths resolve against.
  //
  // Absent while a session has not been created yet: there is no directory to
  // resolve against then, and only remote or inline images render.
  cwd?: string;
  turns: Turn[];
  // The summary a compaction left in place of the history before it, how many
  // turns come before it, and whether it is still being written. Those turns
  // stay visible; the summary marks where the model stopped reading them.
  compaction?: { summary: string; afterTurns: number; streaming: boolean };
  // True while a session's log is being replayed into the store, which is what
  // tells an empty conversation apart from one that has not arrived yet.
  reopening: boolean;
  // Room kept under the last message for the composer, which floats over the
  // list. Measured from the composer itself: queued messages make it taller
  // than any fixed padding would leave room for.
  bottomInset?: number;
  // Asks the model again for a finished turn, in that turn's place. The viewer
  // offers it on the last turn only: the turn after a discard begins again in
  // the slot the discarded one held, so there is never an older answer underneath
  // to keep.
  onRegenerate?: (turn: Turn) => void;
  // Whether the reader is following the bottom, reported as that changes. The
  // control that offers to bring them back sits with the composer, which cannot
  // see how far the transcript has been scrolled.
  onFollowingChange?: (following: boolean) => void;
  // React 19 passes a function component its ref as a prop. Only this pane can
  // scroll the transcript, so it offers the way back through here rather than
  // by reaching into its DOM.
  ref?: Ref<MessageListHandle>;
  // The match the reader asked for, the full list it came from and the query
  // behind it. The list owns revealing because it owns everything that has to
  // happen first: expanding the card, scrolling, waiting for layout, painting.
  searchReveal?: TranscriptMatch | null;
  searchMatches?: TranscriptMatch[];
  searchQuery?: string;
}

// The same empty list every time, so closing the search does not look like a
// new prop value to the memo.
const NO_MATCHES: TranscriptMatch[] = [];

/** What a host can ask the transcript to do. */
export interface MessageListHandle {
  /** Glides to the newest message and resumes following what still arrives. */
  scrollToBottom: () => void;
}

// Wall-clock time of an event, 24-hour. The hour must be included: minutes
// alone repeat every hour, so `mm:ss` alone made a turn at 23:50 and one at
// 00:10 render as `50` and `10`.
function fmtTime(ts: number): string {
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  return `${hh}:${mm}`;
}

// Copy icon, an optional regenerate control and HH:MM, shown under a finished
// message.
interface MetaRowProps {
  text: string;
  ts: number;
  className?: string;
  // Given on a turn that can be asked again; absent renders no control.
  onRegenerate?: () => void;
}

function MetaRow({ text, ts, className = '', onRegenerate }: MetaRowProps) {
  const [copied, setCopied] = useState(false);

  const copy = async () => {
    await navigator.clipboard.writeText(text);
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };

  return (
    <div
      className={`flex items-center gap-2 text-[11px] text-muted-foreground ${className}`}
    >
      <button
        className="flex cursor-pointer items-center rounded p-0.5 transition-colors hover:bg-item-hover hover:text-foreground"
        onClick={copy}
        title={t('msg.copy')}
      >
        {copied ? (
          <Check className="h-3.5 w-3.5" />
        ) : (
          <Copy className="h-3.5 w-3.5" />
        )}
      </button>
      {onRegenerate && (
        <button
          className="flex cursor-pointer items-center rounded p-0.5 transition-colors hover:bg-item-hover hover:text-foreground"
          onClick={onRegenerate}
          title={t('turn.regenerate')}
          aria-label={t('turn.regenerate')}
        >
          <RotateCcw className="h-3.5 w-3.5" />
        </button>
      )}
      <span className="font-mono">{fmtTime(ts)}</span>
    </div>
  );
}

// The delay goes inline because the `animate-thinking-dot` utility sets the
// `animation` shorthand, which resets it.
function ThinkingDots() {
  return (
    <span className="flex shrink-0 items-center gap-[3px]" aria-hidden="true">
      {['0ms', '150ms', '300ms'].map((delay) => (
        <span
          key={delay}
          className="h-1 w-1 animate-thinking-dot rounded-full bg-accent opacity-[0.45]"
          style={{ animationDelay: delay }}
        />
      ))}
    </span>
  );
}

/**
 * Whether a turn has been sent but nothing has come back yet.
 *
 * This is the gap between submitting and the first token, which is where nothing
 * on screen has appeared yet and the reader has no way to tell the app heard them.
 *
 * A step is only opened when its first chunk lands, so a turn waiting on the model
 * normally has no steps at all. The contents are still checked rather than trusting
 * that, because a chunk carrying empty text can open a step with nothing in it.
 */
function awaitingFirstToken(turn: Turn): boolean {
  if (turn.endReason !== undefined) return false;
  return !turn.steps.some(
    (step) => step.thought || step.assistantText || step.toolCalls.length > 0,
  );
}

/**
 * Whether a step is still producing reasoning.
 *
 * A turn outlives its reasoning by most of its length: the model thinks, then writes
 * the answer, and only then does the turn close. So the turn being open says nothing
 * about whether thinking is still going on, and a mark tied to the turn kept
 * animating for the whole answer.
 *
 * Reasoning is over once the step has moved past it. Answer text in the same step
 * means the model has begun writing, and a tool call means it has left reasoning
 * altogether — the store starts a new step for reasoning that follows a call, so
 * tool calls here are the boundary between one sample and the next.
 */
function isThinking(turn: Turn, step: Step): boolean {
  if (turn.endReason !== undefined) return false;
  return !step.assistantText && step.toolCalls.length === 0;
}

// Where a segment of reasoning ends: a line break, or sentence punctuation.
// The collapsed preview shows the newest complete segment rather than the text
// still being written, so the header does not flicker with every token.
const SEGMENT_END = /\n|[。！？]|[.!?](?=\s)/g;

function latestThoughtPreview(thought: string): string {
  const text = thought.trimEnd();
  const ends: number[] = [];
  for (const match of text.matchAll(SEGMENT_END)) {
    ends.push((match.index ?? 0) + match[0].length);
  }
  if (ends.length === 0) return text.replace(/\s+/g, ' ').trim();
  const end = ends[ends.length - 1];
  const start = ends.length > 1 ? ends[ends.length - 2] : 0;
  return text.slice(start, end).replace(/\s+/g, ' ').trim();
}

// The model's reasoning, folded into a block above the answer it produced.
function ThoughtBlock({
  thought,
  live,
  revealed,
  partId,
  onUserToggle,
}: {
  thought: string;
  live: boolean;
  // Whether a search is visiting this block: a match inside folded reasoning
  // has to be visible before it can be pointed at.
  revealed: boolean;
  partId: string;
  // Opening a card is a reading gesture rather than new content, so the caller
  // uses this to stop the transcript from following the growth it causes.
  onUserToggle: () => void;
}) {
  const [open, setOpen] = useState(false);
  const preview = live && !open ? latestThoughtPreview(thought) : '';

  useEffect(() => {
    if (revealed) setOpen(true);
  }, [revealed]);

  return (
    <Collapsible
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        onUserToggle();
      }}
    >
      <div
        data-search-part={partId}
        className="rounded-lg border border-border bg-muted text-[12.5px]"
      >
        <CollapsibleTrigger className="flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left">
          <Brain className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          <span className="shrink-0 text-muted-foreground">
            {t('thought.title')}
          </span>
          {preview ? (
            <span className="min-w-0 flex-1 truncate text-muted-foreground/70">
              {preview}
            </span>
          ) : (
            <span className="flex-1" />
          )}
          {live && <ThinkingDots />}
          <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform [[data-state=open]_&]:rotate-180" />
        </CollapsibleTrigger>
        <CollapsibleContent className="max-h-[min(32rem,60dvh)] overflow-y-auto overscroll-contain">
          <Markdown
            className="border-t border-border px-3 py-2 text-muted-foreground"
            streaming={live}
          >
            {thought}
          </Markdown>
        </CollapsibleContent>
      </div>
    </Collapsible>
  );
}

// One row of a context block, as the card shows it.
interface ContextRow {
  label: string;
  value: string;
}

// Reads a block back into rows. The block is the agent's own rendering, so its
// tags are the contract; a value carrying notes keeps only its name.
function contextRows(block: ContextBlock): ContextRow[] {
  if (block.kind === 'context') {
    const cwd = /<cwd>([\s\S]*?)<\/cwd>/.exec(block.text)?.[1]?.trim();
    const model = /<model>([\s\S]*?)<\/model>/.exec(block.text)?.[1]?.trim();
    const sandbox = /<sandbox>([\s\S]*?)<\/sandbox>/
      .exec(block.text)?.[1]
      ?.trim();
    const date = /<date>([\s\S]*?)<\/date>/.exec(block.text)?.[1]?.trim();
    const rows: ContextRow[] = [];
    if (cwd) rows.push({ label: t('context.workspace'), value: cwd });
    if (model) rows.push({ label: t('context.model'), value: model });
    if (sandbox) rows.push({ label: t('context.sandbox'), value: sandbox });
    if (date) rows.push({ label: t('context.time'), value: date });
    return rows;
  }

  if (block.kind === 'job') {
    const rows: ContextRow[] = [];
    const jobs = /<job\s+([^>]*)>([\s\S]*?)<\/job>/g;
    for (const match of block.text.matchAll(jobs)) {
      const [, attrs, rawBody] = match;
      const id = /id="([^"]*)"/.exec(attrs)?.[1];
      const kind = /kind="([^"]*)"/.exec(attrs)?.[1];
      const status = /status="([^"]*)"/.exec(attrs)?.[1];
      const body = rawBody.trim();
      const summary = [kind, status].filter(Boolean).join(' ');
      rows.push({
        label: id ?? t('context.jobFallback'),
        value: body ? `${summary} — ${body}` : summary,
      });
    }
    return rows;
  }

  const rows: ContextRow[] = [];
  const tags =
    /<(date|model|sandbox|skill-added|skill-removed|server-added|server-removed)>([\s\S]*?)<\/\1>/g;
  for (const match of block.text.matchAll(tags)) {
    const [, tag, raw] = match;
    // A date, a model, or a sandbox mode is the whole value; a name is what
    // precedes the first colon, since the notes follow it.
    const value =
      tag === 'date' || tag === 'model' || tag === 'sandbox'
        ? raw.trim()
        : raw.split('\n')[0].split(':')[0].trim();
    if (!value) continue;
    if (tag === 'date') rows.push({ label: t('context.time'), value });
    else if (tag === 'model') rows.push({ label: t('context.model'), value });
    else if (tag === 'sandbox')
      rows.push({ label: t('context.sandbox'), value });
    else if (tag === 'skill-added')
      rows.push({ label: t('context.skillAdded'), value });
    else if (tag === 'skill-removed')
      rows.push({ label: t('context.skillRemoved'), value });
    else if (tag === 'server-added')
      rows.push({ label: t('context.serverAdded'), value });
    else if (tag === 'server-removed')
      rows.push({ label: t('context.serverRemoved'), value });
  }
  return rows;
}

// One of the agent's own context blocks: where and when the session runs, or
// what has changed since it was told. Not something the user said, so it reads
// as an aside folded above the turn rather than as input.
function ContextBlockCard({
  block,
  onUserToggle,
}: {
  block: ContextBlock;
  onUserToggle: () => void;
}) {
  const [open, setOpen] = useState(false);
  const rows = contextRows(block);

  return (
    <Collapsible
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        onUserToggle();
      }}
    >
      <div className="rounded-lg border border-border bg-muted text-[12.5px]">
        <CollapsibleTrigger className="flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left">
          {block.kind === 'job' ? (
            <Terminal className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          ) : (
            <Info className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          )}
          <span className="text-muted-foreground">
            {block.kind === 'job'
              ? t('context.jobTitle')
              : block.kind === 'update'
                ? t('context.updateTitle')
                : t('context.title')}
          </span>
          <span className="flex-1" />
          <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform [[data-state=open]_&]:rotate-180" />
        </CollapsibleTrigger>
        <CollapsibleContent>
          <dl className="max-h-[min(20rem,40dvh)] overflow-y-auto overscroll-contain border-t border-border px-3 py-2 text-[12px]">
            {rows.map((row, index) => (
              <div key={index} className="flex gap-3 py-0.5">
                <dt className="w-24 shrink-0 text-muted-foreground/70">
                  {row.label}
                </dt>
                <dd className="min-w-0 truncate font-mono text-muted-foreground">
                  {row.value}
                </dd>
              </div>
            ))}
          </dl>
        </CollapsibleContent>
      </div>
    </Collapsible>
  );
}

// The summary a compaction left in place of the history before it. Folded by
// default: it can be long, and the conversation after it is what the reader is
// usually looking for.
function CompactionCard({
  summary,
  streaming,
  revealed,
  onUserToggle,
}: {
  summary: string;
  streaming: boolean;
  revealed: boolean;
  onUserToggle: () => void;
}) {
  const [open, setOpen] = useState(streaming);

  // A summary that starts after the card is mounted has to be visible while it
  // arrives; the reader asked for it and is waiting on the text.
  useEffect(() => {
    if (streaming || revealed) setOpen(true);
  }, [streaming, revealed]);

  return (
    <Collapsible
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        onUserToggle();
      }}
    >
      <div
        data-search-part="compaction"
        className="rounded-lg border border-border bg-muted text-[12.5px]"
      >
        <CollapsibleTrigger className="flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left">
          {streaming ? (
            <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-muted-foreground" />
          ) : (
            <Info className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          )}
          <span className="text-muted-foreground">
            {t(streaming ? 'compaction.streaming' : 'compaction.title')}
          </span>
          <span className="flex-1" />
          <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform [[data-state=open]_&]:rotate-180" />
        </CollapsibleTrigger>
        <CollapsibleContent>
          <div className="max-h-[min(28rem,50dvh)] overflow-y-auto overscroll-contain border-t border-border px-3 py-2 text-[13px]">
            <p className="m-0 mb-2 text-[11px] text-muted-foreground">
              {t('compaction.hint')}
            </p>
            <Markdown>{summary}</Markdown>
          </div>
        </CollapsibleContent>
      </div>
    </Collapsible>
  );
}

interface TurnViewProps {
  turn: Turn;
  // Only the last finished turn can be asked again.
  regenerable: boolean;
  onRegenerate?: (turn: Turn) => void;
  // Opening a block is a reading gesture, so following stops while it grows.
  onUserToggle: () => void;
  onPreview: (image: Attachment) => void;
  // The part a search is visiting, so a card holding it opens before the list
  // tries to scroll to it.
  revealPartId: string | null;
}

/**
 * One tool call, folded until it has something to show.
 *
 * A call arrives named and empty, then its arguments, then its result. File
 * changes and images ride with the result, which lands after the card is
 * already mounted, so an initial open state cannot see them. They open the card
 * when they arrive; a reader can fold it again.
 */
const ToolCallCard = memo(function ToolCallCard({
  turnId,
  call,
  revealed,
  onUserToggle,
  onPreview,
}: {
  turnId: string;
  call: ToolCall;
  revealed: boolean;
  onUserToggle: () => void;
  onPreview: (image: Attachment) => void;
}) {
  const media = (call.diffs?.length ?? 0) + (call.images?.length ?? 0);
  const [open, setOpen] = useState(media > 0);

  useEffect(() => {
    if (media > 0 || revealed) setOpen(true);
  }, [media, revealed]);

  return (
    <Collapsible
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        onUserToggle();
      }}
    >
      <div
        data-search-part={`${turnId}:tool:${call.id}`}
        className="rounded-lg border border-border bg-muted text-[12.5px]"
      >
        <CollapsibleTrigger className="flex w-full cursor-pointer items-center gap-2 px-3 py-2 text-left">
          <Wrench className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
          <span className="font-mono shrink-0 text-foreground">
            {call.title ?? call.name}
          </span>
          {/* The same mark the thinking header uses, and in the same
                place: a spacer, then the dots against the chevron.
                A call whose arguments are a whole file is most of
                the wait, and there is nothing to show for it until
                they land. */}
          {call.pending ? (
            <>
              <span className="flex-1" />
              <ThinkingDots />
            </>
          ) : (
            <span className="min-w-0 flex-1 truncate text-muted-foreground">
              {call.args}
            </span>
          )}
          <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform [[data-state=open]_&]:rotate-180" />
        </CollapsibleTrigger>
        {/* Both sides, because the collapsed row shows the arguments and
              nothing else: a reader who opens a call to see what
              came back finds only what went in. The two payloads
              are both JSON and look alike, so each is labelled. */}
        {/* What changed first, then the raw payloads of how. */}
        <CollapsibleContent className="flex max-h-[min(28rem,50dvh)] flex-col gap-3 overflow-y-auto overscroll-contain border-t border-border px-3 py-2">
          {call.diffs?.map((diff, i) => (
            <DiffBlock key={`${i}-${diff.path}`} diff={diff} />
          ))}
          {call.images && call.images.length > 0 && (
            <div className="flex flex-wrap gap-2">
              {call.images.map((image) => (
                <button
                  key={image.id}
                  type="button"
                  onClick={() => onPreview(image)}
                  title={t('chat.image.preview')}
                  aria-label={t('chat.image.preview')}
                  className="h-24 w-24 cursor-zoom-in overflow-hidden rounded-lg border border-border"
                >
                  <img
                    src={imageSrc(image)}
                    alt=""
                    decoding="async"
                    loading="lazy"
                    className="h-full w-full object-cover"
                  />
                </button>
              ))}
            </div>
          )}
          <JsonBlock label={t('toolCall.input')} value={call.args} />
          <JsonBlock
            label={t('toolCall.output')}
            value={call.result ?? ''}
            fallback={t('toolCall.noResult')}
            isError={call.isError}
          />
        </CollapsibleContent>
      </div>
    </Collapsible>
  );
});

// One turn of the transcript. The store replaces only the turn an update names,
// so every other turn keeps its object and memo skips it as new tokens arrive.
const TurnView = memo(function TurnView({
  turn,
  regenerable,
  onRegenerate,
  onUserToggle,
  onPreview,
  revealPartId,
}: TurnViewProps) {
  const lastText = turn.steps[turn.steps.length - 1]?.assistantText ?? '';
  // Whether there is anything to copy or time-stamp. A turn can carry
  // only the question, or nothing at all — both are what a re-answer
  // leaves behind in the log — and neither has an answer of its own to
  // put a meta row under.
  const hasOutput = lastText !== '' || turn.steps.length > 0;
  const retry =
    regenerable && onRegenerate ? () => onRegenerate(turn) : undefined;

  // Off-screen turns skip layout and paint; the remembered size stops
  // the scrollbar from jumping while they are placeholders.
  return (
    <div
      data-turn-id={turn.id}
      className="flex flex-col gap-3 [content-visibility:auto] [contain-intrinsic-size:auto_600px]"
    >
      {(turn.contextBlocks ?? []).map((block, index) => (
        <ContextBlockCard
          key={index}
          block={block}
          onUserToggle={onUserToggle}
        />
      ))}
      {/* Each user message right-aligns inside the full column width:
            the block stays stretched, so the bubble's `max-w-[80%]`
            resolves against the column instead of against a
            shrink-to-fit parent — which would pin the bubble to 80% of
            its own meta row and wrap short messages. */}
      <div className="flex flex-col items-end gap-2">
        <div className="group flex w-full flex-col items-end gap-1">
          {turn.images && turn.images.length > 0 && (
            <div className="flex max-w-[80%] flex-wrap justify-end gap-2">
              {turn.images.map((image) => (
                <button
                  key={image.id}
                  type="button"
                  onClick={() => onPreview(image)}
                  title={t('chat.image.preview')}
                  aria-label={t('chat.image.preview')}
                  className="h-24 w-24 cursor-zoom-in overflow-hidden rounded-lg border border-border"
                >
                  <img
                    src={imageSrc(image)}
                    alt=""
                    // The box is 96px square and the source is the picture as
                    // it was sent, so the decode is the expensive part of this
                    // row: off the main thread, and not at all until it is
                    // scrolled near.
                    decoding="async"
                    loading="lazy"
                    className="h-full w-full object-cover"
                  />
                </button>
              ))}
            </div>
          )}
          {/* The bubble and its hover meta belong together: a turn
                that carries no question of its own — the one a re-answer
                left the answer on — has nothing for either to show. */}
          {turn.userInput && (
            <>
              <MessageContextMenu text={turn.userInput}>
                <div
                  data-search-part={`${turn.id}:user`}
                  className="max-w-[80%] rounded-xl bg-user-bubble px-3.5 py-2.5 text-sm leading-normal break-words whitespace-pre-wrap"
                >
                  {turn.userInput}
                </div>
              </MessageContextMenu>
              <MetaRow
                text={turn.userInput}
                ts={turn.createdAt}
                className="opacity-0 transition-opacity group-hover:opacity-100"
              />
            </>
          )}
        </div>
        {/* A steered message is known per turn, not per step: the store
              does not record which step was running when it arrived, so
              the group is drawn after the turn's own input and before
              its steps, and its meta carries the turn's start time. */}
        {(turn.steeredInputs ?? []).map((text, index) => (
          <div
            key={index}
            className="group flex w-full flex-col items-end gap-1"
          >
            <MessageContextMenu text={text}>
              <div
                data-search-part={`${turn.id}:steered:${index}`}
                className="max-w-[80%] rounded-xl bg-user-bubble px-3.5 py-2.5 text-sm leading-normal break-words whitespace-pre-wrap"
              >
                {text}
              </div>
            </MessageContextMenu>
            <MetaRow
              text={text}
              ts={turn.createdAt}
              className="opacity-0 transition-opacity group-hover:opacity-100"
            />
          </div>
        ))}
      </div>
      {turn.steps.map((step) => (
        <div key={step.id} className="flex flex-col gap-2">
          {step.thought && (
            <ThoughtBlock
              thought={step.thought}
              live={isThinking(turn, step)}
              revealed={revealPartId === `${turn.id}:thought:${step.id}`}
              partId={`${turn.id}:thought:${step.id}`}
              onUserToggle={onUserToggle}
            />
          )}
          {step.assistantText && (
            <MessageContextMenu text={step.assistantText}>
              <div data-search-part={`${turn.id}:assistant:${step.id}`}>
                <Markdown streaming={turn.endReason === undefined}>
                  {step.assistantText}
                </Markdown>
              </div>
            </MessageContextMenu>
          )}
          {step.toolCalls.map((tc) => (
            <ToolCallCard
              key={tc.id}
              turnId={turn.id}
              call={tc}
              revealed={revealPartId === `${turn.id}:tool:${tc.id}`}
              onUserToggle={onUserToggle}
              onPreview={onPreview}
            />
          ))}
        </div>
      ))}
      {/* The wait for the model's first token, marked with the same dots the
            thinking header uses rather than a second spinner. Once anything has
            arrived the content itself is the progress indicator. */}
      {awaitingFirstToken(turn) && (
        <div
          className="flex items-center py-1"
          role="status"
          aria-label={t('turn.awaitingReply')}
        >
          <ThinkingDots />
        </div>
      )}
      {/* The failure belongs to this turn, so it sits where the answer
            would have been rather than above the whole conversation. */}
      {turn.endReason === 'error' && (
        <TurnErrorNotice error={turn.error} onRetry={retry} />
      )}
      {/* A turn with nothing to show still gets its row when it can be
            asked again: an answer that came back empty is the one most
            worth retrying, and hiding the control would leave no way to.
            A failed turn is the exception: its notice owns retry and
            details, so a second row would only repeat them. */}
      {turn.endReason !== undefined &&
        turn.endReason !== 'error' &&
        (hasOutput || regenerable) && (
          <div className="flex items-center justify-between">
            <MetaRow
              text={lastText}
              ts={turn.endedAt ?? turn.createdAt}
              onRegenerate={retry}
            />
            {turn.endReason !== 'completed' && (
              <div
                className={`text-xs ${
                  turn.endReason === 'blocked'
                    ? 'text-warning'
                    : 'text-muted-foreground'
                }`}
              >
                {t('turn.ended', { reason: turn.endReason })}
              </div>
            )}
          </div>
        )}
    </div>
  );
});

// How near the bottom still counts as following. A reader a few pixels short of
// the end has not scrolled away, and must not be treated as if they had.
const STICK_SLOP = 32;

// Memoised so a write that leaves this session's turns alone does not redraw
// the transcript. Nothing here is read from outside its props, so the same
// `turns` reference means there is nothing new to draw.
export const MessageList = memo(function MessageList({
  cwd,
  turns,
  compaction,
  reopening,
  bottomInset = 140,
  onRegenerate,
  onFollowingChange,
  searchReveal = null,
  searchMatches = NO_MATCHES,
  searchQuery,
  ref,
}: MessageListProps) {
  const listRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const followingRef = useRef(true);
  // The image opened from a message, shown large over the transcript.
  const [preview, setPreview] = useState<Attachment | null>(null);
  const closePreview = useCallback(() => setPreview(null), []);

  // The ref decides whether the list follows; the host is told only when that
  // changes. A scroll event fires many times on the way up, and reporting every
  // one would re-render the composer as many times.
  const reportFollowing = useCallback(
    (next: boolean) => {
      if (followingRef.current === next) return;
      followingRef.current = next;
      onFollowingChange?.(next);
    },
    [onFollowingChange],
  );
  const onUserToggle = useCallback(
    () => reportFollowing(false),
    [reportFollowing],
  );

  // Whether the reader is at the bottom, tracked from their scrolling rather than
  // from the content growing. Somebody reading back through a long answer would
  // otherwise be dragged to the bottom by every token that arrived.
  useEffect(() => {
    const list = listRef.current;
    if (!list) return;

    const onScroll = () => {
      const distance = list.scrollHeight - list.scrollTop - list.clientHeight;
      reportFollowing(distance <= STICK_SLOP);
    };
    list.addEventListener('scroll', onScroll, { passive: true });
    return () => list.removeEventListener('scroll', onScroll);
  }, [reportFollowing]);

  // A new turn means the reader just sent something and wants to watch it arrive,
  // so following resumes even if they had scrolled back to read something.
  const turnCount = turns.length;
  const hasContent = turnCount > 0 || compaction !== undefined;
  const seenTurns = useRef(turnCount);
  useEffect(() => {
    if (turnCount > seenTurns.current) reportFollowing(true);
    seenTurns.current = turnCount;
  }, [turnCount, reportFollowing]);

  // The way back for a reader who scrolled away: glide down to the newest
  // message. This move is animated on purpose — the reader asked for it, and
  // unlike the follow it has one place to reach. Following resumes from the
  // scroll that lands on the bottom, so nothing here has to claim it, and the
  // container keeps its CSS `scroll-behavior` at the default: smooth there would
  // animate the follow's own jumps, which is the behaviour measured as broken.
  useImperativeHandle(
    ref,
    () => ({
      scrollToBottom() {
        const list = listRef.current;
        if (!list) return;
        list.scrollTo({ top: list.scrollHeight, behavior: 'smooth' });
      },
    }),
    [],
  );

  // `scrollTop` is assigned rather than reached with `scrollIntoView({ behavior:
  // 'smooth' })`, for two measured reasons. Smooth was re-targeted on every token
  // and never completed, leaving the view stalled short of the bottom it was meant
  // to be following — in a 60-chunk stream it moved nowhere at all. And
  // `scrollIntoView` scrolls every scrollable ancestor, not only this list. Setting
  // `scrollTop` lands on the new bottom in one step, which is what content growing
  // every few tens of milliseconds needs: there is nothing to animate towards.
  //
  // Tokens and content that grows later both ask to follow; a repeat at the
  // same scrollHeight writes nothing.
  const lastFollowHeight = useRef<number | null>(null);
  const follow = useCallback(() => {
    const list = listRef.current;
    if (!list || !followingRef.current) return;
    const height = list.scrollHeight;
    if (height === lastFollowHeight.current) return;
    lastFollowHeight.current = height;
    list.scrollTop = height;
  }, []);

  useEffect(() => {
    follow();
  }, [turns, follow]);

  // Content that grows *after* the tokens that introduced it: a mermaid diagram
  // and a formula both render asynchronously and make the transcript taller once
  // they land. Following on `turns` alone would leave the reader short of the
  // bottom until they scrolled. The empty pane has no content element, so the
  // observer reattaches when the first turn arrives.
  useEffect(() => {
    const content = contentRef.current;
    if (!content) return;

    follow();

    const observer = new ResizeObserver(follow);
    observer.observe(content);
    return () => observer.disconnect();
  }, [follow, hasContent]);

  // Pointing at a match: the card holding it opens through its own `revealed`
  // prop, and this runs one frame later to measure and mark what is now there.
  // Matches are counted from the turns, so folded parts still count; the DOM is
  // only asked where the query lands on screen.
  useEffect(() => {
    const query = searchQuery?.trim() ?? '';
    if (!searchReveal || !query) {
      clearFindHighlights();
      return;
    }

    const list = listRef.current;
    const content = contentRef.current;
    if (!list || !content) return;

    reportFollowing(false);

    const partElement = (partId: string): HTMLElement | null => {
      for (const element of content.querySelectorAll<HTMLElement>(
        '[data-search-part]',
      )) {
        if (element.dataset.searchPart === partId) return element;
      }
      return null;
    };

    const paint = () => {
      const counts = new Map<string, number>();
      for (const match of searchMatches) {
        counts.set(match.partId, (counts.get(match.partId) ?? 0) + 1);
      }

      const ranges: Range[] = [];
      let current: Range | null = null;
      for (const [partId, count] of counts) {
        const part = partElement(partId);
        if (!part) continue;
        const partRanges = findRangesInElement(part, query).slice(0, count);
        ranges.push(...partRanges);
        if (partId === searchReveal.partId) {
          current = partRanges[searchReveal.occurrence] ?? null;
        }
      }

      // Measure the match itself rather than the card around it: a card can hold
      // a whole answer, and aligning its top would show text the reader did not
      // search for. Movement is the minimum that brings the match into view, so
      // a keystroke that lands on the same word does not nudge the transcript.
      const anchor = current ?? partElement(searchReveal.partId);
      // jsdom's Range has no box; the check keeps the browser-only measurement
      // from throwing in tests.
      const rect =
        anchor && typeof anchor.getBoundingClientRect === 'function'
          ? anchor.getBoundingClientRect()
          : null;
      if (rect && rect.height > 0) {
        const listRect = list.getBoundingClientRect();
        const margin = 48;
        const topLimit = listRect.top + margin;
        const bottomLimit = listRect.bottom - margin;
        let delta = 0;
        if (rect.top < topLimit) delta = rect.top - topLimit;
        else if (rect.bottom > bottomLimit) delta = rect.bottom - bottomLimit;
        if (delta !== 0) {
          list.scrollTop = Math.max(0, list.scrollTop + delta);
        }
      }

      paintFindHighlights(ranges, current);
    };

    let frame = requestAnimationFrame(() => {
      paint();
      // A card that opened between the frames changes the geometry the first
      // pass measured; the second pass still only moves when the match is out
      // of view.
      frame = requestAnimationFrame(paint);
    });
    return () => cancelAnimationFrame(frame);
  }, [searchReveal, searchMatches, searchQuery, reportFollowing]);

  // Highlights outlive this component's props, so leaving the transcript clears
  // them rather than letting a mark follow the reader to the next session.
  useEffect(() => () => clearFindHighlights(), []);

  // An empty pane is two things at once: a conversation nobody has had yet, and
  // one still on its way in. Saying "start a new chat" to a session mid-replay
  // would claim it is empty, which is the opposite of what is happening.
  if (!hasContent) {
    return (
      <div ref={listRef} className="flex flex-1 flex-col overflow-y-auto">
        <div className="m-auto flex items-center gap-2 text-sm text-muted-foreground">
          {reopening && (
            <Loader2
              className="h-4 w-4 animate-spin"
              role="status"
              aria-live="polite"
            />
          )}
          <span>
            {t(reopening ? 'empty.loadingSession' : 'empty.startChat')}
          </span>
        </div>
      </div>
    );
  }

  return (
    <MarkdownImageBase base={cwd ?? null}>
      <div ref={listRef} className="flex flex-1 flex-col overflow-y-auto">
        <div
          ref={contentRef}
          className="mx-auto flex w-full max-w-[900px] flex-col gap-4 p-[20px_32px_0]"
          style={{ paddingBottom: bottomInset }}
        >
          {turns.map((turn, index) => (
            <Fragment key={turn.id}>
              {compaction && index === compaction.afterTurns && (
                <CompactionCard
                  summary={compaction.summary}
                  streaming={compaction.streaming}
                  revealed={searchReveal?.partId === 'compaction'}
                  onUserToggle={onUserToggle}
                />
              )}
              <TurnView
                turn={turn}
                regenerable={
                  onRegenerate !== undefined &&
                  turn.endReason !== undefined &&
                  index === turns.length - 1
                }
                onRegenerate={onRegenerate}
                onUserToggle={onUserToggle}
                onPreview={setPreview}
                revealPartId={searchReveal?.partId ?? null}
              />
            </Fragment>
          ))}
          {compaction && compaction.afterTurns >= turns.length && (
            <CompactionCard
              summary={compaction.summary}
              streaming={compaction.streaming}
              revealed={searchReveal?.partId === 'compaction'}
              onUserToggle={onUserToggle}
            />
          )}
        </div>
        <ImagePreview image={preview} onClose={closePreview} />
      </div>
    </MarkdownImageBase>
  );
});
