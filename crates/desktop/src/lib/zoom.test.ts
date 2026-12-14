// @vitest-environment jsdom
//
// The level lives in a settings file the host owns, so what these tests watch is
// the bridge: a click has to reach the webview and leave the document holding
// the level, in that order.
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { applyZoom, hydrateZoom, useZoomStore } from './zoom';

// The zoom is the webview's, so that is what the tests watch. A record of the calls
// rather than a plain stub, so a test can say what was asked for and not merely that
// something was.
const mocks = vi.hoisted(() => ({
  setZoom: vi.fn(async (_level: number) => {}),
  invoke: vi.fn(
    async (_cmd: string, _args?: unknown): Promise<unknown> => null,
  ),
}));

vi.mock('@tauri-apps/api/webview', () => ({
  getCurrentWebview: () => ({ setZoom: mocks.setZoom }),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }));

beforeEach(() => {
  // Reset rather than clear the calls: a test that installs its own implementation
  // with `mockImplementation` would otherwise leave it in place, and the next test's
  // `applyZoom` would wait forever on a promise that test cannot release.
  mocks.setZoom.mockReset();
  mocks.setZoom.mockImplementation(async (_level: number) => {});
  mocks.invoke.mockClear();
  useZoomStore.setState({ level: 1 });
});

/** The zoom the last save carried, or undefined when nothing was saved. */
function savedZoom(): unknown {
  const saves = mocks.invoke.mock.calls.filter(
    ([cmd]) => cmd === 'settings_save',
  );
  const args = saves[saves.length - 1]?.[1] as
    | { document?: { appearance?: { zoom?: number } } }
    | undefined;
  return args?.document?.appearance?.zoom;
}

describe('hydrate', () => {
  it('takes the level the settings file holds', () => {
    hydrateZoom(1.5);
    expect(useZoomStore.getState().level).toBe(1.5);
  });

  it('falls back to 1 for a level that was never offered', () => {
    // 1.1 sits between 1 and 1.25, so no button could show it as chosen. Honouring
    // it would put the settings in a state they cannot represent.
    hydrateZoom(1.1);
    expect(useZoomStore.getState().level).toBe(1);
  });
});

describe('setLevel', () => {
  it('keeps the level, writes it down, and scales the window', async () => {
    // The three together, because the caller of `setLevel` — a zoom button in the
    // settings — has no reason to know a separate step is needed to make the change
    // visible.
    await useZoomStore.getState().setLevel(2);
    expect(useZoomStore.getState().level).toBe(2);
    expect(savedZoom()).toBe(2);
    expect(mocks.setZoom).toHaveBeenCalledWith(2);
  });

  it('does not record a level the window is not at yet', async () => {
    // The webview call decides what the window looks like, and it is the slow one.
    // Recording first would let the button show as chosen, and the next start would
    // come up at a level that was never applied to the window this time.
    let release: () => void = () => {};
    mocks.setZoom.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );

    // The store is a module singleton, so what "not yet" means is whatever it held
    // a moment ago rather than a hardcoded 1.
    const before = useZoomStore.getState().level;

    const pending = useZoomStore.getState().setLevel(1.5);
    expect(useZoomStore.getState().level).toBe(before);
    expect(savedZoom()).toBeUndefined();

    release();
    await pending;
    expect(useZoomStore.getState().level).toBe(1.5);
    expect(savedZoom()).toBe(1.5);
  });

  it('records only the newest of two clicks that answer out of order', async () => {
    // Two clicks in quick succession leave two webview calls in flight, and they do
    // not promise to answer in order. The store must keep the newest level even
    // when the older call answers last: otherwise the recorded level no longer
    // matches the window, and the next start comes up at the wrong size.
    const gates: Array<() => void> = [];
    mocks.setZoom.mockImplementation(
      () =>
        new Promise<void>((resolve) => {
          gates.push(resolve);
        }),
    );

    const first = useZoomStore.getState().setLevel(1.5);
    const second = useZoomStore.getState().setLevel(2);

    // The newer call answers first, then the older one — the order in which a
    // blind write-back would lose the newer level.
    gates[1]();
    await second;
    expect(useZoomStore.getState().level).toBe(2);
    expect(savedZoom()).toBe(2);

    gates[0]();
    await first;
    expect(useZoomStore.getState().level).toBe(2);
    expect(savedZoom()).toBe(2);
  });
});

describe('applyZoom', () => {
  // `main.tsx` calls this one at startup rather than going through the store, so
  // it is the only thing standing between a saved level and the first paint.
  it('tells the webview the level', async () => {
    await applyZoom(1.25);
    expect(mocks.setZoom).toHaveBeenCalledWith(1.25);
  });

  it('leaves the document unscaled', async () => {
    // Scaling goes through the webview rather than `zoom` on `<html>`, because
    // that would multiply the offset of Radix's fixed-position portals and land
    // a dropdown away from its trigger. jsdom has no layout, so the drift itself
    // cannot be measured here; what can be is that the document stays unscaled.
    await applyZoom(2);
    expect(document.documentElement.style.zoom).toBe('');
  });

  it('reports a refused zoom instead of throwing it at the caller', async () => {
    // Both callers are worse off for a throw: the first paint would have no app at
    // all, and the zoom buttons would lose the level the user just picked.
    // `main.tsx` awaits this one before it renders.
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    mocks.setZoom.mockRejectedValueOnce(new Error('not supported'));

    await expect(applyZoom(1.5)).resolves.toBeUndefined();
    // Reported rather than dropped, so a webview that cannot zoom shows up here
    // instead of looking like a click that did nothing.
    expect(warn).toHaveBeenCalledOnce();

    warn.mockRestore();
  });

  it('keeps the level the user picked even when the zoom is refused', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    mocks.setZoom.mockRejectedValueOnce(new Error('not supported'));

    await useZoomStore.getState().setLevel(1.5);
    expect(useZoomStore.getState().level).toBe(1.5);
    expect(savedZoom()).toBe(1.5);

    warn.mockRestore();
  });
});
