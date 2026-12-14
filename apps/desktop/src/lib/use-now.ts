import { useEffect, useState } from "react";
import { visiblePoll } from "./visible-poll";

/**
 * Re-renders every `ms` while the app window is visible, and at once when it is shown again,
 * so relative times such as "5 minutes ago" keep moving even when no data changed.
 * Returns the time of the last tick.
 */
export function useNow(ms = 30_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => visiblePoll(() => setNow(Date.now()), ms), [ms]);
  return now;
}
