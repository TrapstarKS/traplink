import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";
import { messageFrom, nativeAvailable, nativeCommand, noCapabilities, type Capabilities, type DesktopSnapshot } from "./bridge";
import { appVisibility } from "./app-visibility";
import { shareEqual } from "./share-equal";
import { visiblePoll } from "./visible-poll";

type InputStatus = {
  sendingTo: string | null;
  receivingFrom: string | null;
  connectingTo: string | null;
  flowSession: string | null;
};

const sameInput = (a: InputStatus, b: InputStatus) =>
  a.sendingTo === b.sendingTo && a.receivingFrom === b.receivingFrom && a.connectingTo === b.connectingTo && a.flowSession === b.flowSession;

export function useDesktop() {
  const [snapshot, setSnapshot] = useState<DesktopSnapshot | null>(null);
  const [capabilities, setCapabilities] = useState<Capabilities>(noCapabilities);
  const [loading, setLoading] = useState(nativeAvailable);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [inputStatus, setInputStatus] = useState<InputStatus>({ sendingTo: null, receivingFrom: null, connectingTo: null, flowSession: null });
  const inputRevision = useRef(0);
  const snapshotRevision = useRef(0);
  const inFlight = useRef<Promise<void> | null>(null);
  const actions = useRef(new Map<symbol, string>());
  const mounted = useRef(true);

  // An unchanged poll keeps the same objects, so nothing re-renders.
  const keepSnapshot = useCallback((next: DesktopSnapshot) => { setSnapshot(previous => shareEqual(previous, next)); }, []);

  // devices: re-enumerate keyboards and mice instead of using the recent list.
  const refresh = useCallback(async (afterCurrent = false, options?: { devices?: boolean }) => {
    if (!nativeAvailable) return;
    const devices = !!options?.devices;
    if (devices) afterCurrent = true;
    if (inFlight.current) {
      await inFlight.current;
      if (!afterCurrent) return;
      if (inFlight.current) return inFlight.current;
    }
    const request = (async () => {
      try {
        const revision = inputRevision.current;
        const snapshotAt = snapshotRevision.current;
        const [next, input] = await Promise.all([
          nativeCommand<DesktopSnapshot>("get_snapshot", devices ? { refreshDevices: true } : undefined),
          nativeCommand<InputStatus>("get_input_status").catch(() => null),
        ]);
        if (mounted.current) {
          // A snapshot an action returned meanwhile is newer than this one.
          if (snapshotAt === snapshotRevision.current) keepSnapshot(next);
          if (input && revision === inputRevision.current) setInputStatus(current => sameInput(current, input) ? current : input);
          setError(null);
        }
      } catch (err) {
        if (mounted.current) setError(messageFrom(err));
      } finally {
        if (mounted.current) setLoading(false);
      }
    })();
    inFlight.current = request;
    try { await request; } finally { if (inFlight.current === request) inFlight.current = null; }
  }, [keepSnapshot]);

  /** Shows a snapshot a command just returned, instead of reading another one. */
  const apply = useCallback((next: DesktopSnapshot) => {
    snapshotRevision.current += 1;
    if (mounted.current) { keepSnapshot(next); setError(null); }
    return next;
  }, [keepSnapshot]);

  useEffect(() => {
    mounted.current = true;
    if (!nativeAvailable) return () => { mounted.current = false; };
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen<InputStatus>("input-status-changed", ({ payload }) => {
      if (disposed) return;
      inputRevision.current++;
      setInputStatus(payload);
    }).then(stop => { if (disposed) stop(); else unlisten = stop; })
      .catch(() => { /* The periodic snapshot also refreshes input status. */ });
    void refresh();
    void nativeCommand<Capabilities>("get_capabilities").then(value => {
      if (mounted.current) setCapabilities(value);
    }).catch(err => { if (mounted.current) setError(messageFrom(err)); });
    // Stops while the window is hidden, including in the tray, and catches up when shown.
    const stopPoll = visiblePoll(() => void refresh(), 5000, appVisibility);
    const onFocus = () => { void refresh(); };
    window.addEventListener("focus", onFocus);
    return () => { disposed = true; unlisten?.(); mounted.current = false; stopPoll(); window.removeEventListener("focus", onFocus); };
  }, [refresh]);

  // refresh: false when the action already applied the snapshot it returned.
  const run = useCallback(async <T,>(name: string, action: () => Promise<T>, success?: string, options?: { concurrent?: boolean; refresh?: boolean }): Promise<T | undefined> => {
    if (actions.current.size && !options?.concurrent) {
      toast.info("Wait for the current action to finish.");
      return undefined;
    }
    const token = Symbol(name);
    actions.current.set(token, name);
    setBusy(name);
    try {
      const value = await action();
      if (options?.refresh !== false) await refresh(true);
      if (success) toast.success(success);
      return value;
    } catch (err) {
      toast.error(messageFrom(err));
      return undefined;
    } finally {
      actions.current.delete(token);
      if (mounted.current) setBusy(actions.current.values().next().value ?? null);
    }
  }, [refresh]);

  const returnControl = useCallback((peerId: string, session: string) =>
    run("release-flow", () => nativeCommand("release_flow_control", { peerId, session }),
      "Flow control released.", { concurrent: true }), [run]);

  return useMemo(() => ({ snapshot, capabilities, inputStatus, loading, error, busy, refresh, apply, run, returnControl, native: nativeAvailable }),
    [snapshot, capabilities, inputStatus, loading, error, busy, refresh, apply, run, returnControl]);
}

export type Desktop = ReturnType<typeof useDesktop>;
