import { useCallback, useEffect, useRef, useState } from "react";
import { ArrowRight, BatteryCharging, BatteryMedium, Info, Keyboard, Mouse, RefreshCw, ScanLine, Search, Usb } from "lucide-react";
import { toast } from "sonner";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardFooter, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Progress } from "@/components/ui/progress";
import { Field, FieldContent, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Switch } from "@/components/ui/switch";
import { BusyIcon, EmptyState, PageHeading, StatusBadge, relativeDate } from "@/components/common";
import { getBatteryStatus, messageFrom, nativeCommand, type BatteryLevel, type BatteryStatus, type Device, type KeyboardSettings } from "@/lib/bridge";
import { singleFlight } from "@/lib/single-flight";
import { visiblePoll } from "@/lib/visible-poll";
import type { Desktop } from "@/lib/use-desktop";

/** The last successful readings the app kept for a device, with when they were read. */
interface DeviceReading { deviceId: string; battery?: BatteryStatus; batteryReadAt?: string; keyboard?: KeyboardSettings; keyboardReadAt?: string }

/** How often the open Devices page checks for connected or removed devices. The check is cheap. */
const DEVICE_CHECK_MS = 2000;

function DeviceIcon({ device }: { device: Device }) {
  return inputKinds(device).includes("mouse") ? <Mouse /> : <Keyboard />;
}

function inputKinds(device: Device): Array<"keyboard" | "mouse"> {
  const reported = (device as Device & { inputKinds?: string[] }).inputKinds ?? device.capabilities;
  return reported.filter((kind): kind is "keyboard" | "mouse" => kind === "keyboard" || kind === "mouse");
}

function inputKindLabel(device: Device): string {
  const kinds = inputKinds(device);
  return kinds.includes("keyboard") && kinds.includes("mouse") ? "Keyboard and mouse" : kinds.includes("mouse") ? "Mouse" : "Keyboard";
}

function displayedName(device: Device): string {
  if (device.name && device.name !== "Connected input device" && device.name !== "HID device") return device.name;
  const kinds = inputKinds(device);
  return kinds.includes("keyboard") && kinds.includes("mouse") ? "HID input device" : kinds.includes("mouse") ? "Mouse HID" : "HID keyboard";
}

function deviceListKey(devices: Device[]): string {
  return devices.map(device => `${device.id}\u0000${device.name}\u0000${device.transport}`).join("\u0001");
}

function canReadBattery(device: Device): boolean {
  return device.isLogitech && device.capabilities.includes("hidpp-settings-candidate");
}

function fnStateLabel(inverted: boolean): string {
  return inverted ? "Fn keys inverted" : "Standard Fn keys";
}

