import { useEffect, useRef, useState, type FormEvent } from "react";
import { ArrowRight, CloudDownload, CloudUpload, KeyRound } from "lucide-react";
import { Spinner } from "@/components/ui/spinner";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Select, SelectContent, SelectGroup, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { formatBytes, formattedDate, relativeDate } from "@/components/common";
import { checkCloudBackup, discardCloudBackupDownload, messageFrom, recoverCloudBackup, saveCloudBackup, utf8Length, type CloudBackupStatus, type CloudPhase } from "@/lib/bridge";
import type { Desktop } from "@/lib/use-desktop";
import { useNow } from "@/lib/use-now";

type Remote = { state: "checking" } | { state: "ready"; status: CloudBackupStatus | null } | { state: "error"; message: string };

const phaseLabels: Record<CloudPhase, string> = {
  encrypting: "Encrypting…",
  uploading: "Uploading…",
  verifying: "Verifying…",
  downloading: "Downloading…",
  decrypting: "Decrypting…",
  saving: "Saving locally…",
};

/** "Saved 3 days ago from Studio PC · 2.1 KB", with only the parts the server reported. */
function SavedCopy({ status }: { status: CloudBackupStatus }) {
  useNow(); // Keeps "2 minutes ago" labels moving while nothing else changes.
  const source = status.fromThisComputer ? "this computer" : status.savedBy;
  return <>Saved{status.updatedAt ? <> <time dateTime={status.updatedAt} title={formattedDate(status.updatedAt)}>{relativeDate(status.updatedAt)}</time></> : null}{source ? ` from ${source}` : ""}{status.bytes != null ? ` · ${formatBytes(status.bytes)}` : ""}.</>;
}

function RemoteCopy({ remote, action, onRetry }: { remote: Remote | null; action: "upload" | "download"; onRetry: () => void }) {
  if (!remote) return null;
  if (remote.state === "checking") return <p className="cloud-backup-note flex items-center gap-2" role="status"><Spinner />Checking your account for a saved copy…</p>;
  if (remote.state === "error") return action === "download"
    ? <Alert variant="destructive"><AlertTitle>Couldn't check your account</AlertTitle><AlertDescription><p>{remote.message}</p><Button type="button" variant="outline" size="sm" onClick={onRetry}>Try again</Button></AlertDescription></Alert>
    : <p className="cloud-backup-note">Couldn't check the copy saved in your account. {remote.message}</p>;
  if (!remote.status) return <p className="cloud-backup-note" role="status">{action === "upload" ? "No copy is saved in your account yet. This will be the first one." : "No copy is saved in your account yet. Save one from a computer that has your profiles."}</p>;
  return <p className="cloud-backup-note" role="status">{action === "upload" ? "Replaces the copy in your account. " : "Copy in your account: "}<SavedCopy status={remote.status} /></p>;
}

