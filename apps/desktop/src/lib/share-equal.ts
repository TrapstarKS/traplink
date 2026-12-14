// Keep this file free of Tauri imports: it is unit tested under Node.

function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (typeof value !== "object" || value === null) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

/**
 * Returns `next`, reusing every part of `previous` that is deeply equal. A poll that found no
 * change returns `previous` itself, so React skips the re-render, and a change keeps the
 * unchanged parts (for example the profile list) as the same objects. One walk, no strings.
 */
export function shareEqual<T>(previous: unknown, next: T): T {
  if (Object.is(previous, next)) return previous as T;
  if (Array.isArray(previous) && Array.isArray(next)) {
    let same = previous.length === next.length;
    const shared = next.map((item, index) => {
      const value = shareEqual(previous[index], item);
      if (value !== previous[index]) same = false;
      return value;
    });
    return (same ? previous : shared) as T;
  }
  if (isPlainObject(previous) && isPlainObject(next)) {
    const keys = Object.keys(next);
    let same = keys.length === Object.keys(previous).length;
    const shared: Record<string, unknown> = {};
    for (const key of keys) {
      const value = shareEqual(previous[key], next[key]);
      if (value !== previous[key] || !(key in previous)) same = false;
      shared[key] = value;
    }
    return (same ? previous : shared) as T;
  }
  return next;
}
