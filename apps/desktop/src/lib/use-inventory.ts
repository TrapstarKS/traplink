import { useCallback, useEffect, useRef, useState } from "react";
import { messageFrom, nativeCommand, type Device } from "./bridge";
import { shareEqual } from "./share-equal";
import { visiblePoll } from "./visible-poll";

// A slow peripheral must not delay connection status, settings or emergency stop.
// Only the device list and the profile editor need a live inventory.
export function useInventory(native: boolean) {
  const [devices, setDevices] = useState<Device[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const request = useRef<symbol | null>(null);
  const scan = useCallback(async (force = false) => {
    if (!native || (request.current && !force)) return;
    const token = Symbol();
    request.current = token;
    if (force) setRefreshing(true);
    try {
      const next = await nativeCommand<Device[]>("get_devices", { force });
      if (request.current !== token) return;
      setDevices(previous => shareEqual(previous, next));
      setError(null);
    } catch (err) {
      if (request.current === token) setError(messageFrom(err));
    } finally {
      if (request.current === token) {
        request.current = null;
        setRefreshing(false);
      }
    }
  }, [native]);

  useEffect(() => {
    if (!native) return;
    void scan();
    const stop = visiblePoll(() => void scan(), 2000);
    return () => { request.current = null; stop(); };
  }, [native, scan]);

  return { devices: devices ?? [], loading: native && !devices && !error, refreshing, error, scan };
}
