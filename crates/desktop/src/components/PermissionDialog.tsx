import { memo } from 'react';
import { TriangleAlert } from 'lucide-react';
import { t, type Key } from '@/lib/i18n';
import { usePermissionStore } from '@/lib/permissionStore';
import { useSessionStore } from '@/lib/sessionStore';
import { Button } from '@/components/ui/button';

const LABELS: Partial<Record<string, Key>> = {
  allow_once: 'permission.allowOnce',
  allow_always: 'permission.allowAlways',
  reject_once: 'permission.rejectOnce',
  reject_always: 'permission.rejectAlways',
};

/**
 * The card shown while the agent waits for an approval.
 *
 * It sits in the composer's stack rather than over the window: the transcript
 * stays readable, the sidebar and settings stay usable, and the composer's own
 * height report carries the card's height so the message list keeps clear of
 * it. Only the session on screen is asked about: a request from a background
 * session waits in the store until that session is opened again.
 */
export const PermissionDialog = memo(function PermissionDialog() {
  const activeBackendId = useSessionStore((state) => {
    const active = state.sessions.find((sess) => sess.id === state.activeId);
    return active?.backendId ?? null;
  });
  const prompt = usePermissionStore((state) =>
    state.prompts.find((entry) => entry.sessionId === activeBackendId),
  );
  const answer = usePermissionStore((state) => state.answer);
  if (!prompt) return null;

  const title =
    prompt.toolCall.title ?? prompt.toolCall.name ?? prompt.toolCall.toolCallId;
  const input = prompt.toolCall.rawInput;

  return (
    <section
      aria-label={t('permission.title')}
      className="rounded-2xl border border-border bg-background p-3 text-sm shadow-[0_2px_12px_rgba(0,0,0,0.10)] dark:shadow-[0_2px_12px_rgba(0,0,0,0.55)]"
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
        {prompt.options.map((option) => {
          const label = LABELS[option.kind];
          return (
            <Button
              key={option.optionId}
              variant={option.kind.startsWith('allow') ? 'default' : 'ghost'}
              className="h-7 px-2.5 text-xs"
              onClick={() => answer(prompt.id, option.optionId)}
            >
              {label ? t(label) : option.name}
            </Button>
          );
        })}
      </div>
    </section>
  );
});