export function Devices({ desktop, onProfiles }: { desktop: Desktop; onProfiles: () => void }) {
  const [search, setSearch] = useState("");
  const [selected, setSelected] = useState<Device | null>(null);
  const [readings, setReadings] = useState<Record<string, DeviceReading>>({});
  const [batchProgress, setBatchProgress] = useState<{ done: number; total: number } | null>(null);
  const [, setClock] = useState(0);
  const alive = useRef(true);
  const stopBatch = useRef(false);
  const allDevices = desktop.snapshot?.devices ?? [];
  const listKey = deviceListKey(allDevices);
  const shownKey = useRef(listKey);
  shownKey.current = listKey;
  const devices = allDevices.filter(device => inputKinds(device).length > 0);
  const filtered = devices.filter(device => `${displayedName(device)} ${inputKindLabel(device)} ${device.manufacturer ?? ""}`.toLocaleLowerCase("en-US").includes(search.toLocaleLowerCase("en-US")));
  const batteryDevices = devices.filter(canReadBattery);
  const { native, refresh } = desktop;
  useEffect(() => { alive.current = true; return () => { alive.current = false; stopBatch.current = true; }; }, []);

  const loadReadings = useCallback(async () => {
    if (!native) return;
    try {
      const list = await nativeCommand<DeviceReading[]>("get_device_readings");
      if (alive.current) setReadings(Object.fromEntries(list.map(reading => [reading.deviceId, reading])));
    } catch { /* Past readings are optional; the dialog still reads live values. */ }
  }, [native]);
  // The backend drops readings of devices that disappear, so reload them with the list.
  useEffect(() => { void loadReadings(); }, [loadReadings, listKey]);

  // Follow plug and unplug while this page is open. The backend answers from its cache unless
  // the set of HID interfaces changed, so this does not re-enumerate devices every time.
  useEffect(() => {
    if (!native) return;
    const check = singleFlight();
    return visiblePoll(() => void check(async () => {
      try {
        const current = await nativeCommand<Device[]>("get_devices");
        if (alive.current && deviceListKey(current) !== shownKey.current) await refresh(true);
      } catch { /* The periodic snapshot reports inventory errors. */ }
    }), DEVICE_CHECK_MS);
  }, [native, refresh]);

  // Keeps "read 3 minutes ago" current.
  useEffect(() => {
    const timer = window.setInterval(() => setClock(value => value + 1), 30000);
    return () => window.clearInterval(timer);
  }, []);

  async function readAllBatteries() {
    if (batchProgress || !batteryDevices.length) return;
    const targets = batteryDevices;
    stopBatch.current = false;
    let read = 0;
    let unavailable = 0;
    let failed = 0;
    setBatchProgress({ done: 0, total: targets.length });
    // One device at a time: HID++ requests share one gate, and a sleeping keyboard can take
    // close to a second to time out. A running read finishes before Stop takes effect.
    for (let index = 0; index < targets.length; index++) {
      if (stopBatch.current) break;
      try {
        const status = await getBatteryStatus(targets[index].id);
        if (status.supported) read++; else unavailable++;
      } catch { failed++; }
      if (!alive.current) return;
      setBatchProgress({ done: index + 1, total: targets.length });
      void loadReadings();
    }
    if (!alive.current) return;
    setBatchProgress(null);
    const parts = [`Read ${read} of ${targets.length} batter${targets.length === 1 ? "y" : "ies"}.`];
    if (unavailable) parts.push(`${unavailable} did not report a level.`);
    if (failed) parts.push(`${failed} could not be read.`);
    if (stopBatch.current) parts.push("Stopped.");
    if (read) toast.success(parts.join(" ")); else toast.info(parts.join(" "));
  }

  return <>
    <PageHeading title="Devices" description="Keyboards and mice detected on this computer.">
      {native && batteryDevices.length ? batchProgress
        ? <Button variant="outline" aria-label={`Stop reading batteries, ${batchProgress.done} of ${batchProgress.total} read`} onClick={() => { stopBatch.current = true; }}><BusyIcon busy />Stop reading ({batchProgress.done} of {batchProgress.total})</Button>
        : <Button variant="outline" disabled={desktop.loading} onClick={() => void readAllBatteries()}><BatteryMedium data-icon="inline-start" />Read batteries</Button> : null}
      <Button variant="outline" disabled={!native || desktop.loading || !!desktop.busy} onClick={() => void desktop.refresh(true, { devices: true })}><RefreshCw data-icon="inline-start" />Refresh devices</Button>
    </PageHeading>
    <div className="content-stack">
      <div className="list-toolbar"><p>{devices.length} device{devices.length === 1 ? "" : "s"}, with interfaces of the same peripheral grouped. The list updates when you connect or remove a device.</p><Field className="search-field"><FieldLabel htmlFor="device-search"><Search aria-hidden="true" />Search devices</FieldLabel><Input id="device-search" placeholder="Name or manufacturer" value={search} onChange={event => setSearch(event.target.value)} /></Field></div>
      {filtered.length ? <div className="hardware-grid">{filtered.map(device => <Card className="hardware-card" key={device.id}>
        <CardHeader className="hardware-card-header"><div className="hardware-card-meta"><span className="item-icon"><DeviceIcon device={device} /></span><Badge variant="outline">{device.transport || "HID"}</Badge></div><CardTitle>{displayedName(device)}</CardTitle><CardDescription>{inputKindLabel(device)}{device.manufacturer ? `, ${device.manufacturer}` : ""}</CardDescription></CardHeader>
        {device.isLogitech ? <ReadingSummary reading={readings[device.id]} /> : null}
        <CardFooter className="hardware-card-footer"><span className="hardware-id">{device.isLogitech ? "Logitech" : `${device.vendorId.toString(16).padStart(4, "0")}:${device.productId.toString(16).padStart(4, "0")}`}</span><Button variant="outline" size="sm" aria-label={`View details for ${displayedName(device)}`} onClick={() => setSelected(device)}>Details<ArrowRight data-icon="inline-end" /></Button></CardFooter>
      </Card>)}</div> : <Card><CardContent className="pt-6"><EmptyState icon={native ? Usb : ScanLine} title={search ? "No devices found" : native ? "No keyboard or mouse detected" : "Devices are available in the desktop app"} description={search ? "Try another name or manufacturer." : native ? "Connect a keyboard or mouse over USB or Bluetooth. It appears here within a few seconds; if not, refresh the list. A receiver may show the generic name reported by the system." : "The browser cannot access system mice and keyboards. Native features require the desktop app."} /></CardContent></Card>}
      <Card><CardHeader><div className="card-heading-row"><div><CardTitle>Device settings</CardTitle><CardDescription>Features available for the detected hardware.</CardDescription></div><StatusBadge active={native && desktop.capabilities.hidInventory}>{native && desktop.capabilities.hidInventory ? "System read" : "Desktop app required"}</StatusBadge></div></CardHeader><CardContent><p className="hardware-summary">On supported Logitech keyboards, open the details to check and change Fn behavior. Battery levels are read only when you ask, and the last reading is shown with its time. Applying profiles, DPI, lighting and other buttons is not available yet.</p></CardContent><CardFooter><Button variant="outline" onClick={onProfiles}>View profiles<ArrowRight data-icon="inline-end" /></Button></CardFooter></Card>
    </div>
    {selected ? <DeviceDialog key={selected.id} device={selected} desktop={desktop} reading={readings[selected.id]} onRead={() => void loadReadings()} onClose={() => setSelected(null)} onProfiles={() => { setSelected(null); onProfiles(); }} /> : null}
  </>;
}

