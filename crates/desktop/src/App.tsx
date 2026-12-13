import {
  useCallback,
  useDeferredValue,
  useEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import { Settings } from 'lucide-react';
import { Toaster } from 'sonner';
import { Sidebar } from './components/Sidebar';
import { MessageList, type MessageListHandle } from './components/MessageList';
import { ChatInput } from './components/ChatInput';
import { ModelSelect } from './components/ModelSelect';
import { ThinkingSelect } from './components/ThinkingSelect';
import { WorkspaceSelect } from './components/WorkspaceSelect';
import { FullAccessModal } from './components/FullAccessModal';
import { SettingsModal } from './components/SettingsModal';
import { ErrorNotice } from './components/ErrorNotice';
import {
  TranscriptFindBar,
  type TranscriptFindBarHandle,
} from './components/TranscriptFindBar';
import { Button } from './components/ui/button';
import {
  useSessionStore,
  attachmentsFor,
  canChooseWorkspace,
  displayTitle,
  draftFor,
  isBusy,
  isReopening,
} from './lib/sessionStore';
import {
  useProviderStore,
  draftModelOptions,
  draftThinkingOptions,
} from './lib/providers';
import { useTheme, useThemeStore } from './lib/theme';
import { actionForEvent, useShortcutStore } from './lib/shortcuts';
import { suppressSelectAll, suppressWebviewContextMenu } from './lib/webview';
import { preserveMarkdownWhenCopying } from './lib/markdownSource';
import type { Provider } from './lib/acp';
import type { Attachment, ErrorReport, Turn, UsageState } from './lib/types';
import { DEFAULT_SANDBOX_MODE } from './lib/types';
import {
  findTranscriptMatches,
  searchCriteriaKey,
} from './lib/transcriptSearch';
import { startupTitle } from './lib/errors';
import { startLoad } from './lib/session/lifecycle';
import { t } from './lib/i18n';
import './styles.css';

// One empty transcript shared by the search-when-closed path, so the memo does
// not see a new array on every render.
const NO_TURNS: Turn[] = [];

function App() {
  const activeId = useSessionStore((s) => s.activeId);
  const active = useSessionStore((s) =>
    s.sessions.find((session) => session.id === s.activeId),
  );
  const addSession = useSessionStore((s) => s.addSession);
  const sendTurn = useSessionStore((s) => s.sendTurn);
  const queueFollowup = useSessionStore((s) => s.queueFollowup);
  const steerFollowup = useSessionStore((s) => s.steerFollowup);
  const removeFollowup = useSessionStore((s) => s.removeFollowup);
  const stopTurn = useSessionStore((s) => s.stopTurn);
  const stopJob = useSessionStore((s) => s.stopJob);
  const regenerateTurn = useSessionStore((s) => s.regenerateTurn);
  const compactSession = useSessionStore((s) => s.compactSession);
  const setModel = useSessionStore((s) => s.setModel);
  const refreshOptions = useSessionStore((s) => s.refreshOptions);
  const setThinking = useSessionStore((s) => s.setThinking);
  const setSandboxMode = useSessionStore((s) => s.setSandboxMode);
  const setWorkspace = useSessionStore((s) => s.setWorkspace);
  const init = useSessionStore((s) => s.init);
  const startupError = useSessionStore((s) => s.startupError);
  const [hiddenStartupError, setHiddenStartupError] =
    useState<ErrorReport | null>(null);
  const setDraft = useSessionStore((s) => s.setDraft);
  const setAttachments = useSessionStore((s) => s.setAttachments);
  const draft = useSessionStore((s) => draftFor(s, activeId));
  const attachments = useSessionStore((s) => attachmentsFor(s, activeId));
  const reopening = useSessionStore(isReopening);
  // The compaction marker and where it sits. Built once per meaningful change,
  // so the transcript's memo is not defeated by a fresh object on every render.
  const compaction = useMemo(
    () =>
      active?.compaction !== undefined
        ? {
            summary: active.compaction,
            afterTurns: active.compactionAfter ?? active.turns.length,
            streaming: active.compacting ?? false,
          }
        : undefined,
    [
      active?.compaction,
      active?.compactionAfter,
      active?.compacting,
      active?.turns.length,
    ],
  );
  const providers = useProviderStore((s) => s.providers);
  const defaultModel = useProviderStore((s) => s.defaultModel);
  const bindings = useShortcutStore((s) => s.bindings);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [fullAccessOpen, setFullAccessOpen] = useState(false);
  // The MCP panel belongs to the shell rather than the sidebar: the composer
  // asks for it too, when a server it reports has failed.
  const [mcpOpen, setMcpOpen] = useState(false);
  // The composer floats over the conversation, so the list keeps room under its
  // last message for it. Measured rather than fixed: queued messages make the
  // composer taller than any static padding accounts for. The inset adds 38 on
  // top of the measured height: the box's 18px offset from the bottom edge plus
  // 20px of clearance above it. 140 is the bare composer's own height (102)
  // plus that 38, so the layout holds steady until the observer reports a real
  // measurement.
  const [composerHeight, setComposerHeight] = useState(140);
  const onComposerHeight = useCallback(
    (height: number) => setComposerHeight(height),
    [],
  );
  // The list owns the scroll position, so the composer learns from it whether the
  // reader is at the bottom, and asks it to bring them back. The list reports
  // only the flip, so scrolling does not re-render the composer on every event.
  const [atBottom, setAtBottom] = useState(true);
  const messageList = useRef<MessageListHandle>(null);
  const scrollToBottom = useCallback(
    () => messageList.current?.scrollToBottom(),
    [],
  );

  // In-conversation find. The bar is chrome; the transcript owns revealing, so
  // this only holds what was asked for and which match is current.
  const [findOpen, setFindOpen] = useState(false);
  const [findQuery, setFindQuery] = useState('');
  const [findThought, setFindThought] = useState(false);
  const [findTools, setFindTools] = useState(false);
  // The cursor carries the criteria it belongs to. A changed query or scope
  // therefore starts at the first match on the render that produced the new
  // list, instead of pointing into it for a frame and jumping afterwards.
  const [findCursor, setFindCursor] = useState<{
    criteria: string;
    index: number;
  }>({ criteria: '', index: 0 });
  const findBar = useRef<TranscriptFindBarHandle>(null);
  const deferredFindQuery = useDeferredValue(findQuery);
  const busy = active ? isBusy(active) : false;

  // A turn still being written changes on every chunk. Searching it would move
  // the counter and the order between keystrokes, so the last settled
  // transcript is what the search reads until the turn closes.
  const settledFind = useRef<{ sessionId: string | null; turns: Turn[] }>({
    sessionId: null,
    turns: NO_TURNS,
  });
  useEffect(() => {
    if (!busy && active) {
      settledFind.current = { sessionId: active.id, turns: active.turns };
    }
  }, [busy, active]);

  const searchTurns =
    busy && settledFind.current.sessionId === active?.id
      ? settledFind.current.turns
      : (active?.turns ?? NO_TURNS);
  const findMatches = useMemo(
    () =>
      findOpen && deferredFindQuery.trim()
        ? findTranscriptMatches(searchTurns, compaction, deferredFindQuery, {
            includeThought: findThought,
            includeTools: findTools,
          })
        : [],
    [
      findOpen,
      searchTurns,
      compaction,
      deferredFindQuery,
      findThought,
      findTools,
    ],
  );
  // A new query or a different scope is a different list; the old index would
  // point at a match that is no longer there.
  const findCriteria = searchCriteriaKey(
    deferredFindQuery,
    findThought,
    findTools,
  );
  const findIndex = findCursor.criteria === findCriteria ? findCursor.index : 0;

  const findCurrentIndex =
    findMatches.length === 0 ? -1 : Math.min(findIndex, findMatches.length - 1);
  const findCurrent =
    findCurrentIndex >= 0 ? findMatches[findCurrentIndex] : null;

  const stepFind = useCallback(
    (delta: 1 | -1) => {
      setFindCursor(() => {
        const count = findMatches.length;
        if (count === 0) return { criteria: findCriteria, index: 0 };
        return {
          criteria: findCriteria,
          index: (findIndex + delta + count) % count,
        };
      });
    },
    [findCriteria, findIndex, findMatches.length],
  );

  const openFind = useCallback(() => {
    // Opening pre-fills the selection: it is what the reader wants to look up.
    // Opening again keeps whatever was typed.
    const selected = window.getSelection()?.toString().trim();
    if (selected) setFindQuery(selected);
    setFindOpen(true);
    findBar.current?.focus();
  }, []);

  const closeFind = useCallback(() => setFindOpen(false), []);

  // The bar belongs to the conversation it was opened over.
  useEffect(() => {
    setFindOpen(false);
  }, [activeId]);

  // Escape closes the bar from anywhere while a dialog is not already using it.
  useEffect(() => {
    if (!findOpen || settingsOpen || fullAccessOpen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape' || event.defaultPrevented) return;
      setFindOpen(false);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [findOpen, settingsOpen, fullAccessOpen]);

  useTheme();
  const theme = useThemeStore((s) => s.mode);

  useEffect(() => {
    void init();
  }, [init]);

  // The window's shortcuts, dispatched from one place: the settings panel only
  // writes bindings, so what it shows and what the window does cannot drift.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      // A control that already claimed the key keeps it, a held key counts once,
      // and a settings row recording a binding must not fire the one it replaces.
      if (
        event.defaultPrevented ||
        event.repeat ||
        useShortcutStore.getState().recording
      )
        return;
      const id = actionForEvent(bindings, event);
      if (!id) return;
      event.preventDefault();
      if (id === 'session.new') addSession();
      else if (id === 'chat.find') openFind();
      else setSettingsOpen(true);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [bindings, addSession, openFind]);

  // The window is a webview, and its context menu and select-all are the
  // browser's rather than the app's. The menu is cancelled everywhere; text
  // fields keep select-all because the shortcut belongs to the draft. Copy is
  // left to the browser except inside a message, where the selection is replaced
  // with the markdown it came from.
  useEffect(() => {
    const restoreContextMenu = suppressWebviewContextMenu();
    const restoreSelectAll = suppressSelectAll();
    const restoreCopy = preserveMarkdownWhenCopying();
    return () => {
      restoreContextMenu();
      restoreSelectAll();
      restoreCopy();
    };
  }, []);

  // The catalog the ring needs is the provider store's, which the settings
  // panel only asks for when it opens; the main window wants it from the start.
  useEffect(() => {
    void useProviderStore.getState().load();
  }, []);

  // A conversation on screen keeps the selectors it was given. When the catalog
  // changes, the visible session asks for a fresh copy; the others wait until
  // they are opened, so a change costs one request rather than one per session.
  useEffect(() => {
    refreshOptions();
  }, [providers, refreshOptions]);

  // A draft has no agent session, so it has no selector of its own yet. The
  // provider catalog is what the agent would build one from, and showing it now
  // is how the user can see — and choose — the model the first message will run
  // on. Memoized because `ModelSelect` closes on a new options object, and a
  // draft re-renders for reasons that do not change its choice.
  const isDraft = active?.backendId === null;
  const draftChoice = isDraft
    ? (active?.model?.currentValue ?? defaultModel)
    : null;
  const draftOptions = useMemo(
    () => (isDraft ? draftModelOptions(providers, draftChoice) : null),
    [isDraft, draftChoice, providers],
  );
  const modelOptions = isDraft ? draftOptions : (active?.model ?? null);

  // A draft's thinking choices come from the catalog too, so a level the model
  // does not declare is never offered. A level already chosen is kept when the
  // model still declares it, and falls back to that model's default when not.
  const draftThinking = useMemo(
    () =>
      isDraft
        ? draftThinkingOptions(
            providers,
            draftChoice ?? '',
            active?.thinking?.currentValue ?? null,
          )
        : null,
    [isDraft, draftChoice, active?.thinking?.currentValue, providers],
  );
  const thinkingOptions = isDraft ? draftThinking : (active?.thinking ?? null);

  // The mode the composer shows. A draft has no session, so it shows the mode
  // a new session starts on; a session that has not loaded shows the same one
  // until its reply names the real mode.
  const sandboxMode = active?.sandboxMode ?? DEFAULT_SANDBOX_MODE;

  // Full access removes the OS boundary, so entering it is confirmed first.
  // Switching back needs no confirmation.
  const chooseSandboxMode = useCallback(
    (mode: string) => {
      if (
        mode === 'full-access' &&
        sandboxMode.currentValue !== 'full-access'
      ) {
        setFullAccessOpen(true);
        return;
      }
      setSandboxMode(mode);
    },
    [sandboxMode, setSandboxMode],
  );

  // The ring shows context pressure from the moment the session names a model,
  // not only after the first report: the window comes from the catalog, and
  // occupancy reads as zero until the agent says otherwise. Once reports
  // arrive they speak for themselves, window included.
  const modelRef = active?.model?.currentValue || defaultModel || '';
  const windowSize = useMemo(
    () => contextWindowOf(providers, modelRef),
    [providers, modelRef],
  );
  const usage = useMemo<UsageState | undefined>(
    () =>
      active?.usage ??
      (windowSize
        ? {
            used: 0,
            size: windowSize,
            inputTokens: 0,
            outputTokens: 0,
            cachedInputTokens: 0,
            cacheWriteInputTokens: 0,
            reasoningOutputTokens: 0,
            timedSteps: 0,
            firstTokenMs: 0,
            decodeMs: 0,
            timedOutputTokens: 0,
          }
        : undefined),
    [active?.usage, windowSize],
  );

  const onDraftChange = useCallback(
    (text: string) => setDraft(activeId, text),
    [setDraft, activeId],
  );
  const onAttachmentsChange = useCallback(
    (images: Attachment[]) => setAttachments(activeId, images),
    [setAttachments, activeId],
  );
  const onSend = useCallback(
    (text: string, images: Attachment[]) => sendTurn(text, undefined, images),
    [sendTurn],
  );
  const activeWorkspaceId = active?.id;
  const onWorkspaceChange = useCallback(
    (path: string) => {
      if (activeWorkspaceId) setWorkspace(activeWorkspaceId, path);
    },
    [setWorkspace, activeWorkspaceId],
  );
  const onSettingsClose = useCallback(() => setSettingsOpen(false), []);
  const onFullAccessClose = useCallback(() => setFullAccessOpen(false), []);
  const onMcpOpenChange = useCallback((open: boolean) => setMcpOpen(open), []);
  const onOpenMcp = useCallback(() => setMcpOpen(true), []);
  const onFullAccessConfirm = useCallback(() => {
    setSandboxMode('full-access');
    setFullAccessOpen(false);
  }, [setSandboxMode]);
  const onInitRetry = useCallback(() => {
    setHiddenStartupError(null);
    void init();
  }, [init]);
  const onInitDismiss = useCallback(() => {
    setHiddenStartupError(startupError);
  }, [startupError]);
  // A conversation that failed to open is asked for again from where it failed,
  // which is the load rather than the start that already went through.
  const onRetryLoad = useCallback(() => {
    startLoad(activeId, false);
  }, [activeId]);

  return (
    <div className="flex h-full">
      <ConnectedSidebar mcpOpen={mcpOpen} onMcpOpenChange={onMcpOpenChange} />
      <main className="relative flex min-w-0 flex-1 flex-col">
        <header className="flex h-12 shrink-0 items-center justify-between gap-3 border-b border-border px-5 text-sm font-medium">
          <span className="truncate">
            {active ? displayTitle(active) : 'SrudAgent'}
          </span>
          <div className="flex shrink-0 items-center gap-1">
            {/* The session's model, next to the session it changes. A draft has
                no agent selector yet and is shown the catalog's; a session the
                agent offers no choice for has none at all. */}
            <ModelSelect
              options={modelOptions}
              disabled={reopening}
              onSelect={setModel}
            />
            {/* The level the selected model runs at. A model that declares no
                thinking control has nothing to pick, and the selector hides. */}
            <ThinkingSelect
              options={thinkingOptions}
              disabled={reopening}
              onSelect={setThinking}
            />
            {/* The directory this session works in. A draft can still change
                it; once the agent creates the session its `cwd` is fixed. */}
            {active && (
              <WorkspaceSelect
                cwd={active.cwd}
                editable={canChooseWorkspace(active)}
                disabled={reopening}
                onChange={onWorkspaceChange}
              />
            )}
            <Button
              variant="ghost"
              size="icon"
              onClick={() => setSettingsOpen(true)}
              title={t('settings.open')}
              aria-label={t('settings.open')}
            >
              <Settings className="h-4 w-4" />
            </Button>
          </div>
        </header>
        {/* The transcript's place, holding whichever failure left it empty: a
            start that never happened has nothing to put under a bar, and a
            conversation that would not open must not read as one that never
            started. */}
        {/* The bar floats over the transcript and anchors to its corner, not the
            window's, so equal insets read as equal around it. */}
        <div className="relative flex min-h-0 flex-1 flex-col">
          {findOpen && (
            <TranscriptFindBar
              ref={findBar}
              query={findQuery}
              includeThought={findThought}
              includeTools={findTools}
              matchCount={findMatches.length}
              currentIndex={findCurrentIndex}
              onQueryChange={setFindQuery}
              onToggleThought={() => setFindThought((on) => !on)}
              onToggleTools={() => setFindTools((on) => !on)}
              onNavigate={stepFind}
              onClose={closeFind}
            />
          )}
          {startupError && hiddenStartupError !== startupError ? (
            <div className="flex min-h-0 flex-1 items-center justify-center p-6">
              <ErrorNotice
                layout="card"
                report={startupError}
                title={startupTitle(startupError)}
                actions={[
                  ...(startupError.retryable
                    ? [{ label: t('error.retry'), onSelect: onInitRetry }]
                    : []),
                  { label: t('common.close'), onSelect: onInitDismiss },
                ]}
              />
            </div>
          ) : active?.loadError ? (
            <div className="flex min-h-0 flex-1 items-center justify-center p-6">
              <ErrorNotice
                layout="card"
                report={active.loadError}
                title={t('error.sessionLoad')}
                actions={
                  active.loadError.retryable
                    ? [{ label: t('error.retry'), onSelect: onRetryLoad }]
                    : []
                }
              />
            </div>
          ) : (
            <MessageList
              ref={messageList}
              cwd={active?.cwd}
              turns={active?.turns ?? []}
              compaction={compaction}
              reopening={reopening}
              bottomInset={composerHeight + 38}
              onRegenerate={regenerateTurn}
              onFollowingChange={setAtBottom}
              searchReveal={findOpen ? findCurrent : null}
              searchMatches={findOpen ? findMatches : undefined}
              searchQuery={findOpen ? deferredFindQuery : undefined}
            />
          )}
        </div>
        {/* Busy while a turn runs, and while a session is still being reopened:
            the conversation is arriving then, so a prompt would interleave with
            it. There is no turn to stop in that window, so the stop control does
            nothing until one is open. */}
        <ChatInput
          value={draft}
          onValueChange={onDraftChange}
          attachments={attachments}
          onAttachmentsChange={onAttachmentsChange}
          onSend={onSend}
          onQueue={queueFollowup}
          followups={active?.followups}
          onSteerFollowup={steerFollowup}
          onRemoveFollowup={removeFollowup}
          busy={isBusy(active) || reopening}
          onStop={stopTurn}
          usage={usage}
          onCompact={compactSession}
          compacting={active?.compacting}
          sandboxMode={sandboxMode}
          onSandboxModeSelect={chooseSandboxMode}
          mcpStatus={active?.mcpStatus}
          onOpenMcp={onOpenMcp}
          jobs={active?.jobs}
          onStopJob={stopJob}
          onHeightChange={onComposerHeight}
          showScrollToBottom={!atBottom}
          onScrollToBottom={scrollToBottom}
        />
      </main>
      <SettingsModal open={settingsOpen} onClose={onSettingsClose} />
      <FullAccessModal
        open={fullAccessOpen}
        onClose={onFullAccessClose}
        onConfirm={onFullAccessConfirm}
      />
      <Toaster theme={theme} position="top-center" />
    </div>
  );
}

// The configured window of the model a reference names, or undefined when the
// reference is empty, malformed, or names a model that is gone. A reference is
// spelled `providerId/modelId`; provider ids never carry a slash, so the first
// one splits it — model ids may carry slashes of their own.
function contextWindowOf(
  providers: Provider[],
  reference: string,
): number | undefined {
  const slash = reference.indexOf('/');
  if (slash <= 0) return undefined;
  const provider = providers.find((p) => p.id === reference.slice(0, slash));
  return provider?.models.find((m) => m.id === reference.slice(slash + 1))
    ?.contextWindow;
}

// The list is the only component subscribed to the whole session list. Keeping
// that subscription here leaves the conversation, the composer and the dialogs
// out of writes to sessions that are not on screen.
function ConnectedSidebar({
  mcpOpen,
  onMcpOpenChange,
}: {
  mcpOpen: boolean;
  onMcpOpenChange: (open: boolean) => void;
}) {
  const sessions = useSessionStore((s) => s.sessions);
  const activeId = useSessionStore((s) => s.activeId);
  const deletingIds = useSessionStore((s) => s.deletingIds);
  const unreadIds = useSessionStore((s) => s.unreadIds);
  const select = useSessionStore((s) => s.select);
  const addSession = useSessionStore((s) => s.addSession);
  const renameSession = useSessionStore((s) => s.renameSession);
  const forkSession = useSessionStore((s) => s.forkSession);
  const deleteSession = useSessionStore((s) => s.deleteSession);
  const onNew = useCallback(() => addSession(), [addSession]);

  return (
    <Sidebar
      sessions={sessions}
      activeId={activeId}
      deletingIds={deletingIds}
      unreadIds={unreadIds}
      onSelect={select}
      onNew={onNew}
      onNewInWorkspace={addSession}
      onRename={renameSession}
      onFork={forkSession}
      onDelete={deleteSession}
      mcpOpen={mcpOpen}
      onMcpOpenChange={onMcpOpenChange}
    />
  );
}

export default App;
