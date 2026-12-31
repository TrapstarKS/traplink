import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { whenVisible, windowAwareVisibility } from '../../desktop/src/lib/window-visibility';
import { setDefaultVisibility, visiblePoll } from '../../desktop/src/lib/visible-poll';

class FakeDocument extends EventTarget {
  hidden = false;
  focused = true;
  hasFocus() { return this.focused; }
}

function setup(initiallyVisible: boolean, focused: boolean) {
  const doc = new FakeDocument();
  doc.focused = focused;
  const win = new EventTarget();
  let visible = initiallyVisible;
  const isWindowVisible = vi.fn(async () => visible);
  const source = windowAwareVisibility(doc, win, isWindowVisible, 5000);
  return { doc, win, source, isWindowVisible, setVisible: (value: boolean) => { visible = value; } };
}

describe('windowAwareVisibility', () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  it('stops polls while the window is hidden in the tray and catches up when it is shown', async () => {
    const { doc, win, source, setVisible } = setup(true, true);
    const load = vi.fn();
    const stop = visiblePoll(load, 5000, source);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(load).toHaveBeenCalledTimes(2);

    // Closing to the tray hides the window and takes focus away, but the page stays "visible".
    setVisible(false); doc.focused = false;
    win.dispatchEvent(new Event('blur'));
    await vi.advanceTimersByTimeAsync(300);
    expect(source.hidden).toBe(true);
    expect(doc.hidden).toBe(false);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(load).toHaveBeenCalledTimes(2);

    // Showing the window from the tray focuses it: polling resumes with an immediate load.
    setVisible(true); doc.focused = true;
    win.dispatchEvent(new Event('focus'));
    expect(source.hidden).toBe(false);
    expect(load).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(5000);
    expect(load).toHaveBeenCalledTimes(4);
    stop(); source.dispose();
  });

  it('starts hidden when launched to the tray and notices a window shown without focus', async () => {
    const { source, isWindowVisible, setVisible } = setup(false, false);
    await vi.advanceTimersByTimeAsync(0);
    expect(source.hidden).toBe(true);
    const shown = vi.fn();
    source.addEventListener('visibilitychange', shown);
    setVisible(true);
    await vi.advanceTimersByTimeAsync(5000);
    expect(source.hidden).toBe(false);
    expect(shown).toHaveBeenCalledTimes(1);
    expect(isWindowVisible).toHaveBeenCalledTimes(2);
    source.dispose();
  });

  it('does not ask the window while it has focus, and follows document.hidden', async () => {
    const { doc, source, isWindowVisible } = setup(true, true);
    await vi.advanceTimersByTimeAsync(30_000);
    expect(isWindowVisible).not.toHaveBeenCalled();
    const changed = vi.fn();
    source.addEventListener('visibilitychange', changed);
    doc.hidden = true; doc.dispatchEvent(new Event('visibilitychange'));
    expect(source.hidden).toBe(true);
    expect(changed).toHaveBeenCalledTimes(1);
    source.dispose();
  });

  it('makes polls without a source follow the window', async () => {
    const { doc, win, source, setVisible } = setup(true, true);
    setDefaultVisibility(source);
    const load = vi.fn();
    const stop = visiblePoll(load, 1000);
    setVisible(false); doc.focused = false;
    win.dispatchEvent(new Event('blur'));
    await vi.advanceTimersByTimeAsync(10_000);
    expect(load).not.toHaveBeenCalled();
    stop(); source.dispose();
  });

  it('ignores an answer that arrives after the window was focused again', async () => {
    const doc = new FakeDocument();
    doc.focused = false;
    const win = new EventTarget();
    let answer: (visible: boolean) => void = () => {};
    const source = windowAwareVisibility(doc, win, () => new Promise<boolean>(resolve => { answer = resolve; }), 5000);
    win.dispatchEvent(new Event('focus'));
    answer(false);
    await vi.advanceTimersByTimeAsync(0);
    expect(source.hidden).toBe(false);
    source.dispose();
  });
});

describe('whenVisible', () => {
  class Source extends EventTarget {
    constructor(public hidden: boolean) { super(); }
    set(hidden: boolean) { this.hidden = hidden; this.dispatchEvent(new Event('visibilitychange')); }
  }

  it('waits for the window to be shown and then acts once', () => {
    const source = new Source(true);
    const action = vi.fn();
    whenVisible(source, action, new AbortController().signal);
    source.dispatchEvent(new Event('visibilitychange'));
    expect(action).not.toHaveBeenCalled();
    source.set(false); source.set(true); source.set(false);
    expect(action).toHaveBeenCalledTimes(1);
  });

  it('acts at once in a visible window and never after an abort', () => {
    const action = vi.fn();
    whenVisible(new Source(false), action, new AbortController().signal);
    expect(action).toHaveBeenCalledTimes(1);
    const source = new Source(true);
    const owner = new AbortController();
    whenVisible(source, action, owner.signal);
    owner.abort();
    source.set(false);
    whenVisible(new Source(false), action, owner.signal);
    expect(action).toHaveBeenCalledTimes(1);
  });
});