function batterySummary(status: BatteryStatus): string {
  const value = typeof status.percent === "number" ? `${status.percent}%` : status.level ? batteryLevelLabel[status.level] : "";
  return `Battery ${value}${status.charging ? ", charging" : ""}`;
}

/** Past readings on a device card. Each line says when it was read; nothing here is live. */
function ReadingSummary({ reading }: { reading?: DeviceReading }) {
  const battery = reading?.battery?.supported && reading.batteryReadAt ? { status: reading.battery, at: reading.batteryReadAt } : null;
  const fn = reading?.keyboard?.supported && typeof reading.keyboard.fnInversion === "boolean" && reading.keyboardReadAt ? { inverted: reading.keyboard.fnInversion, at: reading.keyboardReadAt } : null;
  if (!battery && !fn) return null;
  return <CardContent className="pt-0"><ul className="flex flex-col gap-1 text-xs text-muted-foreground" aria-label="Last readings">
    {battery ? <li className="flex items-center gap-1.5"><BatteryMedium aria-hidden="true" className="size-3.5 shrink-0" />{batterySummary(battery.status)} · read {relativeDate(battery.at)}</li> : null}
    {fn ? <li className="flex items-center gap-1.5"><Keyboard aria-hidden="true" className="size-3.5 shrink-0" />{fnStateLabel(fn.inverted)} · read {relativeDate(fn.at)}</li> : null}
  </ul></CardContent>;
}

