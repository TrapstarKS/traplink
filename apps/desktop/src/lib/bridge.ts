import { Channel, invoke, isTauri } from "@tauri-apps/api/core";
import type { Backup, Peer, Profile, Snapshot } from "@traplink/shared";

export type { Backup, Device, KeyMapping, PairingInvite, Platform, Profile, Settings, Snapshot, Transfer } from "@traplink/shared";
export interface ConnectedPeer extends Peer { flowClipboard?: boolean; permissions?: { clipboard: boolean; files: boolean; input?: boolean } }
export interface DesktopSnapshot extends Omit<Snapshot, "peers"> { peers: ConnectedPeer[]; warnings?: string[]; warningsDismissible?: boolean }
export interface Capabilities {
  cloudBackups?: boolean;
  hidInventory: boolean;
  logitechConfiguration: boolean;
  profileMappingApplication: boolean;
  lanPairing: boolean;
  clipboardSharing: boolean;
  fileSharing: boolean;
  inputSharing: boolean;
  flowEdgeSwitching?: boolean;
  startOnLogin: boolean;
}
export interface LoginStart { verificationUri: string; userCode: string; expiresIn: number; interval: number }
export interface LoginResult { status: "pending" | "authorized" | "expired" | "denied"; account?: Snapshot["account"] }
export interface KeyboardSettings { deviceId: string; supported: boolean; fnInversion?: boolean; reason?: string; protocol?: string; featureId?: string }
export type BatteryLevel = "critical" | "low" | "good" | "full";
export interface BatteryStatus { deviceId: string; supported: boolean; percent?: number; level?: BatteryLevel; charging?: boolean; externalPower?: boolean; featureId?: string; reason?: string }
export interface RemapProfileState { id: string; applied: boolean; reason?: "device_filter" | null; ignored: number[] }
export interface RemapStatus {
  supported: boolean; reason?: string | null; enabled: boolean; running: boolean; hookInstalled: boolean;
  activeApp?: string | null; paused: boolean; activeProfiles: Array<{ id: string; name: string }>; profiles: RemapProfileState[];
}
export interface RunningApp { exe: string; title: string }
export const nativeAvailable = isTauri();
export function getBatteryStatus(deviceId: string): Promise<BatteryStatus> {
  return nativeCommand<BatteryStatus>("get_battery_status", { deviceId });
}
export const noCapabilities: Capabilities = {
  hidInventory: false, logitechConfiguration: false, profileMappingApplication: false,
  lanPairing: false, clipboardSharing: false, fileSharing: false, inputSharing: false, flowEdgeSwitching: false, startOnLogin: false,
};

export function nativeCommand<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!nativeAvailable) return Promise.reject(new Error("This action is available in the TrapLink desktop app."));
  return invoke<T>(command, args);
}

export async function chooseFile(): Promise<string | null> {
  return nativeCommand<string | null>("select_file");
}

export async function chooseDirectory(): Promise<string | null> {
  return nativeCommand<string | null>("select_folder");
}

function backupFileName(name: string): string {
  return `${name.replace(/[^\p{L}\p{N} _-]/gu, "").slice(0, 80) || "traplink-backup"}.json`;
}

export async function chooseBackupDestination(name: string): Promise<string | null> {
  return nativeCommand<string | null>("select_backup_destination", { defaultName: backupFileName(name) });
}

/** Opens the native save dialog and writes the backup there. Resolves false when cancelled. */
export function saveBackupFile(id: string, name: string): Promise<boolean> {
  return nativeCommand<boolean>("save_backup_file", { id, defaultName: backupFileName(name) });
}

export interface AccountDevice {
  id: string;
  name: string;
  platform: "windows" | "macos" | "unknown";
  appVersion: string;
  createdAt: string;
  lastSeenAt: string;
  expiresAt: string;
  revokedAt: string | null;
  current: boolean;
}

export function listAccountDevices(): Promise<AccountDevice[]> {
  return nativeCommand<AccountDevice[]>("list_account_devices");
}

/** Resolves true when the revoked device was this computer, which is then signed out. */
export function revokeAccountDevice(id: string): Promise<boolean> {
  return nativeCommand<boolean>("revoke_account_device", { id });
}

export type CloudPhase = "encrypting" | "uploading" | "verifying" | "downloading" | "decrypting" | "saving";
/** The account's saved copy as the server describes it; null fields were not reported. */
export interface CloudBackupStatus { updatedAt: string | null; bytes: number | null; fromThisComputer: boolean; savedBy: string | null }

/**
 * Reads the account's saved copy (null when there is none). With `keep`, the encrypted copy
 * stays in memory so recovering after a mistyped passphrase does not download it again.
 */
export function checkCloudBackup(keep: boolean): Promise<CloudBackupStatus | null> {
  return nativeCommand<CloudBackupStatus | null>("check_cloud_backup", { keep });
}

