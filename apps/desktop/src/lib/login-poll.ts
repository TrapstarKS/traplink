// Keep this file free of Tauri imports: it is unit tested under Node.

/** The check that is still running for one sign-in, shared when the poll restarts. */
export type LoginCheck<T> = { key: number; promise: Promise<T> } | null;

/**
 * Checks a pending sign-in again and again until it ends. The native check waits until the
 * server allows the next one, so a new check starts as soon as the previous one answers,
 * and there is never a second schedule that could skip turns or trigger slow_down.
 *
 * Only one check runs per sign-in `key`: a restarted poll (for example by React StrictMode)
 * waits for the running check instead of starting another, so its answer is not lost.
 * `minGapMs` keeps a check that answers at once from turning into a busy loop.
 */
export function startLoginPoll<T extends { status: string }>(options: {
  key: number;
  check: () => Promise<T>;
  running: { current: LoginCheck<T> };
  onDone: (result: T) => void;
  onError: (error: unknown) => void;
  minGapMs?: number;
  now?: () => number;
  wait?: (ms: number) => Promise<void>;
}): () => void {
  const { key, running, minGapMs = 1000 } = options;
  const now = options.now ?? (() => Date.now());
  const wait = options.wait ?? (ms => new Promise<void>(resolve => setTimeout(resolve, ms)));
  let stopped = false;
  const check = () => {
    if (running.current?.key === key) return running.current.promise;
    const entry: { key: number; promise: Promise<T> } = { key, promise: options.check() };
    running.current = entry;
    const clear = () => { if (running.current === entry) running.current = null; };
    entry.promise.then(clear, clear);
    return entry.promise;
  };
  void (async () => {
    while (!stopped) {
      const started = now();
      let result: T;
      try { result = await check(); }
      catch (error) { if (!stopped) options.onError(error); return; }
      if (stopped) return;
      if (result.status !== "pending") { options.onDone(result); return; }
      const rest = minGapMs - (now() - started);
      if (rest > 0) await wait(rest);
    }
  })();
  return () => { stopped = true; };
}