function DeviceDialog({ device, desktop, reading, onRead, onClose, onProfiles }: { device: Device; desktop: Desktop; reading?: DeviceReading; onRead: () => void; onClose: () => void; onProfiles: () => void }) {
  const [keyboard, setKeyboard] = useState<KeyboardSettings | null>(null);
  const [busy, setBusy] = useState<"read" | "write" | null>(null);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(true);
  const requestActive = useRef(false);
  useEffect(() => { alive.current = true; return () => { alive.current = false; }; }, []);
  const lastFn = reading?.keyboard?.supported && typeof reading.keyboard.fnInversion === "boolean" && reading.keyboardReadAt ? { inverted: reading.keyboard.fnInversion, at: reading.keyboardReadAt } : null;

  async function readKeyboard() {
    if (requestActive.current) return;
    requestActive.current = true;
    setBusy("read"); setError(null);
    try {
      const settings = await nativeCommand<KeyboardSettings>("get_keyboard_settings", { deviceId: device.id });
      if (alive.current) setKeyboard(settings);
    } catch (cause) { if (alive.current) setError(messageFrom(cause)); }
    finally { requestActive.current = false; if (alive.current) setBusy(null); onRead(); }
  }

  async function setFnInversion(enabled: boolean) {
    if (requestActive.current) return;
    requestActive.current = true;
    setBusy("write"); setError(null);
    try {
      const settings = await nativeCommand<KeyboardSettings>("set_fn_inversion", { deviceId: device.id, enabled });
      if (alive.current) {
        setKeyboard(settings);
        if (settings.supported && settings.fnInversion === enabled) toast.success("Fn key behavior updated.");
        else setError(settings.reason || "The device did not confirm the new setting. Check again before retrying.");
      }
    } catch (cause) {
      if (alive.current) {
        setKeyboard(null);
        setError(messageFrom(cause));
      }
    } finally { requestActive.current = false; if (alive.current) setBusy(null); onRead(); }
  }

  return <Dialog open onOpenChange={value => { if (!value) onClose(); }}><DialogContent>
    <DialogHeader><div className="dialog-symbol"><DeviceIcon device={device} /></div><DialogTitle>{displayedName(device)}</DialogTitle><DialogDescription>Information provided by the operating system.</DialogDescription></DialogHeader>
    <dl className="details-list"><div><dt>Manufacturer</dt><dd>{device.manufacturer || "Not reported"}</dd></div><div><dt>Connection</dt><dd>{device.transport || "HID"}</dd></div><div><dt>Vendor ID</dt><dd className="mono">0x{device.vendorId.toString(16).padStart(4, "0")}</dd></div><div><dt>Product ID</dt><dd className="mono">0x{device.productId.toString(16).padStart(4, "0")}</dd></div>{device.serialNumber ? <div><dt>Serial number</dt><dd className="mono">{device.serialNumber}</dd></div> : null}<div><dt>Identification</dt><dd>{device.isLogitech ? "Logitech" : "HID"}</dd></div><div><dt>Device ID</dt><dd className="mono">{device.id}</dd></div></dl>
    {device.capabilities.length ? <div className="capabilities-list">{device.capabilities.filter(capability => capability !== "keyboard" && capability !== "mouse").map(capability => <Badge variant="secondary" key={capability}>{capability === "hidpp-settings-candidate" ? "Settings candidate" : capability === "read-only-inventory" ? "System read" : capability.replace("hid-usage-", "HID usage ")}</Badge>)}</div> : null}
    {device.isLogitech && inputKinds(device).includes("keyboard") ? <section className="flex flex-col gap-4" aria-labelledby="keyboard-config-heading">
      <div className="flex items-center justify-between gap-3"><h3 id="keyboard-config-heading" className="text-sm font-medium">Function keys</h3><Badge variant="outline">Logitech</Badge></div>
      {!keyboard ? <><p className="text-xs leading-relaxed text-muted-foreground">{lastFn ? `Last reading: ${fnStateLabel(lastFn.inverted).toLocaleLowerCase("en-US")}, read ${relativeDate(lastFn.at)}. Check again to see the current state or change it.` : "Check the device to see whether it can invert Fn behavior."} Checking does not change your settings.</p><Button variant="outline" disabled={!desktop.native || !!busy} onClick={() => void readKeyboard()}><BusyIcon busy={busy === "read"} />{busy === "read" ? "Checking device…" : "Check settings"}</Button></> : keyboard.supported && typeof keyboard.fnInversion === "boolean" ? <>
        <FieldGroup><Field orientation="horizontal" data-disabled={!!busy}><FieldContent><FieldLabel htmlFor="fn-inversion">Invert Fn keys</FieldLabel><FieldDescription>On: media actions by default, hold Fn for F1 to F12. Off: F1 to F12 by default. The change is sent to this keyboard.</FieldDescription></FieldContent><Switch id="fn-inversion" checked={keyboard.fnInversion} disabled={!!busy} onCheckedChange={enabled => void setFnInversion(enabled)} /></Field></FieldGroup>
        <div className="flex items-center justify-between gap-3"><span className="text-xs text-muted-foreground">{busy === "write" ? "Confirming on device…" : "State read from device"}</span><Button variant="ghost" size="sm" disabled={!!busy} onClick={() => void readKeyboard()}><RefreshCw data-icon="inline-start" />Refresh</Button></div>
      </> : <Alert><Info /><AlertTitle>Setting unavailable</AlertTitle><AlertDescription>{keyboard.reason ? messageFrom(keyboard.reason) : "This device did not report support for inverting Fn keys."}<Button variant="link" size="sm" className="mt-2 p-0" disabled={!!busy} onClick={() => void readKeyboard()}><BusyIcon busy={busy === "read"} />Check again</Button></AlertDescription></Alert>}
      {error ? <Alert variant="destructive"><AlertTitle>Could not complete</AlertTitle><AlertDescription>{error}</AlertDescription></Alert> : null}
    </section> : null}
    {device.isLogitech ? <BatterySection device={device} native={desktop.native} last={reading?.battery?.supported && reading.batteryReadAt ? { status: reading.battery, readAt: reading.batteryReadAt } : undefined} onRead={onRead} /> : null}
    <DialogFooter><Button variant="outline" onClick={onClose}>Close</Button><Button onClick={onProfiles}>View profiles<ArrowRight data-icon="inline-end" /></Button></DialogFooter>
  </DialogContent></Dialog>;
}

