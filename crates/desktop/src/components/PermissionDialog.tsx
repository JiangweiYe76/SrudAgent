import { memo, useEffect, useRef, type KeyboardEvent } from 'react';
import { TriangleAlert } from 'lucide-react';
import { t } from '@/lib/i18n';
import {
  usePermissionStore,
  type PermissionOption,
  type PermissionPrompt,
} from '@/lib/permissionStore';
import { useSessionStore } from '@/lib/sessionStore';
import { Button } from '@/components/ui/button';

/**
 * The card shown while the agent waits for an approval.
 *
 * It sits in the composer's stack: the transcript stays readable, the sidebar
 * and settings stay usable, and the composer's own height report carries the
 * card's height so the message list keeps clear of it. Only the session on
 * screen is asked about: a request from a background session waits in the
 * store until that session is opened again.
 */
export const PermissionDialog = memo(function PermissionDialog() {
  const activeBackendId = useSessionStore((state) => {
    const active = state.sessions.find((sess) => sess.id === state.activeId);
    return active?.backendId ?? null;
  });
  const prompt = usePermissionStore((state) =>
    state.prompts.find((entry) => entry.sessionId === activeBackendId),
  );
  if (!prompt) return null;
  return <PromptCard key={prompt.id} prompt={prompt} />;
});

/** One waiting request, focused while it is on screen. */
function PromptCard({ prompt }: { prompt: PermissionPrompt }) {
  const answer = usePermissionStore((state) => state.answer);
  const cardRef = useRef<HTMLElement>(null);

  // Takes focus when the card appears and hands it back to whatever held it
  // before once the request is answered or withdrawn.
  useEffect(() => {
    const previous = document.activeElement;
    cardRef.current?.focus();
    return () => {
      if (
        previous instanceof HTMLElement &&
        previous !== document.body &&
        document.contains(previous)
      ) {
        previous.focus();
      }
    };
  }, []);

  // Only the once options answer keys: a missing one must not fall back to an
  // always choice the user did not pick.
  const option = (
    kind: 'allow_once' | 'reject_once',
  ): PermissionOption | undefined =>
    prompt.options.find((entry) => entry.kind === kind);

  const onKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229)
      return;
    if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey)
      return;
    if (event.key !== 'Enter' && event.key !== 'Escape') return;
    // Enter on a button is the button's own activation.
    if (
      event.key === 'Enter' &&
      event.target instanceof Element &&
      event.target.closest('button, a[href], [role="button"]')
    ) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    if (event.repeat) return;
    const chosen = option(event.key === 'Enter' ? 'allow_once' : 'reject_once');
    if (chosen) answer(prompt.id, chosen.optionId);
  };

  const title =
    prompt.toolCall.title ?? prompt.toolCall.name ?? prompt.toolCall.toolCallId;
  const input = prompt.toolCall.rawInput;

  return (
    <section
      ref={cardRef}
      tabIndex={-1}
      onKeyDown={onKeyDown}
      aria-label={t('permission.title')}
      className="rounded-2xl border border-border bg-background p-3 text-sm shadow-[0_2px_12px_rgba(0,0,0,0.10)] outline-none dark:shadow-[0_2px_12px_rgba(0,0,0,0.55)]"
    >
      <div className="flex min-w-0 items-center gap-2">
        <TriangleAlert className="h-3.5 w-3.5 shrink-0 text-amber-500" />
        <span className="shrink-0 text-xs font-semibold text-foreground">
          {t('permission.title')}
        </span>
        {title && (
          <span className="min-w-0 flex-1 truncate font-mono text-xs text-muted-foreground">
            {title}
          </span>
        )}
      </div>
      <p className="mt-1 text-xs text-muted-foreground">
        {t('permission.question')}
      </p>
      {input !== undefined && input !== null && (
        <pre className="mt-2 max-h-[min(8rem,24dvh)] overflow-auto rounded-md bg-muted px-2 py-1.5 font-mono text-xs break-all whitespace-pre-wrap text-foreground">
          {JSON.stringify(input, null, 2)}
        </pre>
      )}
      <div className="mt-2.5 flex flex-wrap justify-end gap-1.5">
        {prompt.options.map((entry) => (
          <Button
            key={entry.optionId}
            variant={entry.kind.startsWith('allow') ? 'default' : 'ghost'}
            className="h-7 px-2.5 text-xs"
            onClick={() => answer(prompt.id, entry.optionId)}
          >
            {entry.name}
          </Button>
        ))}
      </div>
    </section>
  );
}