export function CloudBackup({ desktop, onAccount }: { desktop: Desktop; onAccount: () => void }) {
  const [action, setAction] = useState<"upload" | "download" | null>(null);
  const [backupId, setBackupId] = useState("");
  const [passphrase, setPassphrase] = useState("");
  const [confirmation, setConfirmation] = useState("");
  const [working, setWorking] = useState(false);
  const [phase, setPhase] = useState<CloudPhase | null>(null);
  const [remote, setRemote] = useState<Remote | null>(null);
  const submitting = useRef(false);
  const checkRequest = useRef(0);
  const backups = desktop.snapshot?.backups ?? [];
  const connected = !!desktop.snapshot?.account;
  const supported = !!desktop.capabilities.cloudBackups;
  const passphraseValid = Array.from(passphrase).length >= 12 && utf8Length(passphrase) <= 1024 && !!passphrase.trim();
  const nothingToRecover = action === "download" && (remote?.state !== "ready" || !remote.status);
  const { refresh } = desktop;

  // The encrypted copy kept for the Recover dialog is dropped when the dialog closes or this
  // page goes away. Only ciphertext is kept, never the passphrase.
  useEffect(() => () => { checkRequest.current += 1; void discardCloudBackupDownload().catch(() => {}); }, []);

  async function check(next: "upload" | "download") {
    const current = ++checkRequest.current;
    setRemote({ state: "checking" });
    try {
      const status = await checkCloudBackup(next === "download");
      if (current === checkRequest.current) setRemote({ state: "ready", status });
      else if (next === "download") void discardCloudBackupDownload().catch(() => {});
    } catch (error) {
      if (current !== checkRequest.current) return;
      setRemote({ state: "error", message: messageFrom(error) });
      // A rejected credential signs this computer out, so show that state.
      void refresh(true);
    }
  }
  function open(next: "upload" | "download") {
    if (next === "upload") setBackupId(backups[0]?.id ?? "");
    setPhase(null); setAction(next); void check(next);
  }
  function close() {
    if (working) return;
    if (action === "download") void discardCloudBackupDownload().catch(() => {});
    checkRequest.current += 1;
    setAction(null); setRemote(null); setPassphrase(""); setConfirmation("");
  }
  async function submit(event: FormEvent) {
    event.preventDefault(); if (submitting.current || !action || !passphraseValid || nothingToRecover || (action === "upload" && (!backupId || passphrase !== confirmation))) return;
    submitting.current = true;
    setWorking(true);
    try {
      const result = await desktop.run("cloud-backup", async () => {
        if (action === "upload") return saveCloudBackup(backupId, passphrase, setPhase);
        return recoverCloudBackup(passphrase, setPhase);
      }, action === "upload" ? "Encrypted copy saved to your account." : "Copy recovered and saved locally. You can restore it anytime.");
      if (result) { setAction(null); setRemote(null); }
    } finally { setPassphrase(""); setConfirmation(""); setWorking(false); setPhase(null); submitting.current = false; }
  }
  return <Card>
    <CardHeader><CardTitle>Account backup</CardTitle><CardDescription>An encrypted copy, protected by a passphrase only you know.</CardDescription></CardHeader><CardContent className="cloud-backup-content">
    <div className="cloud-backup-actions"><Button variant="outline" disabled={!connected || !supported || !backups.length || !!desktop.busy} onClick={() => open("upload")}><CloudUpload data-icon="inline-start"/>Save to account</Button><Button variant="outline" disabled={!connected || !supported || !!desktop.busy} onClick={() => open("download")}><CloudDownload data-icon="inline-start"/>Recover from account</Button></div>
    {!connected ? <div className="cloud-backup-note"><p>Connect your account to use online backup. Your local backups remain available.</p><Button variant="link" onClick={onAccount}>Open my account<ArrowRight data-icon="inline-end" /></Button></div> : !supported ? <p className="cloud-backup-note">Online backup isn't available in this version yet.</p> : <p className="cloud-backup-note">One copy per account. Saving a new one replaces the previous one. Local backups are kept.</p>}
    </CardContent><Dialog open={action !== null} onOpenChange={value => { if (!value) close(); }}><DialogContent><DialogHeader><DialogTitle>{action === "upload" ? "Save encrypted copy" : "Recover encrypted copy"}</DialogTitle><DialogDescription>{action === "upload" ? "Choose the local backup and a passphrase. Keep this passphrase to recover on another computer." : "Use the same passphrase you chose when saving. The copy will be added to your local backups without changing your current profiles."}</DialogDescription></DialogHeader><form onSubmit={submit}><FieldGroup>{action ? <RemoteCopy remote={remote} action={action} onRetry={() => void check(action)} /> : null}{action === "upload" && <Field><FieldLabel htmlFor="cloud-backup-id">Local backup</FieldLabel><Select value={backupId} onValueChange={setBackupId} disabled={working}><SelectTrigger id="cloud-backup-id"><SelectValue placeholder="Choose a backup"/></SelectTrigger><SelectContent><SelectGroup>{backups.map(backup => <SelectItem key={backup.id} value={backup.id}>{backup.name}</SelectItem>)}</SelectGroup></SelectContent></Select></Field>}<Field data-invalid={!!passphrase && !passphraseValid}><FieldLabel htmlFor="backup-passphrase">Passphrase</FieldLabel><Input id="backup-passphrase" aria-invalid={!!passphrase && !passphraseValid} type="password" autoComplete="off" maxLength={1024} value={passphrase} onChange={event => setPassphrase(event.target.value)} required disabled={working}/><FieldDescription>{action === "download" ? "If the passphrase is wrong, try again right away: the downloaded copy is kept until you close this dialog." : "Use a unique passphrase with at least 12 characters and up to 1024 bytes. Keep it to recover the backup."}</FieldDescription></Field>{action === "upload" && <Field data-invalid={!!confirmation && confirmation !== passphrase}><FieldLabel htmlFor="backup-passphrase-confirm">Confirm passphrase</FieldLabel><Input id="backup-passphrase-confirm" aria-invalid={!!confirmation && confirmation !== passphrase} type="password" autoComplete="off" maxLength={1024} value={confirmation} onChange={event => setConfirmation(event.target.value)} required disabled={working}/>{confirmation && confirmation !== passphrase ? <FieldDescription>Passphrases must match.</FieldDescription> : null}</Field>}<Alert><KeyRound/><AlertDescription>{action === "upload" ? "This replaces the previous online copy. Use a long passphrase and keep it somewhere safe." : "Recovering adds a local copy. Your current profiles are kept until you choose to restore."}</AlertDescription></Alert></FieldGroup><DialogFooter className="mt-6"><Button type="button" variant="outline" onClick={close} disabled={working}>Cancel</Button><Button type="submit" disabled={working || !passphraseValid || nothingToRecover || (action === "upload" && (!backupId || confirmation !== passphrase))}>{working && <Spinner data-icon="inline-start"/>}{working && phase ? phaseLabels[phase] : action === "upload" ? "Encrypt and save" : "Recover copy"}</Button></DialogFooter></form></DialogContent></Dialog>
  </Card>;
}