const batteryLevelLabel: Record<BatteryLevel, string> = { critical: "Critical", low: "Low", good: "Good", full: "Full" };

function BatterySection({ device, native, last, onRead }: { device: Device; native: boolean; last?: { status: BatteryStatus; readAt: string }; onRead: () => void }) {
  const [battery, setBattery] = useState<BatteryStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const alive = useRef(true);
  useEffect(() => { alive.current = true; return () => { alive.current = false; }; }, []);
  // A reading from this dialog wins; otherwise show the last kept reading, labelled with its time.
  const shown = battery ?? last?.status ?? null;
  const pastReadAt = battery ? null : last?.readAt;

  async function readBattery() {
    if (busy) return;
    setBusy(true); setError(null);
    try {
      const status = await getBatteryStatus(device.id);
      if (alive.current) setBattery(status);
    } catch (cause) { if (alive.current) { setBattery(null); setError(messageFrom(cause)); } }
    finally { if (alive.current) setBusy(false); onRead(); }
  }

  return <section className="flex flex-col gap-3" aria-labelledby="battery-heading">
    <div className="flex items-center justify-between gap-3"><h3 id="battery-heading" className="text-sm font-medium">Battery</h3>{shown?.supported && shown.charging ? <Badge variant="secondary"><BatteryCharging data-icon="inline-start" />{pastReadAt ? "Charging at last reading" : "Charging"}</Badge> : null}</div>
    {shown?.supported ? <div className="flex flex-col gap-2">
      {typeof shown.percent === "number" ? <><div className="flex items-center justify-between gap-3 text-sm"><span>{shown.percent}%</span>{shown.level ? <span className="text-xs text-muted-foreground">{batteryLevelLabel[shown.level]}</span> : null}</div><Progress value={shown.percent} aria-label={`Battery at ${shown.percent}%`} /></> : shown.level ? <p className="text-sm">Level: {batteryLevelLabel[shown.level]}</p> : null}
      <p className="text-xs text-muted-foreground">{shown.externalPower ? "Connected to power." : "On battery."} {pastReadAt ? `Read ${relativeDate(pastReadAt)}. Read again for the current level.` : "Value read from the device."}</p>
    </div> : shown ? <Alert><Info /><AlertTitle>Battery reading unavailable</AlertTitle><AlertDescription>{shown.reason ? messageFrom(shown.reason) : "This device did not report its battery level."}</AlertDescription></Alert>
      : <p className="text-xs leading-relaxed text-muted-foreground">{native ? "Read the battery level directly from the device. Reading does not change any setting." : "Battery reading is only available in the TrapLink desktop app."}</p>}
    <Button variant="outline" disabled={!native || busy} onClick={() => void readBattery()}><BusyIcon busy={busy} />{busy ? "Reading battery…" : shown ? "Read again" : "Read battery"}</Button>
    {error ? <Alert variant="destructive"><AlertTitle>Could not read the battery</AlertTitle><AlertDescription>{error}</AlertDescription></Alert> : null}
  </section>;
}
