import { memo } from 'react';
import { t, type Key } from '@/lib/i18n';
import { usePermissionStore } from '@/lib/permissionStore';
import { Button } from '@/components/ui/button';
import { Modal, ModalContent } from '@/components/ui/modal';

const LABELS: Partial<Record<string, Key>> = {
  allow_once: 'permission.allowOnce',
  allow_always: 'permission.allowAlways',
  reject_once: 'permission.rejectOnce',
  reject_always: 'permission.rejectAlways',
};

/**
 * The dialog shown while the agent waits for an approval.
 *
 * One request is shown at a time; answering it sends the choice back and brings
 * up the next one if another session is waiting. Closing the dialog counts as a
 * rejection rather than a silent dismissal, because the turn stays blocked
 * until the agent receives an answer.
 */
export const PermissionDialog = memo(function PermissionDialog() {
  const prompt = usePermissionStore((state) => state.prompts[0]);
  const answer = usePermissionStore((state) => state.answer);
  if (!prompt) return null;

  const dismiss = () => {
    const reject =
      prompt.options.find((option) => option.kind === 'reject_once') ??
      prompt.options.find((option) => option.kind === 'reject_always');
    answer(reject ? reject.optionId : null);
  };

  const title =
    prompt.toolCall.title ?? prompt.toolCall.name ?? prompt.toolCall.toolCallId;
  const input = prompt.toolCall.rawInput;

  return (
    <Modal open onOpenChange={(next) => !next && dismiss()}>
      <ModalContent title={t('permission.title')} className="w-[480px]">
        <div className="flex flex-col gap-4 p-5">
          <p className="text-sm text-muted-foreground">
            {t('permission.question')}
          </p>
          <div className="rounded-lg border border-border bg-muted px-3 py-2">
            {title && (
              <div className="font-mono text-xs text-foreground">{title}</div>
            )}
            {input !== undefined && input !== null && (
              <pre className="mt-2 max-h-[min(20rem,40dvh)] overflow-auto font-mono text-xs break-all whitespace-pre-wrap text-muted-foreground">
                {JSON.stringify(input, null, 2)}
              </pre>
            )}
          </div>
          <div className="flex flex-wrap justify-end gap-2">
            {prompt.options.map((option) => {
              const label = LABELS[option.kind];
              return (
                <Button
                  key={option.optionId}
                  variant={
                    option.kind.startsWith('allow') ? 'default' : 'ghost'
                  }
                  onClick={() => answer(option.optionId)}
                >
                  {label ? t(label) : option.name}
                </Button>
              );
            })}
          </div>
        </div>
      </ModalContent>
    </Modal>
  );
});