function phaseChannel(onPhase: (phase: CloudPhase) => void): Channel<CloudPhase> {
  const channel = new Channel<CloudPhase>();
  channel.onmessage = onPhase;
  return channel;
}

export function saveCloudBackup(id: string, passphrase: string, onPhase: (phase: CloudPhase) => void): Promise<{ updatedAt: string; bytes: number }> {
  if (!nativeAvailable) return nativeCommand("save_cloud_backup_with_progress");
  return nativeCommand("save_cloud_backup_with_progress", { id, passphrase, progress: phaseChannel(onPhase) });
}

export function recoverCloudBackup(passphrase: string, onPhase: (phase: CloudPhase) => void): Promise<Backup> {
  if (!nativeAvailable) return nativeCommand("recover_cloud_backup");
  return nativeCommand<Backup>("recover_cloud_backup", { passphrase, progress: phaseChannel(onPhase) });
}

/** Drops the encrypted copy kept by `checkCloudBackup(true)`. */
export function discardCloudBackupDownload(): Promise<void> {
  return nativeCommand<void>("discard_cloud_backup_download");
}

export function messageFrom(error: unknown): string {
  const text = typeof error === "string" ? error : error instanceof Error ? error.message : "";
  // The rules below replace the whole message, so keep which computer missed the copy.
  const copy = /^The last copy did not reach (.+?): (.+)$/s.exec(text);
  if (copy) return `The last copy didn't reach ${copy[1]}. ${messageFrom(copy[2])}`;
  const known: Array<[RegExp, string]> = [
    [/sign-in expired or was revoked/i, "This computer's sign-in expired or was revoked. Sign in again."],
    [/no longer on your account/i, "This device is no longer on your account. Refresh the list."],
    [/Device name must contain .*without control characters/i, "Use a computer name with 1 to 80 characters, without tabs or line breaks."],
    [/invitation.*expired|invitation was cancelled or expired/i, "This invitation expired or was cancelled. Create a new one on the computer you want to connect."],
    [/invitation version is not supported/i, "Update TrapLink on both computers and create a new invitation."],
    [/invitation expiry is invalid/i, "Check the date and time on both computers and create a new invitation."],
    [/invitation is too long|invitation is invalid|complete TrapLink invitation|invitation.*(?:security key|duplicate addresses|local addresses)/i, "Paste the full invitation generated by TrapLink. If the error persists, create a new invitation."],
    [/No private network address is available/i, "Connect this computer to the local network and try creating the invitation again."],
    [/Cannot pair this computer with itself|Cannot connect a computer to itself/i, "This invitation belongs to this computer. Paste it on the other computer."],
    [/Invalid HID device ID|device (?:is no longer|not found|was disconnected)|device was not found/i, "The device was disconnected. Refresh the list and try again."],
    [/change could not be confirmed/i, "The keyboard may have received the change but didn't confirm it. Read the settings again."],
    [/does not expose a supported battery feature/i, "This device doesn't report battery support to TrapLink."],
    [/battery feature reports a (?:charging|thermal) error|invalid battery/i, "The device reported a battery or charging problem."],
    [/battery feature (?:returned|did not report)|battery reading requires/i, "The device returned battery data TrapLink can't reliably read."],
    [/Another keyboard settings request/i, "Wait for the current keyboard request to finish before trying again."],
    [/Cannot open this HID\+\+|HID access is unavailable/i, "The system blocked access to this interface. Close any other device manager and check system permissions."],
    [/Select this keyboard's vendor HID\+\+ collection/i, "This is a standard key interface. Open this keyboard's interface marked as a settings candidate."],
    [/HID report descriptor|connection type cannot be verified/i, "This interface doesn't provide enough information to configure the keyboard safely."],
    [/does not answer HID|did not answer HID|HID communication failed/i, "The keyboard didn't respond. Wake or reconnect it and try again."],
    [/requires HID\+\+ 2|HID\+\+ 1.0/i, "This keyboard uses an HID++ version that doesn't support this control."],
    [/receiver|Unifying|Bolt receiver/i, "This receiver doesn't support direct configuration in this version. Connect a compatible keyboard directly over USB or Bluetooth and try again."],
    [/HID\+\+.*(?:not supported|unsupported)|unsupported.*HID\+\+|function inversion.*(?:not supported|unsupported)|does not support.*Fn/i, "This device doesn't report support for configuring Fn keys through TrapLink."],
    [/^Cannot reach peer/i, "Couldn't reach the other computer. Open TrapLink there and make sure both computers are on the same network, then try again."],
    // Network and session timeouts must match before the generic device timeout below.
    [/Connection timed out\. Confirm both computers|Connection attempt timed out/i, "Couldn't connect in time. Confirm both computers are on the same network and the firewall allows TrapLink."],
    [/Input control timed out/i, "The control session ended. Start control again."],
    [/did not confirm Flow/i, "The other computer didn't confirm Flow in time. Try again."],
    [/timed out|timeout|did not respond/i, "The device didn't respond in time. Check the connection and try again."],
    [/Cannot decrypt this backup/i, "Couldn't open the backup. Check the passphrase and try again."],
    [/passphrase.*12|at least 12 characters/i, "Use a passphrase of at least 12 characters and up to 1024 bytes."],
    [/5 MiB cloud limit|Cloud backup size limit/i, "This backup exceeds the 5 MiB online backup limit. Use local export instead."],
    [/Document exceeds the 8 MiB|unsupported TrapLink backup|Invalid TrapLink document/i, "Choose a valid TrapLink backup up to 8 MiB."],
    [/Backup name must contain/i, "Use a backup name with 1 to 80 characters."],
    [/Profile name must contain|Device name must contain/i, "Use a name with 1 to 80 characters."],
    [/Each mapping needs/i, "Fill in the key and action for each mapping, up to 80 bytes per field."],
    [/at most 128 mappings/i, "A profile can have up to 128 mappings."],
    [/already exists|os error 80|os error 183/i, "A file already exists at this location. Choose another name to keep the existing backup."],
    [/Sign in.*cloud|Sign in again/i, "Sign in again to use online backup."],
    [/Cannot reach authentication server|error sending request|connection refused|failed to connect/i, "Couldn't reach the server. Check your connection and the server address in Preferences."],
    [/Peer disconnected|Peer is not connected|not connected to peer/i, "The other computer is disconnected. Reconnect it to continue."],
    [/File sharing requires the global switch/i, "Turn on Files in Preferences and allow files for this pair on both computers."],
    [/Clipboard sharing requires the global switch/i, "Turn on Clipboard in Preferences and allow text for this pair on both computers."],
    [/Clipboard text exceeds 24 KiB/i, "The text exceeds the 24 KiB limit of the TrapLink version on the other computer. Update it there, copy a shorter selection or send a file."],
    [/Clipboard text exceeds 16 MiB/i, "The text exceeds the 16 MiB limit. Copy a shorter selection or send a file."],
    [/Another application is using the clipboard/i, "Another app is keeping the clipboard busy. If this continues, close clipboard managers and copy again."],
    [/clipboard is changing/i, "An app is still changing the clipboard. Copy again if this continues."],
    [/Clipboard has no supported content/i, "Copy text, an image or files first, then try again."],
    [/Cannot open copied file/i, "TrapLink couldn't open the copied files. To share a folder, compress it and copy the compressed file."],
    [/sharing its clipboard right now|clipboard transfer is finishing|copy is still on its way to this computer/i, "Another copy is still on its way between these computers. Try again in a moment."],
    [/Peer did not acknowledge the request/i, "The other computer didn't answer in time. Check that it is awake and on the same network."],
    [/Input requires the global switch/i, "The other computer hasn't allowed mouse and keyboard from this computer yet."],
    [/Input permission was declined/i, "The other computer declined mouse and keyboard control. Try again in 30 seconds."],
    [/permission request for this computer is already waiting/i, "A permission request is already waiting for an answer on the other computer."],
    [/older TrapLink that cannot ask/i, "Update TrapLink on the other computer, or allow mouse and keyboard from this computer there manually."],
    [/Nobody answered the input permission/i, "Nobody answered the request on the other computer. Try again."],
    [/This permission request expired/i, "This request expired. Ask again from the other computer."],
    [/These settings exist only on macOS/i, "These settings are only available on macOS."],
    [/Cannot register the Ctrl\+Alt\+Escape/i, "Couldn't register the Ctrl + Alt + Esc emergency shortcut. Mouse and keyboard stay off."],
    [/Input access is unavailable/i, "The system blocked input control. On macOS, allow TrapLink in System Settings > Privacy & Security > Accessibility."],
    [/Start focused control first|Input control is not active|Input control timed out/i, "The control session ended. Start control again."],
    [/Remapping is available only on Windows/i, "Remapping isn't supported on this platform yet."],
    [/install (the )?global (mouse and keyboard )?(capture|hook)/i, "Windows didn't allow installing mouse and keyboard capture. Remapping stays off."],
    [/Choose a regular file.*128/i, "Choose a file up to 128 MiB."],
    [/Choose an absolute downloads folder/i, "Choose a valid folder for received files."],
    [/Use HTTPS for authentication/i, "Use an HTTPS address without credentials, query or fragment. HTTP is allowed only on the local computer."],
  ];
  return known.find(([pattern]) => pattern.test(text))?.[1] ?? (text || "Couldn't complete this action. Try again.");
}

export function utf8Length(value: string): number { return new TextEncoder().encode(value).length; }

export function profilePayload(profile: Profile): { profile: Profile } { return { profile }; }
