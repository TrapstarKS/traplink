import type { VisibilitySource } from "./window-visibility";

let fallback: VisibilitySource | null = null;

/** Makes polls that pass no source follow `source`, so they also stop while in the tray. */
export function setDefaultVisibility(source: VisibilitySource): void {
  fallback = source;
}

/**
 * Calls `load` every `ms` while `source` is visible, and once right away when it becomes
 * visible again. Without a source it follows the app window (see `setDefaultVisibility`).
 * Returns a cleanup function.
 */
export function visiblePoll(load: () => void, ms: number, source: VisibilitySource = fallback ?? document): () => void {
  const timer = setInterval(() => { if (!source.hidden) load(); }, ms);
  const onVisibility = () => { if (!source.hidden) load(); };
  source.addEventListener("visibilitychange", onVisibility);
  return () => { clearInterval(timer); source.removeEventListener("visibilitychange", onVisibility); };
}
