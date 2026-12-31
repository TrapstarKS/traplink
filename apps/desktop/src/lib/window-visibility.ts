// Keep this file free of Tauri imports: it is unit tested under Node.

/** Something that is hidden or not and fires "visibilitychange" when that changes. */
export type VisibilitySource = EventTarget & { readonly hidden: boolean };

type DocumentLike = EventTarget & { readonly hidden: boolean; hasFocus(): boolean };

/** Runs `action` now, or as soon as the window is shown, unless `signal` aborts first. */
export function whenVisible(source: VisibilitySource, action: () => void, signal: AbortSignal) {
  if (signal.aborted) return;
  if (!source.hidden) { action(); return; }
  const shown = () => {
    if (source.hidden) return;
    source.removeEventListener("visibilitychange", shown);
    action();
  };
  source.addEventListener("visibilitychange", shown, { signal });
}

class CombinedVisibility extends EventTarget {
  constructor(private readonly read: () => boolean, readonly dispose: () => void) { super(); }
  get hidden() { return this.read(); }
}

/**
 * Hidden when the page is hidden or the native window is. On Windows, hiding TrapLink to the
 * tray does not mark the page hidden, so polls would keep running in the background.
 * `isWindowVisible` asks the native window: once at start, shortly after the window loses
 * focus, and every `checkMs` while it is not focused. A focused window is always visible.
 */
export function windowAwareVisibility(doc: DocumentLike, win: EventTarget, isWindowVisible: () => Promise<boolean>, checkMs = 5000): VisibilitySource & { dispose(): void } {
  let windowHidden = false;
  let last = doc.hidden;
  let asking = false;
  // Answers to questions asked before the window was focused are out of date.
  let focusCount = 0;
  let blurTimer: ReturnType<typeof setTimeout> | undefined;
  const hidden = () => doc.hidden || windowHidden;
  const update = () => {
    const now = hidden();
    if (now === last) return;
    last = now;
    source.dispatchEvent(new Event("visibilitychange"));
  };
  const ask = () => {
    if (asking) return;
    asking = true;
    const asked = focusCount;
    isWindowVisible().then(visible => {
      if (asked !== focusCount) return;
      windowHidden = !visible;
      update();
    }, () => { /* Keep the last answer; the next check asks again. */ }).finally(() => { asking = false; });
  };
  const onFocus = () => { focusCount += 1; windowHidden = false; update(); };
  // Hiding to the tray also takes focus away; give the window a moment to finish hiding.
  const onBlur = () => { clearTimeout(blurTimer); blurTimer = setTimeout(ask, 250); };
  const timer = setInterval(() => { if (!doc.hidden && !doc.hasFocus()) ask(); }, checkMs);
  const dispose = () => {
    clearInterval(timer); clearTimeout(blurTimer);
    doc.removeEventListener("visibilitychange", update);
    win.removeEventListener("focus", onFocus); win.removeEventListener("blur", onBlur);
  };
  const source = new CombinedVisibility(hidden, dispose);
  doc.addEventListener("visibilitychange", update);
  win.addEventListener("focus", onFocus);
  win.addEventListener("blur", onBlur);
  if (!doc.hasFocus()) ask();
  return source;
}
