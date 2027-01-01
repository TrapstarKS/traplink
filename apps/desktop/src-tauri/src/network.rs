use crate::{
    clipboard::Written,
    identity::{fingerprint, NOISE_PAIR, NOISE_RECONNECT},
    input::Ended,
    model::*,
    state::Core,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::Hasher,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch, Semaphore},
};
use uuid::Uuid;

mod follow;
pub(crate) use follow::{
    control_came_home, follow_clipboard, set_off, sharing_ended, stay_ended, Departure,
};
use follow::{Arriving, Verdict};
pub use follow::{ClipboardFollow, CopyStatus, Share, Stay};

const MAX_FRAME: usize = 65_535;
const MAX_FILE: u64 = 128 * 1024 * 1024;
/// Room for PNG headers, chunk and zlib framing beyond the pixel rows.
const PNG_FRAMING: u64 = 1024 * 1024;
const CHUNK: usize = 24 * 1024;
/// The longest text that fits one message, which is all that peers before
/// `link::CLIPBOARD_FOLLOWS` accept.
const MAX_CLIPBOARD: usize = 24 * 1024;
/// The longest text that is streamed. It is held in memory on both computers.
const MAX_LONG_TEXT: usize = 16 * 1024 * 1024;
const TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const INVITATION_PREFIX: &str = "traplink:v1:";
const MAX_INVITATION_LENGTH: usize = 2048;
const MAX_INVITATION_CANDIDATES: usize = 8;
const INVITATION_LIFETIME: Duration = Duration::from_secs(300);
// The joining computer checks the expiry against its own clock. The inviting
// computer still enforces the real lifetime with its monotonic clock.
const INVITATION_CLOCK_SKEW: Duration = Duration::from_secs(120);
// Leftovers from a crash or forced restart are removed on a later start.
const STALE_RECEIVE_FILES: Duration = Duration::from_secs(24 * 60 * 60);
// Bounds the memory used to recognize transfers a peer has already refused.
const REFUSED_TRANSFERS: usize = 32;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(12);
/// Connections in both directions that open this close together were dialled at
/// the same time, before either computer knew of the other's.
const CROSSED_DIALS: Duration = Duration::from_secs(3);
const OTHER_IDENTITY: &str = "Another computer answered at this address. Make sure the computer you want is on with TrapLink open. If TrapLink was reinstalled there, forget it here and pair again.";
const REJECTED: &str = "The other computer answered but no longer accepts this one. Create a new invitation there and pair again.";
const DIRECT_ATTEMPT: Duration = Duration::from_secs(4);
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);
const MAX_SCAN_SUBNETS: usize = 4;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EncodedInvitation {
    candidates: Vec<String>,
    key: String,
    public_key: String,
    expires_at: i64,
}
struct ParsedInvitation {
    candidates: Vec<SocketAddr>,
    key: [u8; 32],
    public_key: [u8; 32],
}

fn decode_invitation(invitation: &str, now: i64) -> Result<ParsedInvitation, String> {
    if invitation.len() > MAX_INVITATION_LENGTH {
        return Err("The invitation is too long. Copy a new invitation from TrapLink.".into());
    }
    let invitation = invitation.trim();
    let value = if let Some(value) = invitation.strip_prefix(INVITATION_PREFIX) {
        value
    } else if invitation.starts_with("traplink:") {
        return Err(
            "This invitation version is not supported. Update TrapLink on both computers.".into(),
        );
    } else {
        return Err("Paste the complete TrapLink invitation, starting with traplink:v1:.".into());
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "The invitation is invalid. Copy the complete invitation again.")?;
    let encoded: EncodedInvitation = serde_json::from_slice(&bytes)
        .map_err(|_| "The invitation is invalid. Copy the complete invitation again.")?;
    if encoded.expires_at <= now {
        return Err("This invitation has expired. Create a new one on the other computer.".into());
    }
    if encoded.expires_at
        > now.saturating_add((INVITATION_LIFETIME + INVITATION_CLOCK_SKEW).as_secs() as i64)
    {
        return Err("The invitation expiry is invalid. Check both computer clocks and create a new invitation.".into());
    }
    if encoded.candidates.is_empty() || encoded.candidates.len() > MAX_INVITATION_CANDIDATES {
        return Err("The invitation must contain between 1 and 8 local addresses.".into());
    }
    let mut candidates = Vec::with_capacity(encoded.candidates.len());
    for candidate in encoded.candidates {
        let address = allowed_address(&candidate)?;
        if candidates.contains(&address) {
            return Err("The invitation contains duplicate addresses.".into());
        }
        candidates.push(address);
    }
    let decode_key = |value: &str| -> Result<[u8; 32], String> {
        URL_SAFE_NO_PAD
            .decode(value)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| "The invitation contains an invalid security key.".into())
    };
    Ok(ParsedInvitation {
        candidates,
        key: decode_key(&encoded.key)?,
        public_key: decode_key(&encoded.public_key)?,
    })
}

fn encode_invitation(encoded: &EncodedInvitation) -> Result<String, String> {
    let bytes = serde_json::to_vec(encoded).map_err(|_| "Cannot create invitation.")?;
    let invitation = format!("{INVITATION_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    decode_invitation(&invitation, chrono::Utc::now().timestamp())?;
    Ok(invitation)
}

pub struct Invite {
    pub code: String,
    pub key: [u8; 32],
    pub expires: Instant,
    reserved: bool,
}
struct InviteReservation {
    core: Arc<Core>,
    key: Option<[u8; 32]>,
}
impl Drop for InviteReservation {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            if let Ok(mut guard) = self.core.invite.lock() {
                if let Some(invite) = guard.as_mut().filter(|i| i.key == key) {
                    invite.reserved = false;
                }
            }
        }
    }
}
pub struct Session {
    pub tx: mpsc::Sender<Outgoing>,
    pub cancel: watch::Sender<bool>,
    pub generation: Uuid,
    pub rtt_ms: Arc<AtomicU32>,
    pub farewell: Arc<AtomicBool>,
    pub protocol: u32,
    /// Whether this computer opened the connection, and when it was ready.
    dialled: bool,
    opened: Instant,
    pub(crate) clipboard: Arc<ClipboardActivity>,
    /// Outgoing transfers the peer refused after accepting them, with its reason.
    refused: Arc<Mutex<VecDeque<(String, String)>>>,
}
impl Session {
    pub fn new(tx: mpsc::Sender<Outgoing>, cancel: watch::Sender<bool>, generation: Uuid) -> Self {
        Self {
            tx,
            cancel,
            generation,
            rtt_ms: Arc::new(AtomicU32::new(0)),
            farewell: Arc::new(AtomicBool::new(false)),
            protocol: crate::link::PROTOCOL,
            dialled: false,
            opened: Instant::now(),
            clipboard: Default::default(),
            refused: Default::default(),
        }
    }
    fn stop_untagged(&self) {
        self.notify_stop(Wire::ControlStop, true);
    }
    pub(crate) fn notify_input_stop(&self, active: bool) {
        let message = if self.protocol >= crate::link::SCOPED_FLOW {
            Wire::EmergencyStop
        } else {
            Wire::ControlStop
        };
        self.notify_stop(message, active);
    }
    fn notify_stop(&self, message: Wire, active: bool) {
        if self
            .tx
            .try_send(Outgoing {
                message,
                result: None,
            })
            .is_err()
            && active
        {
            let _ = self.cancel.send(true);
        }
    }
}
pub struct Outgoing {
    pub message: Wire,
    pub result: Option<oneshot::Sender<Result<(), String>>>,
}

fn note_refusal(refused: &Mutex<VecDeque<(String, String)>>, request: String, error: String) {
    if let Ok(mut refused) = refused.lock() {
        if refused.len() >= REFUSED_TRANSFERS {
            refused.pop_front();
        }
        refused.push_back((request, error));
    }
}
fn take_refusal(refused: &Mutex<VecDeque<(String, String)>>, request: &str) -> Option<String> {
    let mut refused = refused.lock().ok()?;
    let index = refused.iter().position(|(id, _)| id == request)?;
    refused.remove(index).map(|(_, error)| error)
}

/// Clipboard work in flight on one connection.
#[derive(Default)]
pub(crate) struct ClipboardActivity {
    /// A copy the peer is sending that is not on the clipboard yet.
    incoming: Mutex<Option<Arriving>>,
    /// An automatic share to the peer is running.
    outgoing: AtomicBool,
}

/// Holds the automatic-share slot of a connection until the send ends.
struct AutomaticShare(Arc<ClipboardActivity>);
impl AutomaticShare {
    fn begin(activity: &Arc<ClipboardActivity>) -> Option<Self> {
        activity
            .outgoing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()?;
        Some(Self(activity.clone()))
    }
}
impl Drop for AutomaticShare {
    fn drop(&mut self) {
        self.0.outgoing.store(false, Ordering::SeqCst);
    }
}

/// The reply to a clipboard the peer sends while this computer's automatic
/// share to it runs.
const SHARING_OWN_CLIPBOARD: &str = "The other computer is sharing its clipboard right now.";
const FINISHING_CLIPBOARD: &str = "Another clipboard transfer is finishing.";
const TOO_MANY_TRANSFERS: &str = "File exceeds 128 MiB or too many transfers are active.";
const TOO_MANY_REQUESTS: &str = "Too many requests pending.";
const NO_CONTENT: &str = "Clipboard has no supported content.";
const NOT_CONNECTED: &str = "Peer is not connected.";
const DISCONNECTED: &str = "Peer disconnected.";
const INVITE_OVER: &str = "Pairing invitation was cancelled or expired.";
/// The receiver syncs a whole file to its drive before it answers. A slow USB
/// stick takes minutes for a large one, and a lost connection ends the wait.
const SAVING: Duration = Duration::from_secs(10 * 60);
/// The reply to an automatic share that would replace something newer.
const NEWER_COPY: &str = "The other computer has a newer copy.";
/// The reply to a long copy that does not need to travel again.
const ALREADY_THERE: &str = "The other computer already has this copy.";
/// An app changes the clipboard while TrapLink reads it.
const CHANGING: &str = "The clipboard is changing.";
/// Refuses a clipboard from `id` while this computer's automatic share to it
/// runs, unless it is clear which one is newer. Switching back quickly would
/// otherwise swap the two clipboards: the peer's older copy lands here before
/// this copy reaches the peer.
fn refuse_while_sharing(core: &Core, id: &str, share: Option<Share>) -> Result<(), String> {
    match session(core, id) {
        Ok(link)
            if !follow::in_order(core, share) && link.clipboard.outgoing.load(Ordering::SeqCst) =>
        {
            Err(SHARING_OWN_CLIPBOARD.into())
        }
        _ => Ok(()),
    }
}

/// Identifies clipboard content without keeping it.
#[derive(Clone, PartialEq, Eq)]
enum ClipboardDigest {
    Text(u64),
    Image {
        width: usize,
        height: usize,
        hash: u64,
    },
    Files(Vec<(PathBuf, u64, Option<SystemTime>)>),
}
impl ClipboardDigest {
    /// The kind of content, as the app names it to the person.
    fn content(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Image { .. } => "picture",
            Self::Files(_) => "files",
        }
    }
}
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}
async fn image_digest(
    width: usize,
    height: usize,
    rgba: Vec<u8>,
) -> Result<(Vec<u8>, ClipboardDigest), String> {
    tokio::task::spawn_blocking(move || {
        let hash = hash_bytes(&rgba);
        (
            rgba,
            ClipboardDigest::Image {
                width,
                height,
                hash,
            },
        )
    })
    .await
    .map_err(|_| "Clipboard task failed.".to_string())
}
async fn files_digest(paths: &[PathBuf]) -> Option<ClipboardDigest> {
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let meta = tokio::fs::metadata(path).await.ok()?;
        files.push((path.clone(), meta.len(), meta.modified().ok()));
    }
    Some(ClipboardDigest::Files(files))
}
async fn content_digest(content: crate::clipboard::Content) -> Option<ClipboardDigest> {
    use crate::clipboard::Content;
    match content {
        Content::Text(text) => Some(ClipboardDigest::Text(hash_bytes(text.as_bytes()))),
        Content::Image {
            width,
            height,
            rgba,
        } => image_digest(width, height, rgba).await.ok().map(|(_, d)| d),
        Content::Files(paths) => files_digest(&paths).await,
    }
}

#[derive(Default)]
struct PeerClipboard {
    /// Content both computers hold after the last transfer between them.
    synced: Vec<ClipboardDigest>,
    /// Whether that transfer came from the peer. This computer reads its own
    /// clipboard, so it knows that copy is still here. A copy it sent may
    /// since have been replaced on the peer without TrapLink seeing it.
    received: bool,
    /// The clipboard's change counter while it held content from `synced`. A
    /// different value means that something was copied here since, even if it
    /// was the same content again.
    sequence: Option<u64>,
    /// Whether an unchanged counter is enough to skip the next share. Text
    /// this computer sent is always sent again, and copied files can change on
    /// disk while the clipboard stays the same.
    settled: bool,
}

/// Remembers per peer what the last clipboard transfer left on both computers.
#[derive(Default)]
pub struct ClipboardLedger(Mutex<HashMap<String, PeerClipboard>>);
impl ClipboardLedger {
    /// Whether an automatic share of `digest` to `peer` can be skipped. Text
    /// this computer sent is always sent again: it is small, and the peer may
    /// hold another copy by now. Content that came from the peer is not
    /// echoed, unless the user copied it again: the peer may have moved on.
    fn is_synced(&self, peer: &str, digest: &ClipboardDigest, sequence: Option<u64>) -> bool {
        self.0.lock().is_ok_and(|peers| {
            peers.get(peer).is_some_and(|p| {
                let copied_again =
                    matches!((p.sequence, sequence), (Some(then), Some(now)) if then != now);
                p.synced.contains(digest)
                    && !copied_again
                    && (p.received || !matches!(digest, ClipboardDigest::Text(_)))
            })
        })
    }
    /// Whether `digest` is on this clipboard since the last transfer with
    /// `peer`, judged by the change counter.
    fn holds(&self, peer: &str, digest: &ClipboardDigest, sequence: Option<u64>) -> bool {
        self.0.lock().is_ok_and(|peers| {
            peers.get(peer).is_some_and(|p| {
                sequence.is_some() && p.sequence == sequence && p.synced.contains(digest)
            })
        })
    }
    /// Whether the clipboard still holds what the peer has too, judged by the
    /// change counter alone, so the share needs no read.
    fn unchanged(&self, peer: &str, sequence: u64) -> bool {
        self.0.lock().is_ok_and(|peers| {
            peers
                .get(peer)
                .is_some_and(|p| p.settled && p.sequence == Some(sequence))
        })
    }
    /// Whether `peer` got other content while the clipboard stayed the same.
    fn outdated(&self, peer: &str, digest: &ClipboardDigest, sequence: u64) -> bool {
        self.0.lock().is_ok_and(|peers| {
            peers
                .get(peer)
                .is_some_and(|p| p.sequence == Some(sequence) && !p.synced.contains(digest))
        })
    }
    /// The change counter after the last transfer with `peer`.
    #[cfg(test)]
    fn sequence(&self, peer: &str) -> Option<u64> {
        self.0.lock().ok()?.get(peer)?.sequence
    }
    /// `current` is what the clipboard holds now, with the change counter
    /// read along with it.
    fn record(
        &self,
        peer: &str,
        synced: Vec<ClipboardDigest>,
        received: bool,
        current: Option<(&ClipboardDigest, Option<u64>)>,
    ) {
        let settled = current.is_some_and(|(digest, _)| match digest {
            ClipboardDigest::Image { .. } => true,
            ClipboardDigest::Text(_) => received,
            ClipboardDigest::Files(_) => false,
        });
        if let Ok(mut peers) = self.0.lock() {
            peers.insert(
                peer.to_owned(),
                PeerClipboard {
                    synced,
                    received,
                    sequence: current.and_then(|(_, sequence)| sequence),
                    settled,
                },
            );
        }
    }
}

/// Matches only the names TrapLink gives its own temporary receive files.
fn is_partial_name(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.strip_suffix(".part"))
        .and_then(|id| Uuid::parse_str(id).ok().map(|uuid| uuid.to_string() == id))
        .unwrap_or(false)
}
/// Removes TrapLink's own partial `.<uuid>.part` files older than
/// `older_than` from the receive folder. Copied-file folders, symbolic links
/// and every other entry are left alone: users may keep received copies.
fn sweep_receive_folder(directory: &Path, older_than: Duration, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= older_than);
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|_| old) else {
            continue;
        };
        if meta.file_type().is_file() && is_partial_name(name) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn receive_folder(core: &Core) -> Result<PathBuf, String> {
    Ok(PathBuf::from(
        core.data
            .lock()
            .map_err(|_| "Settings lock unavailable.")?
            .settings
            .download_directory
            .clone(),
    )
    .join("TrapLink"))
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FlowPacket {
    Input {
        event: InputEvent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caps_lock: Option<bool>,
    },
    Keepalive,
    Return {
        entry: f64,
    },
    Stop,
}

impl FlowPacket {
    fn into_wire(self, session: Option<Uuid>) -> Wire {
        if let Some(session) = session {
            return Wire::Flow {
                session,
                packet: self,
            };
        }
        match self {
            Self::Input { event, .. } => Wire::Input { event },
            Self::Keepalive => Wire::InputKeepalive,
            Self::Return { entry } => Wire::FlowReturn { entry },
            Self::Stop => Wire::ControlStop,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub enum ClipboardFormat {
    /// Raw RGBA, as every rich peer accepts.
    Image {
        width: usize,
        height: usize,
    },
    Files(Vec<(String, u64)>),
    /// UTF-8 text that does not fit one message. Only sent to peers at
    /// `link::CLIPBOARD_FOLLOWS` or later: older ones cannot parse it.
    Text,
    /// A PNG of a `width` by `height` picture. Only sent to peers at
    /// `link::PNG_CLIPBOARD` or later: older ones cannot parse it.
    Png {
        width: usize,
        height: usize,
    },
}

impl ClipboardFormat {
    /// The kind of content, as the app names it to the person.
    fn content(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image { .. } | Self::Png { .. } => "picture",
            Self::Files(_) => "files",
        }
    }
    fn validate(&self, bytes: u64) -> Result<(), String> {
        let valid = match self {
            Self::Image { width, height } => {
                *width > 0
                    && *height > 0
                    && width.checked_mul(*height).and_then(|n| n.checked_mul(4))
                        == usize::try_from(bytes).ok()
            }
            // The decoded picture is held to the same limit as a raw one. A received PNG
            // is staged in memory, so its size must also fit the declared picture: even
            // a 16-bit PNG that did not compress at all only adds a byte per row and a
            // little zlib and chunk framing.
            Self::Png { width, height } => {
                let raw = width
                    .checked_mul(*height)
                    .and_then(|n| n.checked_mul(4))
                    .map(|n| n as u64);
                bytes > 0
                    && *width > 0
                    && *height > 0
                    && raw.is_some_and(|raw| {
                        raw <= MAX_FILE && bytes <= raw * 2 + 2 * *height as u64 + PNG_FRAMING
                    })
            }
            Self::Text => bytes > 0 && bytes <= MAX_LONG_TEXT as u64,
            Self::Files(files) => {
                !files.is_empty()
                    && files.len() <= 32
                    && files.iter().all(|(name, _)| safe_file_name(name).is_ok())
                    && distinct_names(files.iter().map(|(name, _)| name.as_str()))
                    && files
                        .iter()
                        .try_fold(0u64, |total, (_, n)| total.checked_add(*n))
                        == Some(bytes)
            }
        };
        if valid && bytes <= MAX_FILE {
            Ok(())
        } else {
            Err("Invalid clipboard dimensions, file list or size (maximum 128 MiB).".into())
        }
    }
}

/// Copied files land in one folder, and Windows and macOS folders usually
/// ignore letter case.
fn distinct_names<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = HashSet::new();
    names
        .into_iter()
        .all(|name| seen.insert(name.to_lowercase()))
}

fn permit_transfer(core: &Core, id: &str, format: Option<&ClipboardFormat>) -> Result<(), String> {
    if format.is_some() {
        permit(core, id, false)?;
    }
    if !matches!(
        format,
        Some(ClipboardFormat::Image { .. } | ClipboardFormat::Png { .. } | ClipboardFormat::Text)
    ) {
        permit(core, id, true)?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Wire {
    Hello {
        id: String,
        name: String,
        platform: String,
        port: u16,
        #[serde(default)]
        protocol: u32,
    },
    Clipboard {
        request: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share: Option<Share>,
    },
    FileStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clipboard: Option<ClipboardFormat>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share: Option<Share>,
        request: String,
        name: String,
        bytes: u64,
    },
    FileChunk {
        request: String,
        data: String,
    },
    FileEnd {
        request: String,
    },
    FileAbort {
        request: String,
    },
    Ack {
        request: String,
        error: Option<String>,
    },
    ControlStart {
        request: String,
    },
    ControlStop,
    EmergencyStop,
    Input {
        event: InputEvent,
    },
    InputKeepalive,
    FlowStart {
        request: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Uuid>,
        edge: FlowEdge,
        entry: f64,
        clipboard: bool,
        /// Puts what is copied during the visit in order with other copies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stay: Option<Stay>,
    },
    FlowReturn {
        entry: f64,
    },
    Flow {
        session: Uuid,
        packet: FlowPacket,
    },
    Ping,
    Probe {
        id: u64,
    },
    ProbeReply {
        id: u64,
    },
    Goodbye,
    InputConsent {
        request: String,
        #[serde(default)]
        flow: bool,
    },
}

pub fn create_invite(core: &Arc<Core>) -> Result<PairingInvite, String> {
    create_invite_for_addresses(core, core.addresses())
}

fn create_invite_for_addresses(
    core: &Arc<Core>,
    addresses: Vec<String>,
) -> Result<PairingInvite, String> {
    let identity = core
        .identity
        .as_ref()
        .ok_or("OS credential store is unavailable. Pairing is disabled.")?;
    if !core.listening.load(Ordering::Relaxed) {
        return Err(
            "The local listener is not running. Check the warning and port setting.".into(),
        );
    }
    let mut key = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    let code = URL_SAFE_NO_PAD.encode(key);
    let candidates: Vec<_> = addresses
        .into_iter()
        .take(MAX_INVITATION_CANDIDATES)
        .collect();
    let address = candidates.first().cloned().ok_or(
        "No private network address is available. Connect this computer to your local network and try again.",
    )?;
    let expires_at =
        chrono::Utc::now() + chrono::Duration::seconds(INVITATION_LIFETIME.as_secs() as i64);
    let invitation = encode_invitation(&EncodedInvitation {
        candidates,
        key: code.clone(),
        public_key: URL_SAFE_NO_PAD.encode(&identity.public),
        expires_at: expires_at.timestamp(),
    })?;
    *core
        .invite
        .lock()
        .map_err(|_| "Pairing lock unavailable.")? = Some(Invite {
        code: code.clone(),
        key,
        expires: Instant::now() + INVITATION_LIFETIME,
        reserved: false,
    });
    Ok(PairingInvite {
        invitation,
        code,
        address,
        expires_at: expires_at.to_rfc3339(),
        fingerprint: fingerprint(&identity.public),
    })
}
pub fn cancel_invite(core: &Arc<Core>) {
    if let Ok(mut invite) = core.invite.lock() {
        *invite = None;
    }
}

fn allowed_address(address: &str) -> Result<SocketAddr, String> {
    let address: SocketAddr = address
        .parse()
        .map_err(|_| "Use a numeric local address and port, for example 192.168.1.20:48372.")?;
    let allowed = match address.ip() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    };
    if !allowed || address.port() < 1024 {
        return Err(
            "Pairing is limited to local/private IP addresses and ports above 1023.".into(),
        );
    }
    Ok(address)
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, String> {
    let len = reader
        .read_u32()
        .await
        .map_err(|_| DISCONNECTED.to_string())? as usize;
    if len == 0 || len > MAX_FRAME {
        return Err("Invalid network frame length.".into());
    }
    let mut frame = vec![0u8; len];
    reader
        .read_exact(&mut frame)
        .await
        .map_err(|_| "Peer disconnected during a message.".to_string())?;
    Ok(frame)
}
async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &[u8]) -> Result<(), String> {
    if frame.is_empty() || frame.len() > MAX_FRAME {
        return Err("Network message exceeds the frame limit.".into());
    }
    let mut buffer = Vec::with_capacity(4 + frame.len());
    buffer.extend_from_slice(&(frame.len() as u32).to_be_bytes());
    buffer.extend_from_slice(frame);
    write_prefixed(writer, &buffer).await
}
async fn write_prefixed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    buffer: &[u8],
) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(3), writer.write_all(buffer))
        .await
        .map_err(|_| "Peer stopped reading; connection closed.".to_string())?
        .map_err(|_| "Cannot write to peer.".to_string())
}
async fn write_wire<W: AsyncWrite + Unpin>(
    stream: &mut W,
    noise: &mut snow::TransportState,
    message: &Wire,
) -> Result<(), String> {
    let mut batch = FrameBatch::default();
    batch.push(noise, message)?;
    batch.flush(stream).await
}
/// Encrypted frames waiting for one socket write. Every message keeps its own
/// Noise frame, so the peer reads them exactly as if written one by one.
#[derive(Default)]
struct FrameBatch {
    plain: Vec<u8>,
    frames: Vec<u8>,
}
impl FrameBatch {
    fn push(&mut self, noise: &mut snow::TransportState, message: &Wire) -> Result<(), String> {
        self.plain.clear();
        serde_json::to_writer(&mut self.plain, message).map_err(|e| e.to_string())?;
        let start = self.frames.len();
        self.frames.resize(start + 4 + self.plain.len() + 16, 0);
        let sealed = noise.write_message(&self.plain, &mut self.frames[start + 4..]);
        let len = match sealed {
            Ok(len) if len > 0 && len <= MAX_FRAME => Ok(len),
            Ok(_) => Err("Network message exceeds the frame limit.".to_string()),
            Err(_) => Err("Cannot encrypt peer message.".to_string()),
        }
        .inspect_err(|_| self.frames.truncate(start))?;
        self.frames[start..start + 4].copy_from_slice(&(len as u32).to_be_bytes());
        self.frames.truncate(start + 4 + len);
        Ok(())
    }
    fn len(&self) -> usize {
        self.frames.len()
    }
    async fn flush<W: AsyncWrite + Unpin>(&mut self, writer: &mut W) -> Result<(), String> {
        if self.frames.is_empty() {
            return Ok(());
        }
        let written = write_prefixed(writer, &self.frames).await;
        self.frames.clear();
        written
    }
}
/// Remembers the reply a queued request waits for. Returns whether the
/// message may be sent.
fn register_reply(
    pending: &mut HashMap<String, oneshot::Sender<Result<(), String>>>,
    message: &Wire,
    result: Option<oneshot::Sender<Result<(), String>>>,
) -> bool {
    let Some(result) = result else {
        return true;
    };
    match message {
        Wire::Clipboard { request, .. }
        | Wire::FileStart { request, .. }
        | Wire::FileEnd { request }
        | Wire::ControlStart { request }
        | Wire::FlowStart { request, .. }
        | Wire::InputConsent { request, .. } => {
            if pending.len() >= 16 {
                let _ = result.send(Err(TOO_MANY_REQUESTS.into()));
                return false;
            }
            pending.insert(request.clone(), result);
        }
        _ => {
            let _ = result.send(Ok(()));
        }
    }
    true
}
fn tune_socket(stream: &TcpStream) -> Result<(), String> {
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(5))
        .with_interval(Duration::from_secs(1));
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
    Ok(())
}
fn decrypt(noise: &mut snow::TransportState, cipher: &[u8]) -> Result<Wire, String> {
    decrypt_with(noise, cipher, &mut Vec::new())
}
/// Decrypts into `plain`, a buffer a session reuses for every frame.
fn decrypt_with(
    noise: &mut snow::TransportState,
    cipher: &[u8],
    plain: &mut Vec<u8>,
) -> Result<Wire, String> {
    plain.resize(cipher.len(), 0);
    let len = noise
        .read_message(cipher, plain)
        .map_err(|_| "Peer message authentication failed.".to_string())?;
    serde_json::from_slice(&plain[..len]).map_err(|_| "Invalid peer message.".to_string())
}
fn hello(core: &Core) -> Wire {
    let data = core.data.lock().unwrap();
    Wire::Hello {
        id: data.device_id.clone(),
        name: data.settings.device_name.clone(),
        platform: platform(),
        port: data.settings.port,
        protocol: crate::link::PROTOCOL,
    }
}

async fn handshake(
    core: &Arc<Core>,
    stream: &mut TcpStream,
    initiator: bool,
    key: Option<&[u8; 32]>,
    expected: Option<&[u8]>,
    pair_commit_started: &mut bool,
) -> Result<(snow::TransportState, Vec<u8>), String> {
    let identity = core
        .identity
        .as_ref()
        .ok_or("Secure identity is unavailable.")?;
    let protocol = if key.is_some() {
        NOISE_PAIR
    } else {
        NOISE_RECONNECT
    };
    let mut builder = snow::Builder::new(protocol.parse().map_err(|_| "Invalid secure protocol.")?)
        .prologue(b"TrapLink LAN v1")
        .map_err(|e| e.to_string())?
        .local_private_key(&identity.private)
        .map_err(|e| e.to_string())?;
    if let Some(key) = key {
        builder = builder.psk(3, key).map_err(|e| e.to_string())?;
    }
    let mut noise = if initiator {
        builder.build_initiator()
    } else {
        builder.build_responder()
    }
    .map_err(|e| e.to_string())?;
    let mut buffer = vec![0u8; MAX_FRAME];
    for step in 0..3 {
        if (step % 2 == 0) == initiator {
            if initiator && step == 2 {
                validate_remote_identity(core, &noise, expected, key.is_some())?;
                if key.is_some() {
                    *pair_commit_started = true;
                }
            }
            let len = noise
                .write_message(&[], &mut buffer)
                .map_err(|_| "Secure pairing authentication failed.".to_string())?;
            write_frame(stream, &buffer[..len]).await?;
        } else {
            let message = read_frame(stream).await?;
            noise.read_message(&message, &mut buffer).map_err(|_| {
                "Secure pairing authentication failed. Check the invitation code.".to_string()
            })?;
        }
    }
    let remote = noise
        .get_remote_static()
        .ok_or("Peer did not provide an identity.")?
        .to_vec();
    validate_remote_identity(core, &noise, expected, key.is_some())?;
    let transport = noise.into_transport_mode().map_err(|e| e.to_string())?;
    Ok((transport, remote))
}

fn validate_remote_identity(
    core: &Core,
    noise: &snow::HandshakeState,
    expected: Option<&[u8]>,
    paired: bool,
) -> Result<(), String> {
    let remote = noise
        .get_remote_static()
        .ok_or("Peer did not provide an identity.")?;
    if let Some(expected) = expected {
        if expected != remote {
            return Err(OTHER_IDENTITY.into());
        }
    }
    if core
        .identity
        .as_ref()
        .is_some_and(|identity| remote == identity.public)
    {
        return Err("Cannot pair this computer with itself.".into());
    }
    if !paired && expected.is_none() {
        let remote_b64 = STANDARD.encode(remote);
        if !core
            .data
            .lock()
            .map_err(|_| "Settings lock unavailable.")?
            .peers
            .iter()
            .any(|p| p.public_key == remote_b64)
        {
            return Err("Untrusted peer. Create a new pairing invitation first.".into());
        }
    }
    Ok(())
}

async fn exchange_hello(
    core: &Arc<Core>,
    stream: &mut TcpStream,
    noise: &mut snow::TransportState,
    remote_key: &[u8],
    ip: IpAddr,
    paired: bool,
) -> Result<(Peer, u32), String> {
    write_wire(stream, noise, &hello(core)).await?;
    // The peer closes the connection here when it does not know this
    // computer's key, or no longer does. When pairing, it has another
    // invitation open than the one this computer used.
    let frame =
        read_frame(stream)
            .await
            .map_err(|error| match (paired, error == DISCONNECTED) {
                (true, true) => INVITE_OVER.into(),
                (true, false) => error,
                (false, _) => REJECTED.into(),
            })?;
    let Wire::Hello {
        id,
        name,
        platform,
        port,
        protocol,
    } = decrypt(noise, &frame)?
    else {
        return Err("Expected peer identity message.".into());
    };
    Uuid::parse_str(&id).map_err(|_| "Invalid remote device ID.")?;
    if name.is_empty()
        || name.chars().count() > 80
        || port < 1024
        || !["windows", "macos", "linux", "unknown"].contains(&platform.as_str())
    {
        return Err("Invalid remote device details.".into());
    }
    let public_key = STANDARD.encode(remote_key);
    let address = SocketAddr::new(ip, port).to_string();
    let remote_fingerprint = fingerprint(remote_key);
    let core = core.clone();
    // The checks, the save and the commit stay under one settings lock, on the blocking
    // pool: the save flushes to disk, which would stall a runtime worker.
    let peer = tokio::task::spawn_blocking(move || -> Result<Peer, String> {
        let mut data = core.data.lock().map_err(|_| "Settings lock unavailable.")?;
        if !paired
            && !data
                .peers
                .iter()
                .any(|p| p.public_key == public_key && p.peer.id == id)
        {
            return Err("Peer trust was revoked during connection.".into());
        }
        if id == data.device_id {
            return Err("Cannot connect a computer to itself.".into());
        }
        if let Some(existing) = data.peers.iter().find(|p| p.peer.id == id) {
            if existing.public_key != public_key {
                return Err("Peer ID is already associated with a different key.".into());
            }
        }
        if data
            .peers
            .iter()
            .any(|p| p.public_key == public_key && p.peer.id != id)
        {
            return Err("Peer key is already associated with another device ID.".into());
        }
        let permissions = data
            .peers
            .iter()
            .find(|p| p.peer.id == id)
            .map(|p| p.peer.permissions.clone())
            .unwrap_or_default();
        let peer = Peer {
            flow_clipboard: data
                .peers
                .iter()
                .find(|p| p.peer.id == id)
                .is_some_and(|p| p.peer.flow_clipboard),
            id: id.clone(),
            name,
            address,
            platform,
            fingerprint: remote_fingerprint,
            connected: true,
            trusted: true,
            last_seen: Some(now()),
            permissions,
        };
        let mut updated = data.clone();
        updated.peers.retain(|p| p.peer.id != id);
        updated.peers.push(TrustedPeer {
            peer: peer.clone(),
            public_key,
        });
        crate::storage::save(&core.directory, &updated)?;
        *data = updated;
        Ok(peer)
    })
    .await
    .map_err(|_| "Peer details could not be saved.".to_string())??;
    Ok((peer, protocol))
}

pub async fn connect(
    core: Arc<Core>,
    address: String,
    code: Option<String>,
    id: Option<String>,
) -> Result<Peer, String> {
    let address = allowed_address(&address)?;
    let key: Option<[u8; 32]> = code
        .map(|code| {
            URL_SAFE_NO_PAD
                .decode(code.trim())
                .map_err(|_| "Invalid invitation code.")
                .and_then(|v| {
                    v.try_into()
                        .map_err(|_| "Invitation code must contain 32 random bytes.")
                })
        })
        .transpose()?;
    let expected = if let Some(id) = id {
        Some(
            STANDARD
                .decode(
                    core.data
                        .lock()
                        .map_err(|_| "Settings lock unavailable.")?
                        .peers
                        .iter()
                        .find(|p| p.peer.id == id)
                        .ok_or("Unknown peer.")?
                        .public_key
                        .clone(),
                )
                .map_err(|_| "Invalid stored peer key.")?,
        )
    } else {
        None
    };
    if key.is_none() && expected.is_none() {
        return Err("A pairing code or a trusted peer is required.".into());
    }
    if let (None, Some(expected)) = (key.as_ref(), expected.as_deref()) {
        return reconnect_trusted(&core, address, expected).await;
    }
    let mut pair_commit_started = false;
    tokio::time::timeout(
        CONNECTION_TIMEOUT,
        connect_address(
            &core,
            address,
            key.as_ref(),
            expected.as_deref(),
            &mut pair_commit_started,
        ),
    )
    .await
    .map_err(|_| connection_timeout())?
}

async fn reconnect_trusted(
    core: &Arc<Core>,
    address: SocketAddr,
    expected: &[u8],
) -> Result<Peer, String> {
    let deadline = tokio::time::Instant::now() + CONNECTION_TIMEOUT;
    let mut pair_commit_started = false;
    let direct_error = match tokio::time::timeout(
        DIRECT_ATTEMPT,
        connect_address(
            core,
            address,
            None,
            Some(expected),
            &mut pair_commit_started,
        ),
    )
    .await
    {
        Ok(Ok(peer)) => return Ok(peer),
        Ok(Err(error)) => error,
        Err(_) => connection_timeout(),
    };
    if address.ip().is_loopback() {
        return Err(direct_error);
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let candidates = tokio::time::timeout(remaining, discover(address))
        .await
        .unwrap_or_default();
    // Whoever answered at the saved address says more than an empty network.
    let not_found = if [OTHER_IDENTITY, REJECTED].contains(&direct_error.as_str()) {
        direct_error
    } else {
        format!(
            "Couldn't find the other computer at {address} or anywhere on this network. Make sure it has TrapLink open and is on the same network as this computer."
        )
    };
    try_candidates(core, candidates, expected, deadline, not_found).await
}

/// Connects to the first candidate that has the `expected` key.
async fn try_candidates(
    core: &Arc<Core>,
    candidates: Vec<SocketAddr>,
    expected: &[u8],
    deadline: tokio::time::Instant,
    not_found: String,
) -> Result<Peer, String> {
    let mut last_error = not_found;
    for candidate in candidates {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut pair_commit_started = false;
        match tokio::time::timeout(
            remaining.min(DIRECT_ATTEMPT),
            connect_address(
                core,
                candidate,
                None,
                Some(expected),
                &mut pair_commit_started,
            ),
        )
        .await
        {
            Ok(Ok(peer)) => return Ok(peer),
            // Its key matched, so this is the computer, under a new address.
            Ok(Err(error)) if error == REJECTED => last_error = error,
            // Any other computer with TrapLink says nothing about this one.
            _ => {}
        }
    }
    Err(last_error)
}

fn local_ipv4() -> Vec<Ipv4Addr> {
    let mut addresses = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, ip)| match ip {
            IpAddr::V4(ip) if ip.is_private() => Some(ip),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    addresses.sort_by_key(|ip| {
        let octets = ip.octets();
        let priority = match octets[0] {
            192 => 0,
            172 => 1,
            _ => 2,
        };
        (priority, octets)
    });
    addresses
}

fn scan_targets(own: &[Ipv4Addr], stale: SocketAddr) -> Vec<SocketAddr> {
    let mut subnets: Vec<[u8; 3]> = Vec::new();
    for ip in own {
        let [a, b, c, _] = ip.octets();
        if !subnets.contains(&[a, b, c]) && subnets.len() < MAX_SCAN_SUBNETS {
            subnets.push([a, b, c]);
        }
    }
    subnets
        .iter()
        .flat_map(|&[a, b, c]| (1..=254u8).map(move |d| Ipv4Addr::new(a, b, c, d)))
        .filter(|ip| !own.contains(ip))
        .map(|ip| SocketAddr::new(IpAddr::V4(ip), stale.port()))
        .filter(|candidate| *candidate != stale)
        .collect()
}

/// How many addresses are tried at a time. A Mac lets an app have 256 files and
/// connections open, and the rest of the app needs some of them.
const PROBES: usize = if cfg!(target_os = "macos") { 128 } else { 256 };

/// "Too many open files" on macOS and Linux. It says nothing about the address.
fn out_of_handles(error: &std::io::Error) -> bool {
    cfg!(unix) && error.raw_os_error() == Some(24)
}

async fn discover(stale: SocketAddr) -> Vec<SocketAddr> {
    let targets = scan_targets(&local_ipv4(), stale);
    let limit = Arc::new(Semaphore::new(PROBES));
    let mut probes = tokio::task::JoinSet::new();
    for target in targets {
        let limit = limit.clone();
        probes.spawn(async move {
            let _permit = limit.acquire_owned().await.ok()?;
            loop {
                let attempt = TcpStream::connect(target);
                match tokio::time::timeout(PROBE_TIMEOUT, attempt).await {
                    Ok(Ok(_)) => return Some(target),
                    Ok(Err(error)) if out_of_handles(&error) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    _ => return None,
                }
            }
        });
    }
    let mut found = Vec::new();
    while let Some(result) = probes.join_next().await {
        if let Ok(Some(target)) = result {
            found.push(target);
        }
    }
    found.sort();
    found
}

fn connection_timeout() -> String {
    "Connection timed out. Confirm both computers are on the same network and the firewall allows TrapLink.".into()
}

async fn connect_address(
    core: &Arc<Core>,
    address: SocketAddr,
    key: Option<&[u8; 32]>,
    expected: Option<&[u8]>,
    pair_commit_started: &mut bool,
) -> Result<Peer, String> {
    let mut stream = TcpStream::connect(address)
        .await
        .map_err(|e| format!("Cannot reach peer: {e}"))?;
    tune_socket(&stream)?;
    stream
        .write_u8(if key.is_some() { 1 } else { 2 })
        .await
        .map_err(|e| e.to_string())?;
    let (mut noise, remote) =
        handshake(core, &mut stream, true, key, expected, pair_commit_started)
            .await
            .map_err(|error| {
                // It hangs up at once when it has no invitation open.
                if key.is_some() && !*pair_commit_started && error == DISCONNECTED {
                    INVITE_OVER.into()
                } else {
                    error
                }
            })?;
    if key.is_none() {
        // The other computer reconnected while this attempt was on its way.
        // It has not replaced anything for this one yet, so keep what works.
        let public_key = STANDARD.encode(&remote);
        let known = core.data.lock().ok().and_then(|data| {
            let mut peers = data.peers.iter();
            let known = peers.find(|p| p.public_key == public_key)?;
            Some(known.peer.clone())
        });
        if let Some(peer) = known.filter(|peer| is_connected(core, &peer.id)) {
            return Ok(peer);
        }
    }
    let (peer, protocol) = exchange_hello(
        core,
        &mut stream,
        &mut noise,
        &remote,
        address.ip(),
        key.is_some(),
    )
    .await?;
    install_session(core.clone(), stream, noise, peer.clone(), protocol, true)?;
    Ok(peer)
}

pub async fn connect_invitation(core: Arc<Core>, invitation: &str) -> Result<Peer, String> {
    let invitation = decode_invitation(invitation, chrono::Utc::now().timestamp())?;
    if core
        .identity
        .as_ref()
        .is_some_and(|identity| identity.public == invitation.public_key)
    {
        return Err("Cannot pair this computer with itself.".into());
    }
    let deadline = tokio::time::Instant::now() + CONNECTION_TIMEOUT;
    let mut last_error = connection_timeout();
    let mut answered = false;
    let own = core.addresses();
    for (index, address) in invitation.candidates.iter().enumerate() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(connection_timeout());
        }
        let attempts_left = invitation.candidates.len() - index;
        let budget = if attempts_left == 1 {
            remaining
        } else {
            (remaining / attempts_left as u32).min(Duration::from_secs(4))
        };
        let mut pair_commit_started = false;
        let result = tokio::time::timeout(
            budget,
            connect_address(
                &core,
                *address,
                Some(&invitation.key),
                Some(&invitation.public_key),
                &mut pair_commit_started,
            ),
        )
        .await;
        let error = match result {
            Ok(Ok(peer)) => return Ok(peer),
            Ok(Err(error)) => error,
            Err(_) => connection_timeout(),
        };
        if pair_commit_started {
            return Err(error);
        }
        // An address that the network cannot reach, such as one of a VPN, says
        // less than the computer that answered at another one. One that this
        // computer has as well, such as that of a virtual adapter, leads here.
        let leads_here = own.contains(&address.to_string());
        if !leads_here && (error == INVITE_OVER || !answered) {
            answered = error == INVITE_OVER;
            last_error = error;
        }
    }
    Err(last_error)
}

async fn accept(core: Arc<Core>, mut stream: TcpStream, address: SocketAddr) -> Result<(), String> {
    tune_socket(&stream)?;
    let mode = stream
        .read_u8()
        .await
        .map_err(|_| "Peer disconnected.".to_string())?;
    if mode != 1 && mode != 2 {
        return Err("Unsupported LAN protocol.".into());
    }
    let key = if mode == 1 {
        let mut guard = core
            .invite
            .lock()
            .map_err(|_| "Pairing lock unavailable.")?;
        let invite = guard
            .as_mut()
            .filter(|invite| invite.expires > Instant::now() && !invite.reserved)
            .ok_or("There is no available pairing invitation.")?;
        invite.reserved = true;
        Some(invite.key)
    } else {
        None
    };
    let _reservation = InviteReservation {
        core: core.clone(),
        key,
    };
    let result = async {
        let mut pair_commit_started = false;
        let (mut noise, remote) = handshake(
            &core,
            &mut stream,
            false,
            key.as_ref(),
            None,
            &mut pair_commit_started,
        )
        .await?;
        if let Some(key) = key {
            let mut guard = core
                .invite
                .lock()
                .map_err(|_| "Pairing lock unavailable.")?;
            if !guard
                .as_ref()
                .is_some_and(|i| i.key == key && i.expires > Instant::now())
            {
                return Err(INVITE_OVER.into());
            }
            *guard = None;
        }
        let (peer, protocol) = exchange_hello(
            &core,
            &mut stream,
            &mut noise,
            &remote,
            address.ip(),
            key.is_some(),
        )
        .await?;
        install_session(core.clone(), stream, noise, peer, protocol, false)
    }
    .await;
    if result.is_err() {
        if let Some(key) = key {
            if let Ok(mut guard) = core.invite.lock() {
                if let Some(invite) = guard.as_mut().filter(|i| i.key == key) {
                    invite.reserved = false;
                }
            }
        }
    }
    result
}

pub async fn listen(core: Arc<Core>) {
    if core.identity.is_none() {
        return;
    }
    if let Some(folder) = receive_folder(&core).ok().filter(|f| f.is_absolute()) {
        tokio::task::spawn_blocking(move || {
            sweep_receive_folder(&folder, STALE_RECEIVE_FILES, SystemTime::now())
        });
    }
    let permits = Arc::new(Semaphore::new(8));
    loop {
        let port = core.data.lock().map(|d| d.settings.port).unwrap_or(48372);
        let listener = match TcpListener::bind(("0.0.0.0", port)).await {
            Ok(listener) => listener,
            Err(e) => {
                core.warning(format!("Cannot listen on LAN port {port}: {e}"));
                core.listening.store(false, Ordering::Relaxed);
                tokio::select! {
                    _ = core.network_changed.notified() => {},
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                }
                continue;
            }
        };
        core.clear_warnings(|w| {
            w.starts_with("Cannot listen on LAN port") || w.starts_with("LAN listener failed")
        });
        core.listening.store(true, Ordering::Relaxed);
        loop {
            tokio::select! {
                _ = core.network_changed.notified() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, address)) => {
                        if let Ok(permit) = permits.clone().try_acquire_owned() {
                            let core = core.clone();
                            tokio::spawn(async move { let _permit = permit; let _ = tokio::time::timeout(Duration::from_secs(12), accept(core, stream, address)).await; });
                        }
                    },
                    Err(e) => { core.warning(format!("LAN listener failed: {e}")); break; }
                }
            }
        }
        core.listening.store(false, Ordering::Relaxed);
    }
}

fn install_session(
    core: Arc<Core>,
    stream: TcpStream,
    noise: snow::TransportState,
    peer: Peer,
    protocol: u32,
    dialled: bool,
) -> Result<(), String> {
    let data = core.data.lock().map_err(|_| "Settings lock unavailable.")?;
    if !data
        .peers
        .iter()
        .any(|p| p.peer.id == peer.id && p.peer.fingerprint == peer.fingerprint)
    {
        return Err("Peer trust was revoked before connection completed.".into());
    }
    let (tx, rx) = mpsc::channel(32);
    let (cancel, cancel_rx) = watch::channel(false);
    let generation = Uuid::new_v4();
    let session = Arc::new(Session {
        protocol,
        dialled,
        ..Session::new(tx, cancel, generation)
    });
    let mut sessions = core
        .sessions
        .lock()
        .map_err(|_| "Network lock unavailable.")?;
    // Both computers keep the same one of two crossed dials: that of the lower
    // device ID. Each keeping its newest would close both. Older versions do
    // keep their newest, so with them this one does the same.
    let own_wins = data.device_id < peer.id;
    let crossed = sessions.get(&peer.id).is_some_and(|old| {
        old.dialled != dialled && old.dialled == own_wins && old.opened.elapsed() < CROSSED_DIALS
    });
    if crossed && protocol >= crate::link::CLIPBOARD_FOLLOWS {
        return Ok(());
    }
    let replaced = sessions.insert(peer.id.clone(), session.clone());
    drop(sessions);
    if let Some(old) = replaced {
        crate::input::stop_peer(&core, &peer.id);
        let _ = old.cancel.send(true);
    }
    drop(data);
    tokio::spawn(run_session(
        core, stream, noise, peer, rx, cancel_rx, session,
    ));
    Ok(())
}

pub fn disconnect(core: &Core, id: &str) -> Result<(), String> {
    crate::flow::user_disconnected(core, id);
    crate::input::stop_peer(core, id);
    let mut sessions = core
        .sessions
        .lock()
        .map_err(|_| "Network lock unavailable.")?;
    if let Some(session) = sessions.remove(id) {
        session.farewell.store(true, Ordering::SeqCst);
        let _ = session.cancel.send(true);
    }
    Ok(())
}
pub fn drop_session(core: &Core, id: &str) {
    crate::input::stop_peer(core, id);
    if let Ok(mut sessions) = core.sessions.lock() {
        if let Some(session) = sessions.remove(id) {
            let _ = session.cancel.send(true);
        }
    }
}
pub fn peer_address(core: &Core, id: &str) -> Option<String> {
    let data = core.data.lock().ok()?;
    data.peers
        .iter()
        .find(|p| p.peer.id == id)
        .map(|p| p.peer.address.clone())
        .filter(|a| !a.is_empty())
}
fn permit(core: &Core, id: &str, files: bool) -> Result<(), String> {
    let data = core.data.lock().map_err(|_| "Settings lock unavailable.")?;
    let peer = data
        .peers
        .iter()
        .find(|p| p.peer.id == id)
        .ok_or("Peer is not trusted.")?;
    if files {
        if !data.settings.file_sharing_enabled || !peer.peer.permissions.files {
            return Err(
                "File sharing requires the global switch and this peer's file permission.".into(),
            );
        }
    } else if !data.settings.clipboard_enabled || !peer.peer.permissions.clipboard {
        return Err(
            "Clipboard sharing requires the global switch and this peer's clipboard permission."
                .into(),
        );
    }
    Ok(())
}
/// Where a transfer's bytes wait until it ends.
enum Staging {
    Disk {
        file: Option<tokio::fs::File>,
        temporary: PathBuf,
    },
    /// A compressed clipboard picture or text is small and used at once, so it skips the disk.
    Memory(Vec<u8>),
}
struct IncomingFile {
    clipboard: Option<ClipboardFormat>,
    /// What a shared copy is judged by, here at the start and until the end.
    arriving: Arriving,
    staging: Staging,
    destination: PathBuf,
    received: u64,
    expected: u64,
    last_activity: Instant,
}
impl Drop for IncomingFile {
    fn drop(&mut self) {
        if let Staging::Disk { file, temporary } = &mut self.staging {
            drop(file.take());
            let _ = std::fs::remove_file(temporary);
        }
    }
}

/// Moves a received file to its final name without ever replacing an existing
/// file. `link` is normally `std::fs::hard_link`.
fn finalize_with(
    link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    temporary: &Path,
    destination: &Path,
) -> std::io::Result<()> {
    match link(temporary, destination) {
        Ok(()) => {
            let _ = std::fs::remove_file(temporary);
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Err(error),
        Err(_) => {}
    }
    // FAT, exFAT and some network folders have no hard links. Claim the name
    // first, so the rename can only replace TrapLink's own empty placeholder.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)?,
    );
    std::fs::rename(temporary, destination).inspect_err(|_| {
        let _ = std::fs::remove_file(destination);
    })
}

/// Lets a test hold a received file just before it is synced and finalized,
/// or shared text just before it is written.
#[cfg(test)]
mod test_hold {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    use tokio::sync::Semaphore;

    static HOLDS: Mutex<Vec<(PathBuf, Arc<Semaphore>)>> = Mutex::new(Vec::new());

    /// Holds files received under `directory` until the test adds a permit.
    pub fn hold(directory: &Path) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        HOLDS
            .lock()
            .unwrap()
            .push((directory.to_path_buf(), gate.clone()));
        gate
    }

    /// Each permit the test adds releases one held write.
    pub async fn wait(file: &Path) {
        let gate = HOLDS
            .lock()
            .unwrap()
            .iter()
            .find(|(directory, _)| file.starts_with(directory))
            .map(|(_, gate)| gate.clone());
        if let Some(gate) = gate {
            if let Ok(permit) = gate.acquire().await {
                permit.forget();
            }
        }
    }
}

fn settle_transfer(core: &Core, id: &str, result: &Result<(), String>) {
    match result {
        Ok(()) => core.transfer_status(id, "complete"),
        Err(error) if [NEWER_COPY, ALREADY_THERE, CHANGING].contains(&error.as_str()) => {
            core.forget_transfer(id);
        }
        Err(_) => core.transfer_status(id, "failed"),
    }
}
/// The sender stopped. What a switch shares then makes way for a newer copy,
/// or the sender says what went wrong. Neither is a failed transfer here.
fn given_up(core: &Core, id: &str, file: &IncomingFile) {
    if file.arriving.share.is_some() {
        core.forget_transfer(id);
    } else {
        core.transfer_status(id, "failed");
    }
}
struct OutgoingTransferGuard {
    core: Arc<Core>,
    session: Arc<Session>,
    id: String,
    complete: bool,
}
impl Drop for OutgoingTransferGuard {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        self.core.transfer_status(&self.id, "failed");
        let _ = self.session.tx.try_send(Outgoing {
            message: Wire::FileAbort {
                request: self.id.clone(),
            },
            result: None,
        });
    }
}

fn expire_incoming(core: &Core, files: &mut HashMap<String, IncomingFile>, now: Instant) {
    let expired: Vec<String> = files
        .iter()
        .filter(|(_, file)| {
            now.saturating_duration_since(file.last_activity) >= TRANSFER_IDLE_TIMEOUT
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in expired {
        files.remove(&id);
        core.transfer_status(&id, "failed");
    }
}

pub fn safe_file_name(value: &str) -> Result<String, String> {
    let stem = value
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|s| {
            matches!(
                s,
                "1" | "2"
                    | "3"
                    | "4"
                    | "5"
                    | "6"
                    | "7"
                    | "8"
                    | "9"
                    | "\u{b9}"
                    | "\u{b2}"
                    | "\u{b3}"
            )
        })
    });
    if reserved
        || value.is_empty()
        || value.chars().count() > 180
        || value == "."
        || value == ".."
        || value
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
        || value.ends_with(['.', ' '])
    {
        return Err("Unsafe file name rejected.".into());
    }
    Ok(value.to_owned())
}
async fn incoming(
    core: &Arc<Core>,
    peer: &Peer,
    wire: Wire,
    files: &mut HashMap<String, IncomingFile>,
) -> Option<Wire> {
    match wire {
        Wire::FileAbort { request } => {
            if let Some(file) = files.remove(&request) {
                given_up(core, &request, &file);
            }
            None
        }
        Wire::ControlStart { request } => Some(Wire::Ack {
            request,
            error: crate::input::start_receiving(core, &peer.id).err(),
        }),
        Wire::ControlStop => {
            // Modern Flow stops carry a visit ID. An untagged stop on that
            // connection belongs to focused control. Older peers share it.
            if session(core, &peer.id).is_ok_and(|link| link.protocol >= crate::link::SCOPED_FLOW) {
                crate::input::stop_focused(core, &peer.id);
            } else {
                crate::input::stop_peer(core, &peer.id);
            }
            None
        }
        Wire::EmergencyStop => {
            crate::input::stop_peer(core, &peer.id);
            None
        }
        Wire::Input { event } => incoming_input(
            core,
            peer,
            None,
            FlowPacket::Input {
                event,
                caps_lock: None,
            },
        ),
        Wire::Flow { session, packet } => incoming_input(core, peer, Some(session), packet),
        Wire::FlowStart {
            request,
            session,
            edge,
            entry,
            clipboard,
            stay,
        } => {
            let started =
                crate::input::start_flow_receiving(core, &peer.id, session, edge, entry, clipboard);
            if started.is_ok() {
                follow::control_arrived(core, &peer.id, session, stay);
            }
            Some(Wire::Ack {
                request,
                error: started.err(),
            })
        }
        Wire::FlowReturn { entry } => {
            incoming_input(core, peer, None, FlowPacket::Return { entry })
        }
        Wire::InputConsent { request, flow } => consent_requested(core, peer, request, flow),
        Wire::InputKeepalive => incoming_input(core, peer, None, FlowPacket::Keepalive),
        Wire::Clipboard {
            request,
            text,
            share,
        } => {
            let result = match accept_clipboard_text(core, &peer.id, &text, share) {
                Ok(()) => {
                    let started = follow::copy_here(core);
                    let arriving = Arriving { share, started };
                    write_clipboard_text(core, &peer.id, text, arriving).await
                }
                Err(error) => Err(error),
            };
            if let (Some(_), Err(error)) = (share, &result) {
                follow::refused(core, &peer.id, "text", error);
            }
            Some(Wire::Ack {
                request,
                error: result.err(),
            })
        }
        Wire::FileStart {
            clipboard,
            share,
            request,
            name,
            bytes,
        } => {
            let started = clipboard.as_ref().and_then(|_| follow::copy_here(core));
            let arriving = Arriving { share, started };
            // Only copies that came by themselves get a status.
            let content = clipboard.as_ref().filter(|_| share.is_some());
            let content = content.map(ClipboardFormat::content);
            let result: Result<(), String> = async {
                permit_transfer(core, &peer.id, clipboard.as_ref())?;
                if let Some(format) = &clipboard {
                    format.validate(bytes)?;
                    refuse_while_sharing(core, &peer.id, share)?;
                    give_way(core, &peer.id, &arriving)?;
                }
                Uuid::parse_str(&request).map_err(|_| "Invalid transfer ID.")?;
                let name = safe_file_name(&name)?;
                if bytes > MAX_FILE || files.len() >= 2 || files.contains_key(&request) {
                    return Err(TOO_MANY_TRANSFERS.into());
                }
                let directory = receive_folder(core)?;
                let destination = directory.join(format!("{}-{name}", Uuid::new_v4()));
                let staging = if matches!(
                    clipboard,
                    Some(ClipboardFormat::Png { .. } | ClipboardFormat::Text)
                ) {
                    // Grows with the data that actually arrives.
                    Staging::Memory(Vec::with_capacity(bytes.min(1 << 20) as usize))
                } else {
                    tokio::fs::create_dir_all(&directory)
                        .await
                        .map_err(|e| format!("Cannot create receive folder: {e}"))?;
                    let temporary = directory.join(format!(".{}.part", Uuid::new_v4()));
                    let file = tokio::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&temporary)
                        .await
                        .map_err(|e| format!("Cannot create received file: {e}"))?;
                    Staging::Disk {
                        file: Some(file),
                        temporary,
                    }
                };
                files.insert(
                    request.clone(),
                    IncomingFile {
                        clipboard,
                        arriving,
                        staging,
                        destination,
                        received: 0,
                        expected: bytes,
                        last_activity: Instant::now(),
                    },
                );
                core.push_transfer(Transfer {
                    id: request.clone(),
                    file_name: name,
                    peer_name: peer.name.clone(),
                    direction: "incoming".into(),
                    bytes,
                    status: "receiving".into(),
                    created_at: now(),
                });
                Ok(())
            }
            .await;
            if let (Some(content), Err(error)) = (content, &result) {
                follow::refused(core, &peer.id, content, error);
            }
            Some(Wire::Ack {
                request,
                error: result.err(),
            })
        }
        Wire::FileChunk { request, data } => {
            let result: Result<(), String> = async {
                let file = files.get_mut(&request).ok_or("Unknown transfer.")?;
                permit_transfer(core, &peer.id, file.clipboard.as_ref())?;
                if file.clipboard.is_some() {
                    give_way(core, &peer.id, &file.arriving)?;
                }
                let bytes = STANDARD.decode(data).map_err(|_| "Invalid file block.")?;
                if bytes.len() > CHUNK || file.received + bytes.len() as u64 > file.expected {
                    return Err("File exceeds the declared size.".into());
                }
                match &mut file.staging {
                    Staging::Disk { file: handle, .. } => handle
                        .as_mut()
                        .ok_or("Received file is closed.")?
                        .write_all(&bytes)
                        .await
                        .map_err(|e| format!("Cannot write received file: {e}"))?,
                    Staging::Memory(buffer) => buffer.extend_from_slice(&bytes),
                }
                file.received += bytes.len() as u64;
                file.last_activity = Instant::now();
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let file = files.remove(&request);
                let shared = file.filter(|file| file.arriving.share.is_some());
                if let Some(format) = shared.as_ref().and_then(|file| file.clipboard.as_ref()) {
                    follow::refused(core, &peer.id, format.content(), &error);
                }
                settle_transfer(core, &request, &Err(error.clone()));
                return Some(Wire::Ack {
                    request,
                    error: Some(error),
                });
            }
            None
        }
        Wire::FileEnd { request } => {
            let staged = files.remove(&request);
            let content = staged.as_ref().and_then(|file| {
                let format = file.clipboard.as_ref()?;
                file.arriving.share.map(|_| format.content())
            });
            let result: Result<(), String> = async {
                let mut file = staged.ok_or("Unknown transfer.")?;
                permit_transfer(core, &peer.id, file.clipboard.as_ref())?;
                if file.expected != file.received {
                    return Err("Received file length did not match the declared size.".into());
                }
                #[cfg(test)]
                test_hold::wait(&file.destination).await;
                let arriving = file.arriving;
                let temporary = match &mut file.staging {
                    Staging::Memory(bytes) => {
                        let bytes = std::mem::take(bytes);
                        let format = file.clipboard.as_ref().ok_or("Received file is closed.")?;
                        if matches!(format, ClipboardFormat::Text) {
                            let text = String::from_utf8(bytes)
                                .map_err(|_| "The received text is invalid.")?;
                            return write_clipboard_text(core, &peer.id, text, arriving).await;
                        }
                        return finish_picture(core, &peer.id, bytes, format, arriving).await;
                    }
                    Staging::Disk {
                        file: handle,
                        temporary,
                    } => {
                        let mut handle = handle.take().ok_or("Received file is closed.")?;
                        handle.flush().await.map_err(|e| e.to_string())?;
                        // A clipboard copy is read back at once and then deleted,
                        // so only a kept file needs to reach the disk first.
                        if file.clipboard.is_none() {
                            handle.sync_all().await.map_err(|e| e.to_string())?;
                        }
                        temporary.clone()
                    }
                };
                if let Some(format) = &file.clipboard {
                    return finish_clipboard(core, &peer.id, &temporary, format, arriving).await;
                }
                let destination = file.destination.clone();
                tokio::task::spawn_blocking(move || {
                    finalize_with(
                        |from, to| std::fs::hard_link(from, to),
                        &temporary,
                        &destination,
                    )
                })
                .await
                .map_err(|_| "Cannot finalize received file.".to_string())?
                .map_err(|e| format!("Cannot finalize received file: {e}"))?;
                Ok(())
            }
            .await;
            settle_transfer(core, &request, &result);
            if let (Some(content), Err(error)) = (content, &result) {
                follow::refused(core, &peer.id, content, error);
            }
            Some(Wire::Ack {
                request,
                error: result.err(),
            })
        }
        Wire::Ping => None,
        _ => None,
    }
}

/// Checks text the peer shares before it is written.
fn accept_clipboard_text(
    core: &Core,
    id: &str,
    text: &str,
    share: Option<Share>,
) -> Result<(), String> {
    permit(core, id, false)?;
    refuse_while_sharing(core, id, share)?;
    if text.len() <= MAX_CLIPBOARD {
        Ok(())
    } else {
        Err("Clipboard text exceeds 24 KiB.".into())
    }
}
/// Refuses a shared copy that does not have to travel (on).
fn give_way(core: &Core, id: &str, arriving: &Arriving) -> Result<(), String> {
    match follow::judge(core, id, arriving) {
        // A clipboard that was only emptied holds nothing worth keeping.
        Verdict::Keep if !core.clipboard.is_empty() => {
            core.clipboard_follow.gave_way(arriving.share);
            Err(NEWER_COPY.into())
        }
        Verdict::Same => Err(ALREADY_THERE.into()),
        _ => Ok(()),
    }
}
/// Puts a copy from `id` on the clipboard, unless the clipboard has a newer
/// one. Another app can hold the clipboard for a while. Until it lets go, the
/// user can copy something else, turn sharing off or remove the peer.
async fn write_copy(
    core: &Arc<Core>,
    id: &str,
    format: ClipboardFormat,
    content: crate::clipboard::Content,
    arriving: Arriving,
) -> Result<Option<u64>, String> {
    let newer = {
        let (core, id) = (core.clone(), id.to_owned());
        move |counter: Option<u64>| {
            permit_transfer(&core, &id, Some(&format))?;
            Ok(follow::judge_at(&core, &id, &arriving, counter) == Verdict::Keep)
        }
    };
    let writing = core.clipboard_follow.write().await;
    let written = core.clipboard.write_unless(content, newer).await?;
    let Written::Done(counter) = written else {
        core.clipboard_follow.gave_way(arriving.share);
        return Err(NEWER_COPY.into());
    };
    core.clipboard_follow.took(id, arriving.share, counter);
    drop(writing);
    Ok(counter)
}
/// Writes text the peer shared.
async fn write_clipboard_text(
    core: &Arc<Core>,
    id: &str,
    text: String,
    arriving: Arriving,
) -> Result<(), String> {
    #[cfg(test)]
    if let Ok(folder) = receive_folder(core) {
        test_hold::wait(&folder).await;
    }
    permit(core, id, false)?;
    let digest = ClipboardDigest::Text(hash_bytes(text.as_bytes()));
    // Writing the same text again would only strip the formatting that the
    // app it was copied from put next to it.
    let counter = core.clipboard.sequence();
    if core.clipboard_sync.holds(id, &digest, counter) {
        if follow::judge(core, id, &arriving) == Verdict::Take {
            core.clipboard_follow.took(id, arriving.share, counter);
        }
        return Ok(());
    }
    if follow::judge(core, id, &arriving) == Verdict::Same {
        return Ok(());
    }
    let content = crate::clipboard::Content::Text(text);
    let counter = write_copy(core, id, ClipboardFormat::Text, content, arriving).await?;
    core.clipboard_sync
        .record(id, vec![digest.clone()], true, Some((&digest, counter)));
    follow::received(core, id, digest.content());
    Ok(())
}

/// Control left through Return control, not over the edge. The clipboard
/// follows it all the same.
fn control_released(core: &Arc<Core>, peer: &str, ended: Option<Ended>) {
    match ended {
        Some(Ended::Visit) => follow::control_came_home(core),
        Some(Ended::Receiving {
            owes_clipboard: true,
        }) if clipboard_permitted(core, peer) => {
            follow_clipboard(core.clone(), peer.into(), Departure::Released);
        }
        Some(Ended::Receiving { .. }) => stay_ended(core),
        None => {}
    }
}
fn incoming_input(
    core: &Arc<Core>,
    peer: &Peer,
    session: Option<Uuid>,
    packet: FlowPacket,
) -> Option<Wire> {
    let result = match packet {
        FlowPacket::Stop => {
            let ended = session.and_then(|token| {
                let mut state = core.input.lock().ok()?;
                state.acknowledge_stop(&peer.id, token)
            });
            control_released(core, &peer.id, ended);
            return None;
        }
        FlowPacket::Return { entry } => {
            match crate::flow::returned(core, &peer.id, session, entry) {
                Ok(true) => {
                    follow::control_came_home(core);
                    return Some(FlowPacket::Stop.into_wire(session));
                }
                Ok(false) => {}
                Err(error) => core.warning(error),
            }
            return None;
        }
        FlowPacket::Input { event, caps_lock } => {
            crate::input::receive(core, &peer.id, session, event, caps_lock)
        }
        FlowPacket::Keepalive => crate::input::keepalive(core, &peer.id, session).map(|_| None),
    };
    match result {
        Ok(Some(info)) => {
            if info.clipboard && clipboard_permitted(core, &peer.id) {
                follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
            }
            Some(FlowPacket::Return { entry: info.entry }.into_wire(session))
        }
        Ok(None) => None,
        Err(error) => {
            crate::input::stop_receiving(core, &peer.id, session);
            if error != crate::input::INACTIVE {
                core.warning(error);
            }
            Some(FlowPacket::Stop.into_wire(session))
        }
    }
}

fn consent_requested(core: &Core, peer: &Peer, request: String, flow: bool) -> Option<Wire> {
    let permitted = crate::input::enabled(core, &peer.id).is_ok();
    let name = core
        .data
        .lock()
        .ok()
        .and_then(|data| {
            data.peers
                .iter()
                .find(|p| p.peer.id == peer.id)
                .map(|p| p.peer.name.clone())
        })
        .unwrap_or_else(|| peer.name.clone());
    let asked = crate::consent::ConsentRequest {
        peer_id: peer.id.clone(),
        peer_name: name,
        request: request.clone(),
        flow,
    };
    let decision = match core.consent.lock() {
        Ok(mut state) => state.receive(asked, permitted, Instant::now()),
        Err(_) => crate::consent::Decision::Refuse("Consent lock unavailable."),
    };
    match decision {
        crate::consent::Decision::Granted => Some(Wire::Ack {
            request,
            error: None,
        }),
        crate::consent::Decision::Refuse(error) => Some(Wire::Ack {
            request,
            error: Some(error.into()),
        }),
        crate::consent::Decision::Prompt(open) => {
            crate::consent::notify(&open);
            None
        }
    }
}
pub fn answer_consent(core: &Core, peer: &str, request: String, error: Option<String>) {
    try_send(core, peer, Wire::Ack { request, error });
}
/// Work a session finishes off its loop. Clipboard work runs one at a time,
/// so an older copy can never land after a newer one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Commit {
    File,
    Clipboard,
    ClipboardText,
}
fn is_current_session(core: &Core, id: &str, generation: Uuid) -> bool {
    core.sessions
        .lock()
        .is_ok_and(|sessions| sessions.get(id).is_some_and(|s| s.generation == generation))
}

async fn run_session(
    core: Arc<Core>,
    stream: TcpStream,
    mut noise: snow::TransportState,
    peer: Peer,
    mut outgoing: mpsc::Receiver<Outgoing>,
    mut cancel: watch::Receiver<bool>,
    session: Arc<Session>,
) {
    let (generation, protocol) = (session.generation, session.protocol);
    let (rtt, farewell) = (session.rtt_ms.clone(), session.farewell.clone());
    let (clipboard, refused) = (session.clipboard.clone(), session.refused.clone());
    // Let closing the last owning session also close its outgoing channel.
    drop(session);
    let probing = protocol >= crate::link::PROBING;
    let (reader, mut writer) = stream.into_split();
    // One receive call can then deliver a burst of small input frames.
    let mut reader = tokio::io::BufReader::with_capacity(64 * 1024, reader);
    let (frames_tx, mut frames) = mpsc::channel(8);
    let reader_task = tokio::spawn(async move {
        loop {
            let frame = read_frame(&mut reader).await;
            let finished = frame.is_err();
            if frames_tx.send(frame).await.is_err() || finished {
                break;
            }
        }
    });
    let mut pending: HashMap<String, oneshot::Sender<Result<(), String>>> = HashMap::new();
    let mut files: HashMap<String, IncomingFile> = HashMap::new();
    // Finishing a received file syncs it to disk, a clipboard transfer may
    // also encode a large bitmap, and another app may hold the clipboard.
    // These run here so the loop keeps serving input and probes.
    let mut commits = tokio::task::JoinSet::new();
    // Opening one does too: the receive folder may be on a drive that has to
    // wake up. Holds each transfer's ID and whether it is for the clipboard.
    type Started = (String, HashMap<String, IncomingFile>, Option<Wire>);
    let mut starts = tokio::task::JoinSet::<Started>::new();
    let mut starting: HashMap<String, Option<Arriving>> = HashMap::new();
    let mut clipboard_commits = 0usize;
    // The copy that the clipboard commit under way is about.
    let mut committing: Option<Arriving> = None;
    // Text writes count as clipboard work but not as file transfers.
    let mut text_commits = 0usize;
    let mut plain = Vec::new();
    let mut batch = FrameBatch::default();
    // Transfers this side already refused. Their remaining chunks get no reply.
    let mut refused_chunks: VecDeque<String> = VecDeque::new();
    let mut heartbeat = tokio::time::interval(if probing {
        crate::link::PROBE_INTERVAL
    } else {
        Duration::from_secs(15)
    });
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut transfer_cleanup = tokio::time::interval(Duration::from_secs(5));
    let mut last_message = Instant::now();
    let mut probe: Option<(u64, Instant)> = None;
    let mut probe_id = 0u64;
    loop {
        if !is_current_session(&core, &peer.id, generation) {
            break;
        }
        pending.retain(|_, result| !result.is_closed());
        if let Ok(mut incoming) = clipboard.incoming.lock() {
            let staged = files.values().filter(|file| file.clipboard.is_some());
            *incoming = committing
                .or_else(|| starting.values().copied().flatten().next())
                .or_else(|| staged.map(|file| file.arriving).next());
        }
        tokio::select! {
            _ = cancel.changed() => break,
            _ = transfer_cleanup.tick() => expire_incoming(&core, &mut files, Instant::now()),
            _ = heartbeat.tick() => {
                let limit = crate::link::liveness_timeout(protocol, crate::input::active_with(&core, &peer.id));
                if last_message.elapsed() > limit { break; }
                let message = if probing {
                    probe_id = probe_id.wrapping_add(1);
                    probe = Some((probe_id, Instant::now()));
                    Wire::Probe { id: probe_id }
                } else {
                    Wire::Ping
                };
                if write_wire(&mut writer, &mut noise, &message).await.is_err() { break; }
            },
            Some(reply) = commits.join_next(), if !commits.is_empty() => {
                match reply {
                    Ok((kind, Some(ack))) => {
                        if kind != Commit::File {
                            clipboard_commits -= 1;
                            committing = None;
                        }
                        if kind == Commit::ClipboardText { text_commits -= 1; }
                        if write_wire(&mut writer, &mut noise, &ack).await.is_err() { break; }
                    }
                    _ => break,
                }
            }
            Some(started) = starts.join_next(), if !starts.is_empty() => {
                let Ok((request, staged, reply)) = started else { break; };
                if starting.remove(&request).is_some() {
                    files.extend(staged);
                    if let Some(reply) = reply {
                        if write_wire(&mut writer, &mut noise, &reply).await.is_err() { break; }
                    }
                } else if let Some(file) = staged.get(&request) {
                    // The sender gave up while the file was being created.
                    given_up(&core, &request, file);
                }
            }
            next = frames.recv() => {
                // A replaced session must not handle one more frame. The select
                // is unbiased, so a frame can win over a ready cancellation.
                if *cancel.borrow() { break; }
                let Some(Ok(frame)) = next else { break; };
                let Ok(wire) = decrypt_with(&mut noise, &frame, &mut plain) else { break; }; last_message = Instant::now();
                match wire {
                    Wire::Ack { request, error } => {
                        if let Some(sender) = pending.remove(&request) {
                            let _ = sender.send(error.map_or(Ok(()), Err));
                        } else if let Some(error) = error {
                            // A refused file chunk. Let the sender stop streaming.
                            note_refusal(&refused, request, error);
                        }
                    },
                    Wire::Probe { id } => { if write_wire(&mut writer, &mut noise, &Wire::ProbeReply { id }).await.is_err() { break; } },
                    Wire::ProbeReply { id } => {
                        if let Some((_, sent_at)) = probe.filter(|(sent, _)| *sent == id) {
                            probe = None;
                            let previous = Some(rtt.load(Ordering::Relaxed)).filter(|ms| *ms > 0);
                            rtt.store(crate::link::smooth_rtt(previous, sent_at.elapsed()), Ordering::Relaxed);
                        }
                    },
                    Wire::Goodbye => {
                        crate::flow::remote_closed(&core, &peer.id);
                        break;
                    },
                    Wire::FileEnd { request } if files.contains_key(&request) => {
                        // Syncing a large file or encoding a native bitmap can take
                        // longer than the input lease. Keep serving motion and probes.
                        if let Some(file) = files.remove(&request) {
                            let is_clipboard = file.clipboard.is_some();
                            if !is_clipboard || clipboard_commits == 0 {
                                if is_clipboard {
                                    clipboard_commits += 1;
                                    committing = Some(file.arriving);
                                }
                                let kind = if is_clipboard { Commit::Clipboard } else { Commit::File };
                                let (core, peer) = (core.clone(), peer.clone());
                                commits.spawn(async move {
                                    let mut staged = HashMap::from([(request.clone(), file)]);
                                    (kind, incoming(&core, &peer, Wire::FileEnd { request }, &mut staged).await)
                                });
                            } else {
                                core.transfer_status(&request, "failed");
                                let reply = Wire::Ack { request, error: Some(FINISHING_CLIPBOARD.into()) };
                                if write_wire(&mut writer, &mut noise, &reply).await.is_err() { break; }
                            }
                        }
                    }
                    Wire::FileStart { request, .. }
                        if files.len() + starts.len() + commits.len() - text_commits >= 2
                            || files.contains_key(&request)
                            || starting.contains_key(&request) =>
                    {
                        let reply = Wire::Ack { request, error: Some(TOO_MANY_TRANSFERS.into()) };
                        if write_wire(&mut writer, &mut noise, &reply).await.is_err() { break; }
                    }
                    Wire::FileStart { clipboard, share, request, name, bytes } => {
                        let arriving = clipboard.as_ref().map(|_| Arriving {
                            share,
                            started: follow::copy_here(&core),
                        });
                        starting.insert(request.clone(), arriving);
                        let (core, peer) = (core.clone(), peer.clone());
                        starts.spawn(async move {
                            let mut staged = HashMap::new();
                            let start = Wire::FileStart { clipboard, share, request: request.clone(), name, bytes };
                            let reply = incoming(&core, &peer, start, &mut staged).await;
                            (request, staged, reply)
                        });
                    }
                    Wire::FileAbort { request } if starting.remove(&request).is_some() => {}
                    Wire::Clipboard { request, text, share } => {
                        // Another app may hold the clipboard for a while. Keep
                        // injecting input while the text is written. Trade-off: a
                        // paste that arrives within that wait can still paste the
                        // previous text.
                        let arriving = Arriving { share, started: follow::copy_here(&core) };
                        let accepted = accept_clipboard_text(&core, &peer.id, &text, share).and_then(|()| {
                            if clipboard_commits == 0 { Ok(()) } else { Err(FINISHING_CLIPBOARD.to_string()) }
                        });
                        match accepted {
                            Ok(()) => {
                                clipboard_commits += 1;
                                text_commits += 1;
                                committing = Some(arriving);
                                let (core, id) = (core.clone(), peer.id.clone());
                                commits.spawn(async move {
                                    let error = write_clipboard_text(&core, &id, text, arriving).await.err();
                                    if let (Some(_), Some(error)) = (share, &error) {
                                        follow::refused(&core, &id, "text", error);
                                    }
                                    (Commit::ClipboardText, Some(Wire::Ack { request, error }))
                                });
                            }
                            Err(error) => {
                                if share.is_some() {
                                    follow::refused(&core, &peer.id, "text", &error);
                                }
                                let reply = Wire::Ack { request, error: Some(error) };
                                if write_wire(&mut writer, &mut noise, &reply).await.is_err() { break; }
                            }
                        }
                    }
                    Wire::FileChunk { request, .. } if refused_chunks.contains(&request) => {}
                    Wire::FileChunk { request, data } => {
                        let chunk = Wire::FileChunk { request: request.clone(), data };
                        if let Some(reply) = incoming(&core, &peer, chunk, &mut files).await {
                            // Answer a refused transfer once instead of once per chunk.
                            if refused_chunks.len() >= REFUSED_TRANSFERS { refused_chunks.pop_front(); }
                            refused_chunks.push_back(request);
                            if write_wire(&mut writer, &mut noise, &reply).await.is_err() { break; }
                        }
                    }
                    wire => { if let Some(reply) = incoming(&core, &peer, wire, &mut files).await { if write_wire(&mut writer, &mut noise, &reply).await.is_err() { break; } } }
                }
            },
            next = outgoing.recv() => {
                if *cancel.borrow() { break; }
                let Some(message) = next else { break; };
                // Messages that are already queued, such as a key after the
                // motion before it, go out in one write. The cap keeps one
                // burst from delaying the next input.
                let (mut queued, mut count, mut sealed) = (Some(message), 0, Ok(()));
                while let Some(Outgoing { message, result }) = queued.take() {
                    if register_reply(&mut pending, &message, result) {
                        sealed = batch.push(&mut noise, &message);
                        if sealed.is_err() { break; }
                        count += 1;
                    }
                    if count < 16 && batch.len() < 16 * 1024 {
                        queued = outgoing.try_recv().ok();
                    }
                }
                if sealed.is_err() || batch.flush(&mut writer).await.is_err() { break; }
            }
        }
    }
    if farewell.load(Ordering::SeqCst) && probing {
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            write_wire(&mut writer, &mut noise, &Wire::Goodbye),
        )
        .await;
    }
    reader_task.abort();
    // A file can still be waiting for its drive. It is deleted once it is
    // there, which must not hold up the end of the session.
    let ended = core.clone();
    tokio::spawn(async move {
        while let Some(started) = starts.join_next().await {
            if let Ok((request, staged, _)) = started {
                if !staged.is_empty() {
                    ended.transfer_status(&request, "failed");
                }
            }
        }
    });
    release_transfers(&core, files, commits);
    if let Ok(mut incoming) = clipboard.incoming.lock() {
        *incoming = None;
    }
    for (_, result) in pending {
        let _ = result.send(Err(DISCONNECTED.into()));
    }
    if let Ok(mut sessions) = core.sessions.lock() {
        if sessions
            .get(&peer.id)
            .is_some_and(|s| s.generation == generation)
        {
            crate::input::stop_peer(&core, &peer.id);
            sessions.remove(&peer.id);
            if let Ok(mut consent) = core.consent.lock() {
                consent.forget(&peer.id);
            }
        }
    }
    stay_ended(&core);
}
/// Ends the incoming transfers of a closed connection.
fn release_transfers<T: 'static>(
    core: &Core,
    files: HashMap<String, IncomingFile>,
    mut commits: tokio::task::JoinSet<T>,
) {
    for id in files.keys() {
        core.transfer_status(id, "failed");
    }
    // A transfer that is already finishing records its own result. Dropping it
    // would leave it "receiving" and could delete files the clipboard already
    // lists. It checks permissions again before it touches the clipboard.
    commits.detach_all();
}
pub(super) fn session(core: &Core, id: &str) -> Result<Arc<Session>, String> {
    core.sessions
        .lock()
        .map_err(|_| "Network lock unavailable.")?
        .get(id)
        .cloned()
        .ok_or(NOT_CONNECTED.into())
}
async fn request(session: &Session, message: Wire) -> Result<(), String> {
    request_within(session, message, Duration::from_secs(30)).await
}
async fn request_within(session: &Session, message: Wire, limit: Duration) -> Result<(), String> {
    let (result, rx) = oneshot::channel();
    let operation = async {
        session
            .tx
            .send(Outgoing {
                message,
                result: Some(result),
            })
            .await
            .map_err(|_| DISCONNECTED.to_string())?;
        rx.await.map_err(|_| DISCONNECTED.to_string())?
    };
    tokio::time::timeout(limit, operation)
        .await
        .map_err(|_| "Peer did not acknowledge the request.".to_string())?
}
pub async fn send_clipboard(core: Arc<Core>, id: &str) -> Result<(), String> {
    if let Some(digest) = offer_clipboard(core.clone(), id, None).await? {
        follow::reached(&core, id, digest.content());
    }
    Ok(())
}

/// A share that control moving started, rather than Send clipboard.
struct Automatic<'a> {
    departure: Departure,
    /// What this departure already brought to the peer.
    delivered: Option<&'a ClipboardDigest>,
}

/// Sends the clipboard as a switch does, or skips what the peer holds.
#[cfg(test)]
async fn send_clipboard_content(
    core: Arc<Core>,
    id: &str,
    only_if_changed: bool,
) -> Result<bool, String> {
    let automatic = only_if_changed.then_some(Automatic {
        departure: Departure::Visit(Uuid::nil()),
        delivered: None,
    });
    offer_clipboard(core, id, automatic)
        .await
        .map(|sent| sent.is_some())
}

/// Sends the clipboard and records it as held by both computers. An
/// `automatic` share skips content the peer already holds. Returns what the
/// peer has now, unless there was nothing to send.
async fn offer_clipboard(
    core: Arc<Core>,
    id: &str,
    automatic: Option<Automatic<'_>>,
) -> Result<Option<ClipboardDigest>, String> {
    permit(&core, id, false)?;
    let session = session(&core, id)?;
    use crate::clipboard::Content;
    // Reading a picture decodes and hashes the whole bitmap. Skip that while
    // the clipboard has not changed since it held the picture both share.
    if automatic.is_some() {
        let sequence = core.clipboard.sequence();
        if sequence.is_some_and(|sequence| core.clipboard_sync.unchanged(id, sequence)) {
            return Ok(None);
        }
    }
    let rich = session.protocol >= crate::link::RICH_CLIPBOARD;
    let follows = session.protocol >= crate::link::CLIPBOARD_FOLLOWS;
    let text_limit = if follows {
        MAX_LONG_TEXT
    } else {
        MAX_CLIPBOARD
    };
    let mut rendered: Option<(u64, Option<Content>)> = None;
    let (content, sequence) = loop {
        let (content, counters) = core.clipboard.read_with_counters(rich, text_limit).await?;
        match counters {
            // Another copy came in between, or the app that copied rendered
            // it only now. What a second read finds tells which.
            Some((before, after)) if before != after && rendered.is_none() => {
                rendered = Some((before, content));
            }
            Some((before, after)) if before != after => return Err(CHANGING.into()),
            _ => {
                let sequence = counters.map(|(_, after)| after);
                if let (Some((before, first)), Some(after)) = (rendered, sequence) {
                    if first == content {
                        core.clipboard_follow.rendered(before, after);
                    }
                }
                break (content, sequence);
            }
        }
    };
    let describe = || match (&automatic, sequence) {
        (Some(automatic), Some(counter)) => {
            follow::describe(&core, id, automatic.departure, counter)
                .ok_or(CHANGING)
                .map(Some)
        }
        _ => Ok(None),
    };
    let mut share = describe()?;
    // Content that this departure delivered, or that both computers hold
    // since an earlier transfer, is not sent again.
    let skipped = |digest: &ClipboardDigest| {
        automatic.as_ref().is_some_and(|share| {
            share.delivered == Some(digest) || core.clipboard_sync.is_synced(id, digest, sequence)
        })
    };
    // Tells what the peer made of the copy, and passes the answer on.
    let answered = |share: Option<Share>, result: Result<(), String>| {
        let refusal = result.as_ref().err().map(String::as_str);
        if let (Some(share), None | Some(NEWER_COPY | ALREADY_THERE)) = (share, refusal) {
            core.clipboard_follow.dealt_with(id, share.copy);
        }
        result
    };
    let content = content.ok_or(NO_CONTENT)?;
    if !rich && !matches!(content, Content::Text(_)) {
        return Err("Update TrapLink on both computers to share copied files and images.".into());
    }
    let (format, reader, bytes, digest): (_, Box<dyn AsyncRead + Unpin + Send>, u64, _) =
        match content {
            Content::Text(text) => {
                if text.len() > text_limit {
                    return Err(if follows {
                        "Clipboard text exceeds 16 MiB."
                    } else {
                        "Clipboard text exceeds 24 KiB."
                    }
                    .into());
                }
                let digest = ClipboardDigest::Text(hash_bytes(text.as_bytes()));
                if skipped(&digest) {
                    return Ok(None);
                }
                let mut long = None;
                if text.len() > MAX_CLIPBOARD {
                    long = Some(text);
                } else {
                    let wire = Wire::Clipboard {
                        request: Uuid::new_v4().to_string(),
                        text,
                        share: share.filter(|_| follows),
                    };
                    // Control characters take up to six bytes in a message.
                    let encoded =
                        serde_json::to_vec(&wire).map_err(|_| "Invalid clipboard text.")?;
                    if encoded.len() + 16 <= MAX_FRAME {
                        permit(&core, id, false)?;
                        answered(share, request(&session, wire).await)?;
                    } else if let (true, Wire::Clipboard { text, .. }) = (follows, wire) {
                        long = Some(text);
                    } else {
                        return Err("Encoded clipboard text exceeds the message limit.".into());
                    }
                }
                let Some(text) = long else {
                    core.clipboard_sync.record(
                        id,
                        vec![digest.clone()],
                        false,
                        Some((&digest, sequence)),
                    );
                    return Ok(Some(digest));
                };
                let bytes = text.len() as u64;
                (
                    ClipboardFormat::Text,
                    Box::new(std::io::Cursor::new(text.into_bytes())),
                    bytes,
                    digest,
                )
            }
            Content::Files(paths) => {
                permit(&core, id, true)?;
                if paths.len() > 32 {
                    return Err("Copy up to 32 regular files at a time.".into());
                }
                let mut entries = Vec::new();
                let mut sources = Vec::new();
                let mut total = 0u64;
                let mut reader: Box<dyn AsyncRead + Unpin + Send> = Box::new(tokio::io::empty());
                for path in paths {
                    let name = safe_file_name(
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .ok_or("Invalid file name.")?,
                    )?;
                    let file = tokio::fs::File::open(&path)
                        .await
                        .map_err(|_| "Cannot open copied file.")?;
                    let meta = file
                        .metadata()
                        .await
                        .map_err(|_| "Cannot inspect copied file.")?;
                    if !meta.is_file() || meta.len() > MAX_FILE - total {
                        return Err("Copy regular files totaling at most 128 MiB.".into());
                    }
                    total += meta.len();
                    entries.push((name, meta.len()));
                    sources.push((path, meta.len(), meta.modified().ok()));
                    reader = Box::new(reader.chain(file.take(meta.len())));
                }
                // Fail before streaming: the receiver puts all files in one folder.
                if !distinct_names(entries.iter().map(|(name, _)| name.as_str())) {
                    return Err("Copied files must have different names.".into());
                }
                let digest = ClipboardDigest::Files(sources);
                if skipped(&digest) {
                    return Ok(None);
                }
                let now = sequence.filter(|now| core.clipboard_sync.outdated(id, &digest, *now));
                if let Some(counter) = now {
                    // The user edited a file since. The peer has this copy,
                    // but not what is in it now.
                    core.clipboard_follow.edited(counter);
                    share = describe()?;
                }
                (ClipboardFormat::Files(entries), reader, total, digest)
            }
            Content::Image {
                width,
                height,
                rgba,
            } => {
                let raw = ClipboardFormat::Image { width, height };
                raw.validate(rgba.len() as u64)?;
                let (rgba, digest) = image_digest(width, height, rgba).await?;
                if skipped(&digest) {
                    return Ok(None);
                }
                // Older peers only understand raw RGBA.
                let (format, payload) = if session.protocol >= crate::link::PNG_CLIPBOARD {
                    let png = tokio::task::spawn_blocking(move || {
                        crate::clipboard::encode_png(width, height, &rgba)
                    })
                    .await
                    .map_err(|_| "Clipboard task failed.")??;
                    (ClipboardFormat::Png { width, height }, png)
                } else {
                    (raw, rgba)
                };
                let bytes = payload.len() as u64;
                (
                    format,
                    Box::new(std::io::Cursor::new(payload)),
                    bytes,
                    digest,
                )
            }
        };
    format.validate(bytes)?;
    if automatic.is_some() {
        core.clipboard_follow.sending(id, digest.content());
    }
    let sent = send_stream(
        core.clone(),
        id,
        session,
        reader,
        "Clipboard".into(),
        bytes,
        Some((format, share.filter(|_| follows))),
    )
    .await;
    let there = matches!(&sent, Err(error) if error == ALREADY_THERE);
    match answered(share, sent.map(|_| ())) {
        Err(error) if !there => return Err(error),
        _ => {}
    }
    core.clipboard_sync
        .record(id, vec![digest.clone()], false, Some((&digest, sequence)));
    Ok(Some(digest))
}
pub async fn set_control(core: Arc<Core>, id: &str, enabled: bool) -> Result<(), String> {
    let session = session(&core, id)?;
    if !enabled {
        let mut state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
        if state.sending_to.as_deref() == Some(id) && state.flow.switch.peer().is_none() {
            state.sending_to = None;
            state.pending_control = None;
            // Stop locally even if the peer no longer drains its queue. In
            // that case socket teardown releases the peer's receiver lease.
            session.stop_untagged();
        }
        return Ok(());
    }
    crate::input::enabled(&core, id)?;
    let token = Uuid::new_v4();
    let (answer, response) = oneshot::channel();
    {
        // A legacy peer treats every stop as untagged. Queue its new focused
        // start only after the previous Flow transition has sent its last stop.
        let _transition = if session.protocol < crate::link::SCOPED_FLOW {
            Some(crate::flow::transition(&core).await?)
        } else {
            None
        };
        let slot = tokio::time::timeout(Duration::from_secs(3), session.tx.reserve())
            .await
            .map_err(|_| "Peer is not responding.")?
            .map_err(|_| "Peer disconnected.")?;
        let mut state = crate::input::reserve_input(&core, id)?;
        if state.busy() {
            return Err("Stop the existing input session first.".into());
        }
        state.sending_to = Some(id.into());
        state.pending_control = Some(token);
        slot.send(Outgoing {
            message: Wire::ControlStart {
                request: token.to_string(),
            },
            result: Some(answer),
        });
    }
    let result = tokio::time::timeout(Duration::from_secs(30), response).await;
    let mut state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
    if state.pending_control != Some(token) {
        return Err("Focused control ended before the peer confirmed.".into());
    }
    state.pending_control = None;
    // A timed-out request may already have started a receiver. Queue the
    // matching stop before making room for another local session.
    if result.is_err() {
        session.stop_untagged();
    }
    let result = result
        .map_err(|_| "Peer did not acknowledge the request.".to_string())
        .and_then(|answer| answer.map_err(|_| "Peer disconnected.".to_string()))
        .and_then(|answer| answer);
    if result.is_err() {
        state.sending_to = None;
    }
    result
}
pub async fn request_input_consent(core: Arc<Core>, id: &str, flow: bool) -> Result<(), String> {
    let session = session(&core, id)?;
    if session.protocol < crate::consent::PROTOCOL {
        return Err(crate::consent::OUTDATED.into());
    }
    core.consent
        .lock()
        .map_err(|_| "Consent lock unavailable.")?
        .begin_outgoing(id, Instant::now())?;
    let result = request_within(
        &session,
        Wire::InputConsent {
            request: Uuid::new_v4().to_string(),
            flow,
        },
        crate::consent::REQUEST_TIMEOUT,
    )
    .await
    .map_err(|error| {
        if error == "Peer did not acknowledge the request." {
            crate::consent::EXPIRED.to_string()
        } else {
            error
        }
    });
    if let Ok(mut consent) = core.consent.lock() {
        consent.end_outgoing(id);
    }
    result
}
#[cfg(all(test, windows))]
async fn flow_start(
    core: &Core,
    id: &str,
    token: Uuid,
    edge: FlowEdge,
    entry: f64,
    clipboard: bool,
) -> Result<(), String> {
    let session = session(core, id)?;
    flow_start_on(&session, token, edge, entry, clipboard, None).await
}
pub(super) async fn flow_start_on(
    session: &Session,
    token: Uuid,
    edge: FlowEdge,
    entry: f64,
    clipboard: bool,
    stay: Option<Stay>,
) -> Result<(), String> {
    crate::flow::validate_entry(entry)?;
    request(
        session,
        Wire::FlowStart {
            request: token.to_string(),
            session: (session.protocol >= crate::link::SCOPED_FLOW).then_some(token),
            edge,
            entry,
            clipboard,
            stay: stay.filter(|_| session.protocol >= crate::link::CLIPBOARD_FOLLOWS),
        },
    )
    .await
}
#[cfg(all(test, windows))]
async fn send_flow(core: &Core, id: &str, token: Uuid, packet: FlowPacket) -> Result<(), String> {
    let link = session(core, id)?;
    send_flow_on(core, id, &link, token, packet).await
}
pub(super) async fn send_flow_on(
    core: &Core,
    id: &str,
    session: &Session,
    token: Uuid,
    mut packet: FlowPacket,
) -> Result<(), String> {
    if session.protocol < crate::link::CAPS_LOCK_SYNC {
        if let FlowPacket::Input { caps_lock, .. } = &mut packet {
            *caps_lock = None;
        }
    }
    let scoped = (session.protocol >= crate::link::SCOPED_FLOW).then_some(token);
    let slot = tokio::time::timeout(Duration::from_secs(2), session.tx.reserve())
        .await
        .map_err(|_| "Peer stopped receiving input.".to_string())?
        .map_err(|_| "Peer disconnected.")?;
    if scoped.is_none() && matches!(packet, FlowPacket::Input { .. } | FlowPacket::Keepalive) {
        // A legacy receiver cannot reject late input. Check our lease after
        // any wait for channel capacity and enqueue while it is still active.
        let state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
        if state.flow.forwarding() == Some(id) && state.flow.switch_id() == Some(token) {
            slot.send(Outgoing {
                message: packet.into_wire(None),
                result: None,
            });
        }
    } else {
        slot.send(Outgoing {
            message: packet.into_wire(scoped),
            result: None,
        });
    }
    Ok(())
}
pub async fn release_flow_control(core: &Arc<Core>, peer: &str, token: Uuid) -> Result<(), String> {
    let ended = end_visit(core, peer, token).await?;
    control_released(core, peer, Some(ended));
    Ok(())
}
async fn end_visit(core: &Core, peer: &str, token: Uuid) -> Result<Ended, String> {
    let link = session(core, peer);
    let (ended, link, stop) = {
        let mut state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
        let ended = state
            .stop_flow(peer, token)
            .ok_or("Control has already moved. Check the current computer.")?;
        let Ok(link) = link else {
            return Ok(ended);
        };
        if link.protocol < crate::link::SCOPED_FLOW {
            // Enqueue the untagged stop before a new legacy start. If the
            // queue is full, closing this connection releases its receiver.
            link.stop_untagged();
            return Ok(ended);
        }
        let stop = Outgoing {
            message: FlowPacket::Stop.into_wire(Some(token)),
            result: None,
        };
        match link.tx.try_send(stop) {
            Err(mpsc::error::TrySendError::Full(stop)) => (ended, link, stop),
            _ => return Ok(ended),
        }
    };
    // Local capture has already been released. A full queue may delay only
    // the notification for this visit, never the user's physical pointer.
    if tokio::time::timeout(Duration::from_secs(2), link.tx.send(stop))
        .await
        .is_err()
    {
        let _ = link.cancel.send(true);
    }
    Ok(ended)
}
pub fn try_send(core: &Core, id: &str, message: Wire) {
    if let Ok(session) = session(core, id) {
        let _ = session.tx.try_send(Outgoing {
            message,
            result: None,
        });
    }
}
pub fn is_connected(core: &Core, id: &str) -> bool {
    session(core, id).is_ok()
}
pub fn clipboard_permitted(core: &Core, id: &str) -> bool {
    permit(core, id, false).is_ok()
}
pub async fn send_input(
    core: Arc<Core>,
    id: &str,
    event: Option<InputEvent>,
) -> Result<(), String> {
    {
        let state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
        if state.sending_to.as_deref() != Some(id)
            || state.pending_control.is_some()
            || state.flow.switch.peer().is_some()
        {
            return Err("Start focused control first.".into());
        }
    }
    // After the session check: an emergency stop ends the session and turns
    // sharing off, and that is no missing permission.
    crate::input::enabled(&core, id)?;
    if let Some(event) = &event {
        crate::input::validate(event)?;
    }
    let session = session(&core, id)?;
    let message = event
        .map(|event| Wire::Input { event })
        .unwrap_or(Wire::InputKeepalive);
    tokio::time::timeout(
        Duration::from_secs(3),
        session.tx.send(Outgoing {
            message,
            result: None,
        }),
    )
    .await
    .map_err(|_| "Peer stopped receiving input.".to_string())?
    .map_err(|_| "Peer disconnected.".into())
}
async fn finish_clipboard(
    core: &Arc<Core>,
    id: &str,
    staged: &Path,
    format: &ClipboardFormat,
    arriving: Arriving,
) -> Result<(), String> {
    use crate::clipboard::Content;
    match format {
        ClipboardFormat::Image { width, height } => {
            let rgba = tokio::fs::read(staged)
                .await
                .map_err(|_| "Cannot read received image.")?;
            format.validate(rgba.len() as u64)?;
            let (rgba, digest) = image_digest(*width, *height, rgba).await?;
            let picture = Content::Image {
                width: *width,
                height: *height,
                rgba,
            };
            let sequence = write_copy(core, id, format.clone(), picture, arriving).await?;
            record_received(core, id, Some(digest), "picture", sequence).await;
            Ok(())
        }
        ClipboardFormat::Files(entries) => {
            let directory = tempfile::Builder::new()
                .prefix("Clipboard-")
                .tempdir_in(staged.parent().ok_or("Missing receive folder.")?)
                .map_err(|_| "Cannot create clipboard folder.")?;
            let mut source = tokio::fs::File::open(staged)
                .await
                .map_err(|_| "Cannot open received files.")?;
            let mut paths = Vec::new();
            for (name, size) in entries {
                let path = directory.path().join(safe_file_name(name)?);
                let mut out = tokio::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&path)
                    .await
                    .map_err(|_| "Cannot create copied file (check for duplicate names).")?;
                let n = tokio::io::copy(&mut (&mut source).take(*size), &mut out)
                    .await
                    .map_err(|_| "Cannot unpack copied files.")?;
                if n != *size {
                    return Err("Incomplete copied file.".into());
                }
                out.flush()
                    .await
                    .map_err(|_| "Cannot finish copied file.")?;
                paths.push(path);
            }
            permit_transfer(core, id, Some(format))?;
            // The clipboard points into this folder, so it must outlive the
            // handle. Anything that fails from here removes it explicitly.
            let kept = directory.keep();
            let content = Content::Files(paths.clone());
            let written = write_copy(core, id, format.clone(), content, arriving).await;
            let sequence = match written {
                Ok(sequence) => sequence,
                Err(error) => {
                    let _ = tokio::fs::remove_dir_all(&kept).await;
                    return Err(error);
                }
            };
            // The folder stays like any received file: the user may open,
            // edit or link to these copies. The ledger keeps Flow from
            // sending the same copy again, so folders appear only for new copies.
            record_received(core, id, files_digest(&paths).await, "files", sequence).await;
            Ok(())
        }
        // These are staged in memory and finished from there.
        ClipboardFormat::Png { .. } | ClipboardFormat::Text => {
            Err("Received file is closed.".into())
        }
    }
}

/// Puts a received PNG on the clipboard as the picture the peer declared.
async fn finish_picture(
    core: &Arc<Core>,
    id: &str,
    png: Vec<u8>,
    format: &ClipboardFormat,
    arriving: Arriving,
) -> Result<(), String> {
    let ClipboardFormat::Png { width, height } = *format else {
        return Err("Invalid clipboard dimensions, file list or size (maximum 128 MiB).".into());
    };
    format.validate(png.len() as u64)?;
    let rgba =
        tokio::task::spawn_blocking(move || crate::clipboard::decode_png(&png, width, height))
            .await
            .map_err(|_| "Clipboard task failed.")??;
    let decoded = ClipboardFormat::Image { width, height };
    decoded.validate(rgba.len() as u64)?;
    let (rgba, digest) = image_digest(width, height, rgba).await?;
    let picture = crate::clipboard::Content::Image {
        width,
        height,
        rgba,
    };
    let sequence = write_copy(core, id, format.clone(), picture, arriving).await?;
    record_received(core, id, Some(digest), "picture", sequence).await;
    Ok(())
}

/// Records what both computers hold after a copy arrived from `id` and was
/// written, which left the change counter at `sequence`. The system clipboard
/// may convert what TrapLink wrote, so the content it reads back counts as
/// already shared too. That keeps Flow from echoing it.
async fn record_received(
    core: &Arc<Core>,
    id: &str,
    received: Option<ClipboardDigest>,
    content: &'static str,
    sequence: Option<u64>,
) {
    let mut synced: Vec<ClipboardDigest> = received.into_iter().collect();
    if let Ok((Some(content), read)) = core.clipboard.read_with_counters(true, MAX_LONG_TEXT).await
    {
        // With another counter this is already somebody's next copy, which
        // the peer does not have.
        if read == sequence.map(|sequence| (sequence, sequence)) {
            if let Some(digest) = content_digest(content).await {
                if !synced.contains(&digest) {
                    synced.push(digest);
                }
            }
        }
    }
    let current = synced.first().cloned();
    core.clipboard_sync.record(
        id,
        synced,
        true,
        current.as_ref().map(|digest| (digest, sequence)),
    );
    follow::received(core, id, content);
}

pub async fn send_file(core: Arc<Core>, id: &str, path: &Path) -> Result<Transfer, String> {
    permit(&core, id, true)?;
    let session = session(&core, id)?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("Cannot open chosen file: {e}"))?;
    let meta = file.metadata().await.map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err("Choose a regular file of at most 128 MiB.".into());
    }
    let name = safe_file_name(
        path.file_name()
            .and_then(|p| p.to_str())
            .ok_or("File name is not UTF-8.")?,
    )?;
    send_stream(core, id, session, file, name, meta.len(), None).await
}

async fn send_stream(
    core: Arc<Core>,
    id: &str,
    session: Arc<Session>,
    mut file: impl AsyncRead + Unpin,
    name: String,
    bytes: u64,
    copied: Option<(ClipboardFormat, Option<Share>)>,
) -> Result<Transfer, String> {
    let (clipboard, share) = copied.unzip();
    let share = share.flatten();
    let peer_name = core
        .data
        .lock()
        .map_err(|_| "Settings lock unavailable.")?
        .peers
        .iter()
        .find(|p| p.peer.id == id)
        .map(|p| p.peer.name.clone())
        .ok_or("Unknown peer.")?;
    let mut transfer = Transfer {
        id: Uuid::new_v4().to_string(),
        file_name: name.clone(),
        peer_name,
        direction: "outgoing".into(),
        bytes,
        status: "sending".into(),
        created_at: now(),
    };
    // An automatic copy can be refused for a moment and offered again. It is
    // only worth listing once the peer takes it.
    let listed_when_accepted = clipboard.is_some();
    if !listed_when_accepted {
        core.push_transfer(transfer.clone());
    }
    let mut transfer_guard = OutgoingTransferGuard {
        core: core.clone(),
        session: session.clone(),
        id: transfer.id.clone(),
        complete: false,
    };
    let result: Result<(), String> = async {
        request(
            &session,
            Wire::FileStart {
                request: transfer.id.clone(),
                clipboard: clipboard.clone(),
                share,
                name,
                bytes,
            },
        )
        .await?;
        if listed_when_accepted {
            core.push_transfer(transfer.clone());
        }
        let mut buffer = vec![0u8; CHUNK];
        let mut total = 0u64;
        loop {
            permit_transfer(&core, id, clipboard.as_ref())?;
            // The user copied something else in the meantime. That should not
            // have to wait for the rest of this one.
            if share.is_some_and(|share| follow::replaced(&core, id, share)) {
                return Err(CHANGING.into());
            }
            // The receiver can refuse a transfer it accepted, for example when
            // its disk is full or the user turned sharing off. Stop sending.
            if let Some(error) = take_refusal(&session.refused, &transfer.id) {
                return Err(error);
            }
            let count = file.read(&mut buffer).await.map_err(|e| e.to_string())?;
            if count == 0 {
                break;
            }
            total += count as u64;
            if total > bytes {
                return Err("File changed while sending.".into());
            }
            // Allow the reader to prepare the next chunk as the writer sends
            // this one. Filling the shared queue with bulk data makes cursor
            // updates and handoffs wait behind up to a megabyte per transfer.
            let (dequeued, ready) = oneshot::channel();
            tokio::time::timeout(Duration::from_secs(5), async {
                session
                    .tx
                    .send(Outgoing {
                        message: Wire::FileChunk {
                            request: transfer.id.clone(),
                            data: STANDARD.encode(&buffer[..count]),
                        },
                        result: Some(dequeued),
                    })
                    .await
                    .map_err(|_| DISCONNECTED.to_string())?;
                ready.await.map_err(|_| DISCONNECTED.to_string())?
            })
            .await
            .map_err(|_| "Peer stopped receiving the file.".to_string())??;
        }
        if total != bytes {
            return Err("File changed while sending.".into());
        }
        request_within(
            &session,
            Wire::FileEnd {
                request: transfer.id.clone(),
            },
            SAVING,
        )
        .await
    }
    .await;
    // Report the receiver's own reason rather than a later "Unknown transfer."
    let result = match (result, take_refusal(&session.refused, &transfer.id)) {
        (Err(_), Some(refusal)) => Err(refusal),
        (result, _) => result,
    };
    if result.is_ok() {
        transfer.status = "complete".into();
    }
    settle_transfer(&core, &transfer.id, &result);
    transfer_guard.complete = result.is_ok();
    result.map(|_| transfer)
}

#[cfg(test)]
mod tests {
    use super::*;

    mod follow;
    mod links;
    mod order;

    #[test]
    fn rediscovery_scans_current_subnets_without_self_or_stale_address() {
        let own = [Ipv4Addr::new(192, 168, 18, 7), Ipv4Addr::new(10, 5, 0, 2)];
        let stale: SocketAddr = "192.168.18.71:48372".parse().unwrap();
        let targets = scan_targets(&own, stale);
        assert_eq!(targets.len(), 254 * 2 - 3);
        assert!(targets.iter().all(|t| t.port() == 48372));
        assert!(!targets.contains(&"192.168.18.7:48372".parse().unwrap()));
        assert!(!targets.contains(&stale));
        assert!(targets.contains(&"192.168.18.20:48372".parse().unwrap()));
        assert!(targets.contains(&"10.5.0.9:48372".parse().unwrap()));
        let many: Vec<_> = (0..8).map(|n| Ipv4Addr::new(192, 168, n, 1)).collect();
        let limited = scan_targets(&many, stale);
        assert_eq!(limited.len(), MAX_SCAN_SUBNETS * 253);
    }

    fn encoded_test_invitation() -> EncodedInvitation {
        EncodedInvitation {
            candidates: vec!["192.168.1.20:48372".into(), "10.5.0.2:48372".into()],
            key: URL_SAFE_NO_PAD.encode([21u8; 32]),
            public_key: URL_SAFE_NO_PAD.encode([42u8; 32]),
            expires_at: 1_700_000_300,
        }
    }

    fn raw_invitation(value: &serde_json::Value) -> String {
        format!(
            "{INVITATION_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap())
        )
    }

    async fn settle(check: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the expected state never came");
    }

    fn local_invite(core: &Arc<Core>, port: u16) -> PairingInvite {
        create_invite_for_addresses(core, vec![format!("127.0.0.1:{port}")]).unwrap()
    }

    #[test]
    fn invitation_round_trip_contains_all_addresses_and_pins_identity() {
        let encoded = encoded_test_invitation();
        let code = raw_invitation(&serde_json::to_value(&encoded).unwrap());
        let parsed = decode_invitation(&format!("  {code}\n"), 1_700_000_000).unwrap();
        assert_eq!(parsed.candidates.len(), 2);
        assert_eq!(parsed.candidates[0].to_string(), encoded.candidates[0]);
        assert_eq!(parsed.candidates[1].to_string(), encoded.candidates[1]);
        assert_eq!(parsed.key, [21u8; 32]);
        assert_eq!(parsed.public_key, [42u8; 32]);
    }

    #[test]
    fn invitation_rejects_expiry_invalid_schema_and_nonlocal_destinations() {
        let valid = serde_json::to_value(encoded_test_invitation()).unwrap();
        let code = raw_invitation(&valid);
        assert!(decode_invitation(&code, 1_700_000_300)
            .err()
            .unwrap()
            .contains("expired"));
        // A code that outlives the 5-minute lifetime by more than the clock
        // tolerance was not made by TrapLink.
        assert!(decode_invitation(&code, 1_700_000_300 - 421).is_err());
        assert!(
            decode_invitation(&code.replacen("v1:", "v2:", 1), 1_700_000_000)
                .err()
                .unwrap()
                .contains("version")
        );
        for malformed in [
            "",
            "abc",
            "traplink:v1:%",
            "traplink:v1:e30",
            "https://example.com/",
        ] {
            assert!(decode_invitation(malformed, 1_700_000_000).is_err());
        }
        assert!(decode_invitation(&"x".repeat(MAX_INVITATION_LENGTH + 1), 1_700_000_000).is_err());
        for address in [
            "8.8.8.8:48372",
            "example.com:48372",
            "192.168.1.20:80",
            "0.0.0.0:48372",
            "[2001:4860:4860::8888]:48372",
            "https://192.168.1.20:48372",
        ] {
            let mut invalid = valid.clone();
            invalid["candidates"] = serde_json::json!([address]);
            assert!(decode_invitation(&raw_invitation(&invalid), 1_700_000_000).is_err());
        }
        for candidates in [
            vec![],
            vec!["192.168.1.20:48372"; 2],
            vec!["192.168.1.20:48372"; 9],
        ] {
            let mut invalid = valid.clone();
            invalid["candidates"] = serde_json::json!(candidates);
            assert!(decode_invitation(&raw_invitation(&invalid), 1_700_000_000).is_err());
        }
        for field in ["key", "publicKey"] {
            for invalid_key in [
                "".to_string(),
                "!".to_string(),
                URL_SAFE_NO_PAD.encode([1u8; 31]),
            ] {
                let mut invalid = valid.clone();
                invalid[field] = serde_json::json!(invalid_key);
                assert!(decode_invitation(&raw_invitation(&invalid), 1_700_000_000).is_err());
            }
        }
        let mut invalid = valid.clone();
        invalid["extra"] = serde_json::json!(true);
        assert!(decode_invitation(&raw_invitation(&invalid), 1_700_000_000).is_err());
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("publicKey");
        assert!(decode_invitation(&raw_invitation(&missing), 1_700_000_000).is_err());
    }

    #[test]
    fn invitation_from_a_computer_with_a_fast_clock_still_pairs() {
        let code = raw_invitation(&serde_json::to_value(encoded_test_invitation()).unwrap());
        // The inviting computer runs 30 seconds and 2 minutes ahead.
        assert!(decode_invitation(&code, 1_700_000_300 - 300 - 30).is_ok());
        assert!(decode_invitation(&code, 1_700_000_300 - 420).is_ok());
        // Tolerance never extends how long a code stays usable here.
        assert!(decode_invitation(&code, 1_700_000_300).is_err());
    }

    fn staged_path(file: &IncomingFile) -> PathBuf {
        match &file.staging {
            Staging::Disk { temporary, .. } => temporary.clone(),
            Staging::Memory(_) => panic!("expected a transfer staged on disk"),
        }
    }

    fn receiving_fixture() -> (tempfile::TempDir, Arc<Core>, Peer) {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let peer = Peer {
            flow_clipboard: false,
            id: Uuid::new_v4().to_string(),
            name: "Test peer".into(),
            address: "127.0.0.1:48373".into(),
            platform: "windows".into(),
            fingerprint: "test".into(),
            connected: true,
            trusted: true,
            last_seen: None,
            permissions: PeerPermissions {
                files: true,
                clipboard: false,
                input: false,
            },
        };
        core.data.lock().unwrap().peers.push(TrustedPeer {
            peer: peer.clone(),
            public_key: String::new(),
        });
        (directory, core, peer)
    }
    #[test]
    fn emergency_release_disconnects_only_the_active_peer_if_queues_are_full() {
        let (_directory, core, peer) = receiving_fixture();
        let mut receivers = Vec::new();
        for (id, busy) in [
            (&peer.id[..], true),
            ("busy-file-peer", true),
            ("idle-peer", false),
        ] {
            let (tx, messages) = mpsc::channel(1);
            let (cancel, cancelled) = watch::channel(false);
            let link = Arc::new(Session::new(tx, cancel, Uuid::new_v4()));
            if busy {
                link.tx
                    .try_send(Outgoing {
                        message: Wire::Ping,
                        result: None,
                    })
                    .unwrap();
            }
            core.sessions.lock().unwrap().insert(id.to_owned(), link);
            receivers.push((messages, cancelled));
        }
        core.data.lock().unwrap().settings.input_enabled = true;
        core.input.lock().unwrap().sending_to = Some(peer.id);
        crate::stop_all_input(&core, true);
        assert!(!core.data.lock().unwrap().settings.input_enabled);
        assert!(core.input.lock().unwrap().sending_to.is_none());
        assert!(*receivers[0].1.borrow());
        assert!(!*receivers[1].1.borrow());
        assert!(matches!(
            receivers[2].0.try_recv().unwrap().message,
            Wire::EmergencyStop
        ));
    }
    #[test]
    fn disconnected_or_replaced_sessions_cannot_process_queued_messages() {
        let (_directory, core, peer) = receiving_fixture();
        let (tx, _) = mpsc::channel(1);
        let (cancel, _) = watch::channel(false);
        let old = Uuid::new_v4();
        let current = Uuid::new_v4();
        core.sessions
            .lock()
            .unwrap()
            .insert(peer.id.clone(), Arc::new(Session::new(tx, cancel, current)));
        assert!(!is_current_session(&core, &peer.id, old));
        assert!(is_current_session(&core, &peer.id, current));
        disconnect(&core, &peer.id).unwrap();
        assert!(!is_current_session(&core, &peer.id, current));
    }

    /// Listens like the app does, on every address and a free port.
    async fn listening_core(directory: &Path) -> (Arc<Core>, u16, tokio::task::JoinHandle<()>) {
        let port = std::net::TcpListener::bind("0.0.0.0:0")
            .and_then(|socket| socket.local_addr())
            .unwrap()
            .port();
        let core = Core::for_test(directory.to_path_buf(), port);
        let task = tokio::spawn(listen(core.clone()));
        tokio::time::timeout(Duration::from_secs(3), async {
            while !core.listening.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the listener never started");
        (core, port, task)
    }

    #[tokio::test]
    async fn an_emergency_stop_here_is_not_reported_as_a_missing_permission_there() {
        let (_directory, core, peer) = receiving_fixture();
        {
            let mut data = core.data.lock().unwrap();
            data.settings.input_enabled = true;
            data.peers[0].peer.permissions.input = true;
        }
        core.input.lock().unwrap().sending_to = Some(peer.id.clone());
        crate::emergency_stop_core(&core);
        // The control pane's next keepalive or key release.
        let error = send_input(core, &peer.id, None).await.unwrap_err();
        assert_eq!(error, "Start focused control first.");
    }

    #[tokio::test]
    async fn reconnecting_to_a_computer_that_forgot_this_one_says_to_pair_again() {
        let other_dir = tempfile::tempdir().unwrap();
        let (other, port, task) = listening_core(other_dir.path()).await;
        let here_dir = tempfile::tempdir().unwrap();
        let here = Core::for_test(here_dir.path().to_path_buf(), 48372);
        let invite = local_invite(&other, port);
        let paired = connect_invitation(here.clone(), &invite.invitation)
            .await
            .unwrap();
        // The person chooses Forget computer on the other computer.
        let here_id = here.data.lock().unwrap().device_id.clone();
        crate::remove_peer(&other, &here_id).unwrap();
        disconnect(&here, &paired.id).unwrap();
        // The other computer is on, reachable and has TrapLink open.
        let error = connect(here, format!("127.0.0.1:{port}"), None, Some(paired.id))
            .await
            .err();
        task.abort();
        assert_eq!(error.as_deref(), Some(REJECTED));
    }

    #[tokio::test]
    async fn another_computer_at_the_saved_address_is_not_a_changed_identity() {
        let third_dir = tempfile::tempdir().unwrap();
        let (_third, port, task) = listening_core(third_dir.path()).await;
        // The paired computer is off, and a third one has its address now.
        let (_directory, core, off) = receiving_fixture();
        core.data.lock().unwrap().peers[0].public_key = STANDARD.encode([42u8; 32]);
        let address = format!("127.0.0.1:{port}");
        let error = connect(core.clone(), address.clone(), None, Some(off.id))
            .await
            .err();
        assert_eq!(error.as_deref(), Some(OTHER_IDENTITY));
        // Nor does it matter when the search of the network runs into it.
        let found = try_candidates(
            &core,
            vec![address.parse().unwrap()],
            &[42u8; 32],
            tokio::time::Instant::now() + CONNECTION_TIMEOUT,
            "not found".into(),
        )
        .await;
        task.abort();
        assert_eq!(found.err().as_deref(), Some("not found"));
    }

    #[tokio::test]
    async fn caps_state_is_scoped_to_supported_visits() {
        let (_directory, core, peer) = receiving_fixture();
        let token = Uuid::new_v4();
        for protocol in [crate::link::PNG_CLIPBOARD, crate::link::CAPS_LOCK_SYNC] {
            let (tx, mut rx) = mpsc::channel(1);
            let (cancel, _) = watch::channel(false);
            let session = Session {
                protocol,
                ..Session::new(tx, cancel, Uuid::new_v4())
            };
            send_flow_on(
                &core,
                &peer.id,
                &session,
                token,
                FlowPacket::Input {
                    event: InputEvent::Key {
                        key: "KeyA".into(),
                        down: true,
                    },
                    caps_lock: Some(false),
                },
            )
            .await
            .unwrap();
            let json = serde_json::to_value(rx.recv().await.unwrap().message).unwrap();
            let supported = protocol >= crate::link::CAPS_LOCK_SYNC;
            assert_eq!(json["packet"].get("caps_lock").is_some(), supported);
            let Wire::Flow {
                session,
                packet: FlowPacket::Input { caps_lock, .. },
            } = serde_json::from_value(json).unwrap()
            else {
                panic!("missing Flow input")
            };
            assert_eq!(session, token);
            assert_eq!(caps_lock, supported.then_some(false));
        }
    }

    #[tokio::test]
    async fn flow_starts_use_the_peer_protocol_and_keep_the_legacy_wire_shape() {
        let protocols = [
            crate::consent::PROTOCOL,
            crate::link::SCOPED_FLOW,
            crate::link::CLIPBOARD_FOLLOWS,
        ];
        let stay = Some(Stay::by(Uuid::new_v4(), 1));
        for protocol in protocols {
            let (tx, mut rx) = mpsc::channel(1);
            let (cancel, _) = watch::channel(false);
            let link = Session {
                protocol,
                ..Session::new(tx, cancel, Uuid::new_v4())
            };
            let token = Uuid::new_v4();
            let start = flow_start_on(&link, token, FlowEdge::Right, 0.5, false, stay);
            let ack = async {
                let outgoing = rx.recv().await.unwrap();
                let json = serde_json::to_value(&outgoing.message).unwrap();
                assert_eq!(json["kind"], "flow_start");
                assert_eq!(json["request"], token.to_string());
                let numbered = protocol >= crate::link::CLIPBOARD_FOLLOWS;
                assert_eq!(json.get("stay").is_some(), numbered);
                if protocol >= crate::link::SCOPED_FLOW {
                    assert_eq!(json["session"], token.to_string());
                } else {
                    assert!(json.get("session").is_none());
                    let decoded: Wire = serde_json::from_value(json).unwrap();
                    assert!(matches!(decoded, Wire::FlowStart { session: None, .. }));
                }
                outgoing.result.unwrap().send(Ok(())).unwrap();
            };
            tokio::join!(start, ack).0.unwrap();
        }
        assert!(matches!(
            FlowPacket::Stop.into_wire(None),
            Wire::ControlStop
        ));
        assert!(matches!(
            FlowPacket::Keepalive.into_wire(None),
            Wire::InputKeepalive
        ));
        assert!(matches!(
            FlowPacket::Return { entry: 0.5 }.into_wire(None),
            Wire::FlowReturn { .. }
        ));
    }

    #[tokio::test]
    async fn a_legacy_focused_start_waits_for_the_previous_flow_stop() {
        let (_directory, core, peer) = receiving_fixture();
        {
            let mut data = core.data.lock().unwrap();
            data.settings.input_enabled = true;
            data.peers[0].peer.permissions.input = true;
        }
        let (tx, mut rx) = mpsc::channel(2);
        let (cancel, _) = watch::channel(false);
        let link = Arc::new(Session {
            protocol: crate::consent::PROTOCOL,
            ..Session::new(tx, cancel, Uuid::new_v4())
        });
        core.sessions
            .lock()
            .unwrap()
            .insert(peer.id.clone(), link.clone());

        // A canceled Flow start still owns its transition until a delayed
        // acknowledgement has been answered with the final untagged stop.
        let previous = crate::flow::transition(&core).await.unwrap();
        let focused = set_control(core.clone(), &peer.id, true);
        tokio::pin!(focused);
        tokio::select! {
            biased;
            result = &mut focused => panic!("focused start completed early: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        send_flow_on(&core, &peer.id, &link, Uuid::new_v4(), FlowPacket::Stop)
            .await
            .unwrap();
        drop(previous);

        let acknowledge = async {
            assert!(matches!(
                rx.recv().await.unwrap().message,
                Wire::ControlStop
            ));
            let start = rx.recv().await.unwrap();
            assert!(matches!(start.message, Wire::ControlStart { .. }));
            start.result.unwrap().send(Ok(())).unwrap();
        };
        tokio::join!(focused, acknowledge).0.unwrap();
        assert!(crate::input::active_with(&core, &peer.id));
    }

    #[tokio::test]
    async fn returning_control_releases_local_capture_before_a_full_queue_drains() {
        let (_directory, core, peer) = receiving_fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let (cancel, _) = watch::channel(false);
        let link = Arc::new(Session::new(tx, cancel, Uuid::new_v4()));
        core.sessions
            .lock()
            .unwrap()
            .insert(peer.id.clone(), link.clone());
        link.tx
            .try_send(Outgoing {
                message: Wire::Ping,
                result: None,
            })
            .unwrap();
        let start = || {
            let mut input = core.input.lock().unwrap();
            input.sending_to = Some(peer.id.clone());
            let token = input
                .flow
                .begin_switch(&peer.id, FlowEdge::Left, Instant::now(), link.clone())
                .unwrap();
            assert!(input.flow.switch.apply(crate::flow::SwitchEvent::Started {
                peer: peer.id.clone(),
                ok: true
            }));
            token
        };
        let first = start();
        let release = tokio::spawn({
            let (core, id) = (core.clone(), peer.id.clone());
            async move { release_flow_control(&core, &id, first).await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while crate::input::active_with(&core, &peer.id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the occupied slot must not prevent a local release");
        let second = start();
        assert!(matches!(rx.recv().await.unwrap().message, Wire::Ping));
        release.await.unwrap().unwrap();
        assert!(
            matches!(rx.recv().await.unwrap().message, Wire::Flow { session, packet: FlowPacket::Stop } if session == first)
        );
        assert_eq!(core.input.lock().unwrap().flow.switch_id(), Some(second));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_returned_receiver_can_accept_a_new_visit_before_the_old_stop() {
        let (_dir, core, peer) = receiving_fixture();
        {
            let mut data = core.data.lock().unwrap();
            data.settings.input_enabled = true;
            data.peers[0].peer.permissions.input = true;
        }
        let mut files = HashMap::new();
        let start = |token: Uuid| Wire::FlowStart {
            request: token.to_string(),
            session: Some(token),
            edge: FlowEdge::Left,
            entry: 1.0,
            clipboard: false,
            stay: None,
        };
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(matches!(
            incoming(&core, &peer, start(first), &mut files).await,
            Some(Wire::Ack { error: None, .. })
        ));
        assert!(matches!(
            incoming(&core, &peer, start(second), &mut files).await,
            Some(Wire::Ack { error: Some(_), .. })
        ));
        let movement = FlowPacket::Input {
            caps_lock: None,
            event: InputEvent::MoveBy { dx: 100, dy: 0 },
        };
        assert!(
            matches!(incoming_input(&core, &peer, Some(first), movement),
            Some(Wire::Flow { session, packet: FlowPacket::Return { .. } }) if session == first)
        );
        assert!(matches!(
            incoming(&core, &peer, start(second), &mut files).await,
            Some(Wire::Ack { error: None, .. })
        ));
        incoming_input(&core, &peer, Some(first), FlowPacket::Stop);
        assert!(incoming_input(&core, &peer, Some(second), FlowPacket::Keepalive).is_none());
        assert!(core.input.lock().unwrap().last_return.is_none());
        let movement = FlowPacket::Input {
            caps_lock: None,
            event: InputEvent::MoveBy { dx: 100, dy: 0 },
        };
        assert!(
            matches!(incoming_input(&core, &peer, Some(second), movement),
            Some(Wire::Flow { session, packet: FlowPacket::Return { .. } }) if session == second)
        );
        incoming_input(&core, &peer, Some(second), FlowPacket::Stop);
        assert!(!crate::input::active_with(&core, &peer.id));
        assert_eq!(
            core.input
                .lock()
                .unwrap()
                .last_return
                .as_ref()
                .unwrap()
                .peer,
            peer.id
        );
    }
    #[tokio::test]
    async fn abort_revocation_and_timeout_remove_partial_transfers() {
        let (_directory, core, peer) = receiving_fixture();
        let mut files = HashMap::new();
        let id = Uuid::new_v4().to_string();
        let reply = incoming(
            &core,
            &peer,
            Wire::FileStart {
                share: None,
                clipboard: None,
                request: id.clone(),
                name: "partial.bin".into(),
                bytes: 10,
            },
            &mut files,
        )
        .await;
        assert!(matches!(reply, Some(Wire::Ack { error: None, .. })));
        let path = staged_path(&files[&id]);
        assert!(path.exists());
        incoming(
            &core,
            &peer,
            Wire::FileAbort {
                request: id.clone(),
            },
            &mut files,
        )
        .await;
        assert!(files.is_empty());
        assert!(!path.exists());
        assert_eq!(core.transfers.lock().unwrap()[0].status, "failed");

        let id = Uuid::new_v4().to_string();
        incoming(
            &core,
            &peer,
            Wire::FileStart {
                share: None,
                clipboard: None,
                request: id.clone(),
                name: "revoked.bin".into(),
                bytes: 0,
            },
            &mut files,
        )
        .await;
        let path = staged_path(&files[&id]);
        core.data.lock().unwrap().settings.file_sharing_enabled = false;
        let reply = incoming(
            &core,
            &peer,
            Wire::FileEnd {
                request: id.clone(),
            },
            &mut files,
        )
        .await;
        assert!(matches!(reply, Some(Wire::Ack { error: Some(_), .. })));
        assert!(files.is_empty());
        assert!(!path.exists());

        core.data.lock().unwrap().settings.file_sharing_enabled = true;
        let id = Uuid::new_v4().to_string();
        incoming(
            &core,
            &peer,
            Wire::FileStart {
                share: None,
                clipboard: None,
                request: id.clone(),
                name: "stale.bin".into(),
                bytes: 10,
            },
            &mut files,
        )
        .await;
        let path = staged_path(&files[&id]);
        expire_incoming(&core, &mut files, Instant::now() + TRANSFER_IDLE_TIMEOUT);
        assert!(files.is_empty());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn cancelled_sender_notifies_receiver_without_blocking() {
        let (_directory, core, _peer) = receiving_fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let (cancel, _) = watch::channel(false);
        let id = Uuid::new_v4().to_string();
        let session = Arc::new(Session::new(tx, cancel, Uuid::new_v4()));
        let guard = OutgoingTransferGuard {
            core,
            session,
            id: id.clone(),
            complete: false,
        };
        drop(guard);
        assert!(
            matches!(rx.recv().await.unwrap().message, Wire::FileAbort { request } if request == id)
        );
    }
    #[tokio::test]
    async fn consent_requests_prompt_once_and_never_grant_by_themselves() {
        let (_directory, core, peer) = receiving_fixture();
        let mut files = HashMap::new();
        let ask = |request: &str| Wire::InputConsent {
            request: request.into(),
            flow: true,
        };
        assert!(incoming(&core, &peer, ask("1"), &mut files).await.is_none());
        let pending = core.consent.lock().unwrap().pending(Instant::now());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].peer_name, "Test peer");
        assert!(pending[0].flow);
        assert!(crate::input::enabled(&core, &peer.id).is_err());
        assert!(!core.data.lock().unwrap().settings.input_enabled);
        let reply = incoming(&core, &peer, ask("2"), &mut files).await;
        assert!(
            matches!(reply, Some(Wire::Ack { request, error: Some(e) }) if request == "2" && e == crate::consent::BUSY)
        );
        {
            let mut data = core.data.lock().unwrap();
            data.settings.input_enabled = true;
            data.peers[0].peer.permissions.input = true;
        }
        let reply = incoming(&core, &peer, ask("3"), &mut files).await;
        assert!(matches!(reply, Some(Wire::Ack { request, error: None }) if request == "3"));
    }
    #[test]
    fn consent_message_round_trips_and_defaults_flow() {
        let wire: Wire = serde_json::from_str(r#"{"kind":"input_consent","request":"r"}"#).unwrap();
        assert!(matches!(wire, Wire::InputConsent { ref request, flow: false } if request == "r"));
        let text = serde_json::to_string(&Wire::InputConsent {
            request: "r".into(),
            flow: true,
        })
        .unwrap();
        assert_eq!(
            text,
            r#"{"kind":"input_consent","request":"r","flow":true}"#
        );
    }
    #[tokio::test]
    async fn consent_is_never_sent_to_older_peers() {
        let (_directory, core, peer) = receiving_fixture();
        let (tx, mut rx) = mpsc::channel(1);
        let (cancel, _) = watch::channel(false);
        let session = Session {
            protocol: crate::link::PROBING,
            ..Session::new(tx, cancel, Uuid::new_v4())
        };
        core.sessions
            .lock()
            .unwrap()
            .insert(peer.id.clone(), Arc::new(session));
        let result = request_input_consent(core.clone(), &peer.id, true).await;
        assert_eq!(result, Err(crate::consent::OUTDATED.to_string()));
        assert!(
            rx.try_recv().is_err(),
            "nothing was queued for the old peer"
        );
    }
    #[tokio::test]
    async fn requester_waits_for_the_answer_and_allows_one_request_per_peer() {
        let (_directory, core, peer) = receiving_fixture();
        let (tx, mut rx) = mpsc::channel(4);
        let (cancel, _) = watch::channel(false);
        core.sessions.lock().unwrap().insert(
            peer.id.clone(),
            Arc::new(Session::new(tx, cancel, Uuid::new_v4())),
        );
        let waiting = tokio::spawn({
            let (core, id) = (core.clone(), peer.id.clone());
            async move { request_input_consent(core, &id, false).await }
        });
        let sent = rx.recv().await.unwrap();
        assert!(matches!(
            sent.message,
            Wire::InputConsent { flow: false, .. }
        ));
        assert_eq!(
            request_input_consent(core.clone(), &peer.id, false).await,
            Err(crate::consent::BUSY.to_string())
        );
        sent.result
            .unwrap()
            .send(Err(crate::consent::DECLINED.into()))
            .unwrap();
        assert_eq!(
            waiting.await.unwrap(),
            Err(crate::consent::DECLINED.to_string())
        );
        assert!(core
            .consent
            .lock()
            .unwrap()
            .begin_outgoing(&peer.id, Instant::now())
            .is_ok());
    }
    #[test]
    fn path_and_address_boundary() {
        for path in [
            "../secret",
            "..\\secret",
            "file:stream",
            "foo.",
            "a/b",
            "",
            "..",
        ] {
            assert!(safe_file_name(path).is_err());
        }
        assert_eq!(safe_file_name("example.txt").unwrap(), "example.txt");
        assert!(allowed_address("8.8.8.8:48372").is_err());
        assert!(allowed_address("192.168.1.5:48372").is_ok());
    }
    #[tokio::test]
    async fn rejects_oversized_frames_before_allocation() {
        let (mut sender, mut receiver) = tokio::io::duplex(16);
        sender.write_u32(1_000_000).await.unwrap();
        assert!(read_frame(&mut receiver).await.is_err());
    }
    #[test]
    fn noise_requires_matching_pairing_key_and_rejects_tampering() {
        let key = [42u8; 32];
        let builder = || snow::Builder::new(NOISE_PAIR.parse().unwrap());
        let a = builder().generate_keypair().unwrap();
        let b = builder().generate_keypair().unwrap();
        let mut initiator = builder()
            .local_private_key(&a.private)
            .unwrap()
            .psk(3, &key)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = builder()
            .local_private_key(&b.private)
            .unwrap()
            .psk(3, &key)
            .unwrap()
            .build_responder()
            .unwrap();
        let mut out = [0u8; 1024];
        let mut plain = [0u8; 1024];
        let n = initiator.write_message(&[], &mut out).unwrap();
        responder.read_message(&out[..n], &mut plain).unwrap();
        let n = responder.write_message(&[], &mut out).unwrap();
        initiator.read_message(&out[..n], &mut plain).unwrap();
        let n = initiator.write_message(&[], &mut out).unwrap();
        responder.read_message(&out[..n], &mut plain).unwrap();
        let mut a = initiator.into_transport_mode().unwrap();
        let mut b = responder.into_transport_mode().unwrap();
        let n = a.write_message(b"test", &mut out).unwrap();
        out[0] ^= 1;
        assert!(b.read_message(&out[..n], &mut plain).is_err());
    }

    #[tokio::test]
    async fn invitation_falls_back_after_connection_and_identity_failure() {
        let first_dir = tempfile::tempdir().unwrap();
        let wrong_dir = tempfile::tempdir().unwrap();
        let client_dir = tempfile::tempdir().unwrap();
        let correct_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wrong_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let correct_address = correct_listener.local_addr().unwrap();
        let wrong_address = wrong_listener.local_addr().unwrap();
        let closed_address = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let first = Core::for_test(first_dir.path().to_path_buf(), correct_address.port());
        let wrong = Core::for_test(wrong_dir.path().to_path_buf(), wrong_address.port());
        let client = Core::for_test(client_dir.path().to_path_buf(), 48372);
        first.listening.store(true, Ordering::Relaxed);
        wrong.listening.store(true, Ordering::Relaxed);
        let invite = create_invite_for_addresses(
            &first,
            vec![
                closed_address.to_string(),
                wrong_address.to_string(),
                correct_address.to_string(),
            ],
        )
        .unwrap();
        local_invite(&wrong, wrong_address.port());
        wrong.invite.lock().unwrap().as_mut().unwrap().key =
            first.invite.lock().unwrap().as_ref().unwrap().key;
        let correct_core = first.clone();
        let correct_task = tokio::spawn(async move {
            let (stream, address) = correct_listener.accept().await.unwrap();
            accept(correct_core, stream, address).await
        });
        let wrong_core = wrong.clone();
        let wrong_task = tokio::spawn(async move {
            let (stream, address) = wrong_listener.accept().await.unwrap();
            accept(wrong_core, stream, address).await
        });
        let peer = tokio::time::timeout(
            Duration::from_secs(3),
            connect_invitation(client.clone(), &invite.invitation),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            peer.fingerprint,
            fingerprint(&first.identity.as_ref().unwrap().public)
        );
        assert_eq!(peer.address, correct_address.to_string());
        assert!(correct_task.await.unwrap().is_ok());
        assert!(wrong_task.await.unwrap().is_err());
        assert!(wrong.data.lock().unwrap().peers.is_empty());
        assert!(!wrong.invite.lock().unwrap().as_ref().unwrap().reserved);
        assert!(first.invite.lock().unwrap().is_none());
        disconnect(&client, &peer.id).unwrap();
    }

    #[tokio::test]
    async fn two_instances_pair_transfer_and_reconnect() {
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();
        let mut attempt = None;
        for _ in 0..5 {
            let socket = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            drop(socket);
            let first = Core::for_test(first_dir.path().to_path_buf(), port);
            let task = tokio::spawn(listen(first.clone()));
            for _ in 0..300 {
                if first.listening.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if first.listening.load(Ordering::Relaxed) {
                attempt = Some((first, port, task));
                break;
            }
            task.abort();
        }
        let (first, port, listener_task) = attempt.expect("could not start the LAN listener");
        let second = Core::for_test(
            second_dir.path().to_path_buf(),
            if port == u16::MAX { port - 1 } else { port + 1 },
        );
        let invite = local_invite(&first, port);
        let connected = connect_invitation(second.clone(), &invite.invitation)
            .await
            .unwrap();
        let second_id = second.data.lock().unwrap().device_id.clone();
        for _ in 0..100 {
            if first.sessions.lock().unwrap().contains_key(&second_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(first.sessions.lock().unwrap().contains_key(&second_id));
        assert!(first.invite.lock().unwrap().is_none());
        assert!(connect_invitation(second.clone(), &invite.invitation)
            .await
            .is_err());
        for core in [&first, &second] {
            let data = core.data.lock().unwrap();
            let permissions = &data.peers[0].peer.permissions;
            assert!(!permissions.files && !permissions.clipboard && !permissions.input);
        }
        assert!(
            send_file(second.clone(), &connected.id, Path::new("unused"))
                .await
                .is_err()
        );
        first.data.lock().unwrap().peers[0].peer.permissions.files = true;
        second.data.lock().unwrap().peers[0].peer.permissions.files = true;
        let payload: Vec<u8> = (0..180_000).map(|i| (i % 251) as u8).collect();
        let chosen = second_dir.path().join("chosen.bin");
        std::fs::write(&chosen, &payload).unwrap();
        let transfer = send_file(second.clone(), &connected.id, &chosen)
            .await
            .unwrap();
        assert_eq!(transfer.status, "complete");
        let received_dir = first_dir.path().join("downloads").join("TrapLink");
        let received = std::fs::read_dir(received_dir)
            .unwrap()
            .filter_map(Result::ok)
            .find(|f| f.file_name().to_string_lossy().ends_with("chosen.bin"))
            .unwrap();
        assert_eq!(std::fs::read(received.path()).unwrap(), payload);
        use crate::clipboard::Content;
        for core in [&first, &second] {
            let mut data = core.data.lock().unwrap();
            data.settings.clipboard_enabled = true;
            data.peers[0].peer.permissions.clipboard = true;
        }
        first
            .clipboard
            .write(Content::Image {
                width: 300,
                height: 150,
                rgba: payload.clone(),
            })
            .await
            .unwrap();
        send_clipboard(first.clone(), &second_id).await.unwrap();
        assert!(
            matches!(second.clipboard.read(true, usize::MAX).await.unwrap(), Some(Content::Image { width: 300, height: 150, rgba }) if rgba == payload)
        );
        let empty = second_dir.path().join("empty.txt");
        std::fs::write(&empty, []).unwrap();
        second
            .clipboard
            .write(Content::Files(vec![empty, chosen]))
            .await
            .unwrap();
        first.data.lock().unwrap().peers[0].peer.permissions.files = false;
        assert!(send_clipboard(second.clone(), &connected.id).await.is_err());
        first.data.lock().unwrap().peers[0].peer.permissions.files = true;
        send_clipboard(second.clone(), &connected.id).await.unwrap();
        let Some(Content::Files(paths)) = first.clipboard.read(true, usize::MAX).await.unwrap()
        else {
            panic!("expected copied files");
        };
        assert_eq!(paths.len(), 2);
        assert!(paths[0].ends_with("empty.txt") && std::fs::read(&paths[0]).unwrap().is_empty());
        assert!(paths[1].ends_with("chosen.bin"));
        assert_eq!(std::fs::read(&paths[1]).unwrap(), payload);
        disconnect(&second, &connected.id).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let reconnected = connect(
            second.clone(),
            format!("127.0.0.1:{port}"),
            None,
            Some(connected.id.clone()),
        )
        .await
        .unwrap();
        assert_eq!(reconnected.id, connected.id);
        assert_eq!(reconnected.fingerprint, connected.fingerprint);
        disconnect(&second, &connected.id).unwrap();
        listener_task.abort();
    }
    #[tokio::test]
    async fn cancelling_pairing_releases_invite_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let core = Core::for_test(directory.path().to_path_buf(), port);
        core.listening.store(true, Ordering::Relaxed);
        local_invite(&core, port);
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (stream, address) = listener.accept().await.unwrap();
        client.write_u8(1).await.unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(30),
            accept(core.clone(), stream, address),
        )
        .await;
        assert!(result.is_err());
        assert!(!core.invite.lock().unwrap().as_ref().unwrap().reserved);
    }

    /// The far end of a real session: run_session drives `core`, and the test
    /// speaks the encrypted wire protocol as the peer.
    struct TestPeer {
        stream: TcpStream,
        noise: snow::TransportState,
    }
    impl TestPeer {
        async fn send(&mut self, wire: Wire) {
            write_wire(&mut self.stream, &mut self.noise, &wire)
                .await
                .unwrap();
        }
        /// The next message other than a heartbeat, or `None` once the
        /// session closed.
        async fn next(&mut self) -> Option<Wire> {
            loop {
                let frame =
                    tokio::time::timeout(Duration::from_secs(5), read_frame(&mut self.stream))
                        .await
                        .expect("the session stopped answering");
                let Ok(frame) = frame else {
                    return None;
                };
                match decrypt(&mut self.noise, &frame).unwrap() {
                    Wire::Probe { .. } | Wire::Ping => {}
                    wire => return Some(wire),
                }
            }
        }
        /// Proves the session handled everything sent before.
        async fn sync(&mut self) {
            self.send(Wire::Probe { id: 77 }).await;
            assert!(matches!(
                self.next().await,
                Some(Wire::ProbeReply { id: 77 })
            ));
        }
        /// Streams one transfer and returns the receiver's error, if any.
        async fn push(
            &mut self,
            clipboard: Option<ClipboardFormat>,
            name: &str,
            payload: &[u8],
        ) -> Option<String> {
            let request = Uuid::new_v4().to_string();
            self.send(Wire::FileStart {
                share: None,
                request: request.clone(),
                clipboard,
                name: name.into(),
                bytes: payload.len() as u64,
            })
            .await;
            match self.next().await {
                Some(Wire::Ack { error: None, .. }) => {}
                Some(Wire::Ack { error, .. }) => return error,
                _ => panic!("expected the transfer to be acknowledged"),
            }
            self.send(Wire::FileChunk {
                request: request.clone(),
                data: STANDARD.encode(payload),
            })
            .await;
            self.send(Wire::FileEnd { request }).await;
            match self.next().await {
                Some(Wire::Ack { error, .. }) => error,
                _ => panic!("expected the transfer result"),
            }
        }
        /// Accepts one shared text.
        async fn take_text(&mut self) -> String {
            let Some(Wire::Clipboard { request, text, .. }) = self.next().await else {
                panic!("expected the clipboard text");
            };
            self.send(Wire::Ack {
                request,
                error: None,
            })
            .await;
            text
        }
        /// Accepts one transfer from the session and returns its format and bytes.
        async fn accept(&mut self) -> (Option<ClipboardFormat>, Vec<u8>) {
            let Some(Wire::FileStart {
                request, clipboard, ..
            }) = self.next().await
            else {
                panic!("expected a transfer");
            };
            self.send(Wire::Ack {
                request,
                error: None,
            })
            .await;
            let mut payload = Vec::new();
            loop {
                match self.next().await {
                    Some(Wire::FileChunk { data, .. }) => {
                        payload.extend(STANDARD.decode(data).unwrap());
                    }
                    Some(Wire::FileEnd { request }) => {
                        self.send(Wire::Ack {
                            request,
                            error: None,
                        })
                        .await;
                        return (clipboard, payload);
                    }
                    _ => panic!("unexpected message during the transfer"),
                }
            }
        }
    }

    fn noise_transport_pair() -> (snow::TransportState, snow::TransportState) {
        let builder = || snow::Builder::new(NOISE_PAIR.parse().unwrap());
        let (a, b) = (
            builder().generate_keypair().unwrap(),
            builder().generate_keypair().unwrap(),
        );
        let key = [7u8; 32];
        let mut initiator = builder()
            .local_private_key(&a.private)
            .unwrap()
            .psk(3, &key)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut responder = builder()
            .local_private_key(&b.private)
            .unwrap()
            .psk(3, &key)
            .unwrap()
            .build_responder()
            .unwrap();
        let (mut out, mut plain) = ([0u8; 1024], [0u8; 1024]);
        let n = initiator.write_message(&[], &mut out).unwrap();
        responder.read_message(&out[..n], &mut plain).unwrap();
        let n = responder.write_message(&[], &mut out).unwrap();
        initiator.read_message(&out[..n], &mut plain).unwrap();
        let n = initiator.write_message(&[], &mut out).unwrap();
        responder.read_message(&out[..n], &mut plain).unwrap();
        (
            initiator.into_transport_mode().unwrap(),
            responder.into_transport_mode().unwrap(),
        )
    }

    async fn connected_session(core: &Arc<Core>, peer: &Peer, protocol: u32) -> TestPeer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(address), listener.accept());
        let (local, remote) = noise_transport_pair();
        install_session(
            core.clone(),
            server.unwrap().0,
            local,
            peer.clone(),
            protocol,
            false,
        )
        .unwrap();
        TestPeer {
            stream: client.unwrap(),
            noise: remote,
        }
    }

    fn allow_clipboard(core: &Core) {
        let mut data = core.data.lock().unwrap();
        data.settings.clipboard_enabled = true;
        for trusted in &mut data.peers {
            trusted.peer.permissions.clipboard = true;
        }
    }

    fn clipboard_folders(core: &Core) -> Vec<PathBuf> {
        std::fs::read_dir(receive_folder(core).unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("Clipboard-"))
            })
            .collect()
    }

    fn transfer_status(core: &Core, id: &str) -> Option<String> {
        core.transfers
            .lock()
            .unwrap()
            .iter()
            .find(|transfer| transfer.id == id)
            .map(|transfer| transfer.status.clone())
    }

    #[tokio::test]
    async fn received_clipboard_is_not_echoed_back_and_copies_are_kept() {
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let files = || ClipboardFormat::Files(vec![("a.txt".into(), 3)]);
        assert_eq!(remote.push(Some(files()), "Clipboard", b"one").await, None);
        assert_eq!(clipboard_folders(&core).len(), 1);
        // Flow switches back. The peer already holds these files.
        assert!(matches!(
            send_clipboard_content(core.clone(), &peer.id, true).await,
            Ok(false)
        ));
        remote.sync().await;

        let image = ClipboardFormat::Image {
            width: 1,
            height: 1,
        };
        assert_eq!(remote.push(Some(image), "Clipboard", &[9; 4]).await, None);
        assert!(matches!(
            send_clipboard_content(core.clone(), &peer.id, true).await,
            Ok(false)
        ));

        let first = clipboard_folders(&core).remove(0).join("a.txt");
        assert_eq!(remote.push(Some(files()), "Clipboard", b"two").await, None);
        // The user may still use the earlier copy, so it stays.
        assert_eq!(clipboard_folders(&core).len(), 2);
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        let Some(crate::clipboard::Content::Files(paths)) =
            core.clipboard.read(true, usize::MAX).await.unwrap()
        else {
            panic!("the received files should be on the clipboard");
        };
        assert_ne!(paths[0], first);
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"two");
        assert!(matches!(
            send_clipboard_content(core.clone(), &peer.id, true).await,
            Ok(false)
        ));

        remote
            .send(Wire::Clipboard {
                request: "text".into(),
                text: "hello".into(),
                share: None,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        assert!(matches!(
            send_clipboard_content(core.clone(), &peer.id, true).await,
            Ok(false)
        ));
        remote.sync().await;
    }

    /// Counts the writes that reach the socket.
    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
    }
    impl AsyncWrite for CountingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn queued_messages_share_one_write_but_keep_their_own_frames() {
        let (mut local, mut remote) = noise_transport_pair();
        let mut batch = FrameBatch::default();
        let token = Uuid::new_v4();
        let releases = (0..8).map(|n| Wire::Flow {
            session: token,
            packet: FlowPacket::Input {
                caps_lock: None,
                event: InputEvent::Key {
                    key: format!("Key{}", (b'A' + n) as char),
                    down: false,
                },
            },
        });
        for message in releases.chain([Wire::ProbeReply { id: 9 }]) {
            batch.push(&mut local, &message).unwrap();
        }
        let mut socket = CountingWriter::default();
        batch.flush(&mut socket).await.unwrap();
        assert_eq!(socket.writes, 1);
        assert_eq!(batch.len(), 0);
        let mut reader = &socket.bytes[..];
        for n in 0..8u8 {
            let frame = read_frame(&mut reader).await.unwrap();
            assert!(matches!(
                decrypt(&mut remote, &frame).unwrap(),
                Wire::Flow { session, packet: FlowPacket::Input { event: InputEvent::Key { key, down: false }, .. } }
                    if session == token && key == format!("Key{}", (b'A' + n) as char)
            ));
        }
        let frame = read_frame(&mut reader).await.unwrap();
        assert!(matches!(
            decrypt(&mut remote, &frame).unwrap(),
            Wire::ProbeReply { id: 9 }
        ));
        assert!(reader.is_empty());
        // A message too large for one frame is refused and leaves nothing behind.
        let huge = Wire::Clipboard {
            request: "huge".into(),
            text: "x".repeat(MAX_FRAME),
            share: None,
        };
        assert!(batch.push(&mut local, &huge).is_err());
        assert_eq!(batch.len(), 0);
    }

    #[tokio::test]
    async fn a_burst_of_queued_messages_arrives_in_order() {
        let (_directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let link = session(&core, &peer.id).unwrap();
        let sender = tokio::spawn(async move {
            for id in 0..100 {
                let message = Wire::ProbeReply { id };
                link.tx
                    .send(Outgoing {
                        message,
                        result: None,
                    })
                    .await
                    .unwrap();
            }
        });
        for id in 0..100 {
            assert!(matches!(remote.next().await, Some(Wire::ProbeReply { id: got }) if got == id));
        }
        sender.await.unwrap();
        remote.sync().await;
    }

    #[tokio::test]
    async fn pictures_go_as_png_only_to_peers_that_read_it() {
        use crate::clipboard::Content;
        let (width, height) = (640, 360);
        let rgba = crate::clipboard::screenshot(width, height);
        for protocol in [crate::link::PNG_CLIPBOARD, crate::link::RICH_CLIPBOARD] {
            let (_directory, core, peer) = receiving_fixture();
            allow_clipboard(&core);
            let mut remote = connected_session(&core, &peer, protocol).await;
            core.clipboard
                .write(Content::Image {
                    width,
                    height,
                    rgba: rgba.clone(),
                })
                .await
                .unwrap();
            let (sender, id) = (core.clone(), peer.id.clone());
            let send = tokio::spawn(async move { send_clipboard_content(sender, &id, true).await });
            let (format, payload) = remote.accept().await;
            match format {
                Some(ClipboardFormat::Png {
                    width: w,
                    height: h,
                }) if protocol >= crate::link::PNG_CLIPBOARD => {
                    assert_eq!((w, h), (width, height));
                    assert!(payload.len() * 6 < rgba.len(), "{} bytes", payload.len());
                    assert_eq!(crate::clipboard::decode_png(&payload, w, h).unwrap(), rgba);
                }
                // A released 0.1.13 peer gets exactly today's raw format.
                Some(ClipboardFormat::Image {
                    width: w,
                    height: h,
                }) if protocol < crate::link::PNG_CLIPBOARD => {
                    assert_eq!((w, h), (width, height));
                    assert!(payload == rgba);
                }
                _ => panic!("unexpected picture format for protocol {protocol}"),
            }
            assert_eq!(send.await.unwrap(), Ok(true));
            // The peer holds this picture and the clipboard has not changed,
            // so the next switch does not even read it.
            let reads = core.clipboard.reads();
            assert_eq!(
                send_clipboard_content(core.clone(), &peer.id, true).await,
                Ok(false)
            );
            assert_eq!(core.clipboard.reads(), reads);
            remote.sync().await;
        }
        assert_eq!(
            serde_json::to_value(ClipboardFormat::Image {
                width: 2,
                height: 3
            })
            .unwrap(),
            serde_json::json!({ "Image": { "width": 2, "height": 3 } })
        );
    }

    #[tokio::test]
    async fn received_pngs_are_checked_and_need_only_clipboard_permission() {
        use crate::clipboard::Content;
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        core.data.lock().unwrap().peers[0].peer.permissions.files = false;
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let (width, height) = (64, 48);
        let rgba = crate::clipboard::screenshot(width, height);
        let png = crate::clipboard::encode_png(width, height, &rgba).unwrap();
        let picture = |width, height| Some(ClipboardFormat::Png { width, height });
        // The header must match the declared size, and the data must decode.
        assert!(remote
            .push(picture(100, 100), "Clipboard", &png)
            .await
            .is_some());
        assert!(remote
            .push(picture(width, height), "Clipboard", b"not a picture")
            .await
            .is_some());
        // A picture that would decode past 128 MiB is refused up front.
        assert!(remote
            .push(picture(1 << 16, 1 << 16), "Clipboard", &png)
            .await
            .is_some());
        assert!(core
            .clipboard
            .read(true, usize::MAX)
            .await
            .unwrap()
            .is_none());

        assert_eq!(
            remote.push(picture(width, height), "Clipboard", &png).await,
            None
        );
        assert!(matches!(
            core.clipboard.read(true, usize::MAX).await.unwrap(),
            Some(Content::Image { width: w, height: h, rgba: received })
                if (w, h) == (width, height) && received == rgba
        ));
        // Pictures stay in memory: nothing was written to the receive folder.
        let staged = std::fs::read_dir(receive_folder(&core).unwrap())
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(staged, 0);
        // Flow does not echo the copy, and skips reading the clipboard.
        let reads = core.clipboard.reads();
        assert_eq!(
            send_clipboard_content(core.clone(), &peer.id, true).await,
            Ok(false)
        );
        assert_eq!(core.clipboard.reads(), reads);
        remote.sync().await;
    }

    #[tokio::test]
    #[ignore]
    async fn unchanged_picture_benchmark() {
        use crate::clipboard::Content;
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let _remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let (width, height) = (1920, 1080);
        let rgba = crate::clipboard::screenshot(width, height);
        let hash = hash_bytes(&rgba);
        core.clipboard
            .write(Content::Image {
                width,
                height,
                rgba,
            })
            .await
            .unwrap();
        let digest = ClipboardDigest::Image {
            width,
            height,
            hash,
        };
        for sequence in [None, core.clipboard.sequence()] {
            core.clipboard_sync.record(
                &peer.id,
                vec![digest.clone()],
                true,
                Some((&digest, sequence)),
            );
            let reads = core.clipboard.reads();
            let start = Instant::now();
            for _ in 0..30 {
                assert!(!send_clipboard_content(core.clone(), &peer.id, true)
                    .await
                    .unwrap());
            }
            println!(
                "1080p identical image, counter={}: {:?} per switch, {} reads",
                sequence.is_some(),
                start.elapsed() / 30,
                core.clipboard.reads() - reads
            );
        }
    }

    #[tokio::test]
    async fn text_and_files_are_read_on_every_switch() {
        use crate::clipboard::Content;
        let (directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        core.clipboard
            .write(Content::Text("notes".into()))
            .await
            .unwrap();
        for _ in 0..2 {
            let (sender, id) = (core.clone(), peer.id.clone());
            let send = tokio::spawn(async move { send_clipboard_content(sender, &id, true).await });
            let Some(Wire::Clipboard { request, .. }) = remote.next().await else {
                panic!("expected the clipboard text");
            };
            remote
                .send(Wire::Ack {
                    request,
                    error: None,
                })
                .await;
            assert_eq!(send.await.unwrap(), Ok(true));
        }
        // A copied file edited in place is sent again, although the
        // clipboard itself did not change.
        let path = directory.path().join("draft.txt");
        std::fs::write(&path, b"one").unwrap();
        core.clipboard
            .write(Content::Files(vec![path.clone()]))
            .await
            .unwrap();
        for contents in [&b"one"[..], b"edited"] {
            std::fs::write(&path, contents).unwrap();
            let (sender, id) = (core.clone(), peer.id.clone());
            let send = tokio::spawn(async move { send_clipboard_content(sender, &id, true).await });
            let (format, payload) = remote.accept().await;
            assert!(matches!(format, Some(ClipboardFormat::Files(_))));
            assert_eq!(payload, contents);
            assert_eq!(send.await.unwrap(), Ok(true));
        }
        remote.sync().await;
    }

    #[tokio::test]
    async fn shared_text_is_written_off_the_session_loop() {
        use crate::clipboard::Content;
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let gate = test_hold::hold(&receive_folder(&core).unwrap());
        let text = |request: &str| Wire::Clipboard {
            request: request.into(),
            text: request.into(),
            share: None,
        };
        remote.send(text("first")).await;
        // Another app holds the clipboard, yet the session keeps answering.
        remote.sync().await;
        // One clipboard write at a time, so an older copy cannot land later.
        remote.send(text("second")).await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { request, error: Some(error) })
                if request == "second" && error == "Another clipboard transfer is finishing."
        ));
        // Flow does not share this computer's clipboard over the arriving copy,
        // and has nothing left to share once that copy is here.
        follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
        tokio::time::sleep(Duration::from_millis(120)).await;
        remote.sync().await;
        gate.add_permits(1);
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { request, error: None }) if request == "first"
        ));
        assert!(matches!(
            core.clipboard.read(true, usize::MAX).await.unwrap(),
            Some(Content::Text(text)) if text == "first"
        ));
        assert_eq!(
            send_clipboard_content(core.clone(), &peer.id, true).await,
            Ok(false)
        );

        // Permission is checked again just before the write.
        remote.send(text("third")).await;
        remote.sync().await;
        core.data.lock().unwrap().settings.clipboard_enabled = false;
        gate.add_permits(1);
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { request, error: Some(_) }) if request == "third"
        ));
        assert!(matches!(
            core.clipboard.read(true, usize::MAX).await.unwrap(),
            Some(Content::Text(text)) if text == "first"
        ));
        remote.sync().await;
    }

    #[tokio::test]
    async fn sent_text_is_shared_on_every_switch() {
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        // The peer may copy something else without this computer seeing it,
        // so a switch sends the same text again.
        for (text, only_if_changed) in [("first", false), ("first", true), ("second", true)] {
            core.clipboard
                .write(crate::clipboard::Content::Text(text.into()))
                .await
                .unwrap();
            let (sender, id) = (core.clone(), peer.id.clone());
            let send =
                tokio::spawn(
                    async move { send_clipboard_content(sender, &id, only_if_changed).await },
                );
            let Some(Wire::Clipboard {
                request,
                text: sent,
                ..
            }) = remote.next().await
            else {
                panic!("expected the clipboard text");
            };
            assert_eq!(sent, text);
            remote
                .send(Wire::Ack {
                    request,
                    error: None,
                })
                .await;
            assert!(matches!(send.await.unwrap(), Ok(true)));
        }
        remote.sync().await;
    }

    #[tokio::test]
    async fn switching_back_during_an_automatic_share_keeps_this_copy() {
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        core.clipboard
            .write(crate::clipboard::Content::Text("newer".into()))
            .await
            .unwrap();
        let link = session(&core, &peer.id).unwrap();
        // This computer's automatic share is still reading its clipboard when
        // the pointer bounces back and the peer shares its older copy.
        let share = AutomaticShare::begin(&link.clipboard).unwrap();
        remote
            .send(Wire::Clipboard {
                request: "older".into(),
                text: "older".into(),
                share: None,
            })
            .await;
        let Some(Wire::Ack { error, .. }) = remote.next().await else {
            panic!("expected an answer");
        };
        assert_eq!(error.as_deref(), Some(SHARING_OWN_CLIPBOARD));
        remote
            .send(Wire::FileStart {
                share: None,
                request: Uuid::new_v4().to_string(),
                clipboard: Some(ClipboardFormat::Image {
                    width: 1,
                    height: 1,
                }),
                name: "Clipboard".into(),
                bytes: 4,
            })
            .await;
        let Some(Wire::Ack { error, .. }) = remote.next().await else {
            panic!("expected an answer");
        };
        assert_eq!(error.as_deref(), Some(SHARING_OWN_CLIPBOARD));
        assert!(matches!(
            core.clipboard.read(true, MAX_CLIPBOARD).await,
            Ok(Some(crate::clipboard::Content::Text(text))) if text == "newer"
        ));

        drop(share);
        remote
            .send(Wire::Clipboard {
                request: "later".into(),
                text: "later".into(),
                share: None,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        remote.sync().await;
    }

    #[tokio::test]
    async fn flow_never_overwrites_a_newer_copy_that_is_still_arriving() {
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let request = Uuid::new_v4().to_string();
        remote
            .send(Wire::FileStart {
                share: None,
                request: request.clone(),
                clipboard: Some(ClipboardFormat::Files(vec![("big.bin".into(), 10)])),
                name: "Clipboard".into(),
                bytes: 10,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        core.clipboard
            .write(crate::clipboard::Content::Text("mine".into()))
            .await
            .unwrap();
        follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
        tokio::time::sleep(Duration::from_millis(120)).await;
        remote.sync().await;
        // The newer copy never made it, so this one is due after all.
        remote.send(Wire::FileAbort { request }).await;
        assert_eq!(remote.take_text().await, "mine");
        control_came_home(&core);
        remote.sync().await;
        let link = session(&core, &peer.id).unwrap();
        let share = AutomaticShare::begin(&link.clipboard).expect("nothing is arriving now");
        // One automatic share at a time, so two quick switches cannot race.
        assert!(AutomaticShare::begin(&link.clipboard).is_none());
        follow_clipboard(core.clone(), peer.id.clone(), Departure::Return);
        tokio::time::sleep(Duration::from_millis(120)).await;
        remote.sync().await;
        drop(share);
        assert_eq!(remote.take_text().await, "mine");
    }

    #[tokio::test]
    async fn older_peers_get_the_text_of_a_copy_that_also_has_a_picture() {
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::SCOPED_FLOW).await;
        core.clipboard.offer(vec![
            crate::clipboard::Content::Image {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            },
            crate::clipboard::Content::Text("A1".into()),
        ]);
        let (sender, id) = (core.clone(), peer.id.clone());
        let send = tokio::spawn(async move { send_clipboard(sender, &id).await });
        let Some(Wire::Clipboard { request, text, .. }) = remote.next().await else {
            panic!("expected the copied text");
        };
        assert_eq!(text, "A1");
        remote
            .send(Wire::Ack {
                request,
                error: None,
            })
            .await;
        assert_eq!(send.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn sender_stops_and_reports_a_refusal_from_the_receiver() {
        let (directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let path = directory.path().join("large.bin");
        let chunks = 256;
        std::fs::write(&path, vec![1u8; CHUNK * chunks]).unwrap();
        let (sender, id) = (core.clone(), peer.id.clone());
        let send = tokio::spawn(async move { send_file(sender, &id, &path).await });
        let Some(Wire::FileStart { request, .. }) = remote.next().await else {
            panic!("expected the transfer to start");
        };
        remote
            .send(Wire::Ack {
                request: request.clone(),
                error: None,
            })
            .await;
        assert!(matches!(remote.next().await, Some(Wire::FileChunk { .. })));
        remote
            .send(Wire::Ack {
                request: request.clone(),
                error: Some("The receiving disk is full.".into()),
            })
            .await;
        let mut received = 1;
        let aborted = loop {
            match remote.next().await {
                Some(Wire::FileChunk { .. }) => received += 1,
                Some(Wire::FileAbort { .. }) => break true,
                Some(Wire::FileEnd { request }) => {
                    let error = Some("Unknown transfer.".into());
                    remote.send(Wire::Ack { request, error }).await;
                    break false;
                }
                _ => panic!("unexpected message"),
            }
        };
        let result = send.await.unwrap();
        assert_eq!(result.err().as_deref(), Some("The receiving disk is full."));
        assert!(aborted, "the sender kept streaming all {received} chunks");
        assert!(received < chunks);
    }

    #[tokio::test]
    async fn a_refused_transfer_is_answered_once() {
        let (_directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let request = Uuid::new_v4().to_string();
        remote
            .send(Wire::FileStart {
                share: None,
                request: request.clone(),
                clipboard: None,
                name: "small.bin".into(),
                bytes: 4,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        for _ in 0..3 {
            remote
                .send(Wire::FileChunk {
                    request: request.clone(),
                    data: STANDARD.encode([0u8; 8]),
                })
                .await;
        }
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: Some(_), .. })
        ));
        // The later chunks of the refused transfer get no reply of their own.
        remote.sync().await;
    }

    #[tokio::test]
    async fn finishing_a_received_file_keeps_the_session_responsive() {
        let (_directory, core, peer) = receiving_fixture();
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let folder = receive_folder(&core).unwrap();
        let gate = test_hold::hold(&folder);
        let request = Uuid::new_v4().to_string();
        remote
            .send(Wire::FileStart {
                share: None,
                request: request.clone(),
                clipboard: None,
                name: "report.txt".into(),
                bytes: 3,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        remote
            .send(Wire::FileChunk {
                request: request.clone(),
                data: STANDARD.encode(b"abc"),
            })
            .await;
        remote
            .send(Wire::FileEnd {
                request: request.clone(),
            })
            .await;
        // The file is still being synced to disk, yet probes are answered.
        remote.sync().await;
        assert_eq!(
            transfer_status(&core, &request).as_deref(),
            Some("receiving")
        );
        gate.add_permits(1);
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        assert_eq!(
            transfer_status(&core, &request).as_deref(),
            Some("complete")
        );
        let saved: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(saved.len(), 1, "only the finished file remains");
        assert!(saved[0].to_string_lossy().ends_with("-report.txt"));
        assert_eq!(std::fs::read(&saved[0]).unwrap(), b"abc");
    }

    #[tokio::test]
    async fn a_clipboard_copy_finishing_during_disconnect_still_completes() {
        let (_directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let gate = test_hold::hold(&receive_folder(&core).unwrap());
        let request = Uuid::new_v4().to_string();
        remote
            .send(Wire::FileStart {
                share: None,
                request: request.clone(),
                clipboard: Some(ClipboardFormat::Files(vec![("a.txt".into(), 3)])),
                name: "Clipboard".into(),
                bytes: 3,
            })
            .await;
        assert!(matches!(
            remote.next().await,
            Some(Wire::Ack { error: None, .. })
        ));
        remote
            .send(Wire::FileChunk {
                request: request.clone(),
                data: STANDARD.encode(b"abc"),
            })
            .await;
        remote
            .send(Wire::FileEnd {
                request: request.clone(),
            })
            .await;
        remote.sync().await;
        drop(remote);
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while session(&core, &peer.id).is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(ended.is_ok(), "the session should end with its socket");
        gate.add_permits(1);
        let finished = tokio::time::timeout(Duration::from_secs(5), async {
            while transfer_status(&core, &request).as_deref() == Some("receiving") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(finished.is_ok(), "the transfer was left receiving");
        assert_eq!(
            transfer_status(&core, &request).as_deref(),
            Some("complete")
        );
        assert!(matches!(
            core.clipboard.read(true, usize::MAX).await.unwrap(),
            Some(crate::clipboard::Content::Files(_))
        ));
    }

    #[test]
    fn finalizing_without_hard_links_moves_the_file_and_never_overwrites() {
        let directory = tempfile::tempdir().unwrap();
        let (temporary, destination) = (
            directory.path().join(".part"),
            directory.path().join("file.txt"),
        );
        let unsupported = |_: &Path, _: &Path| -> std::io::Result<()> {
            Err(std::io::ErrorKind::Unsupported.into())
        };
        std::fs::write(&temporary, b"payload").unwrap();
        finalize_with(unsupported, &temporary, &destination).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"payload");
        assert!(!temporary.exists());

        std::fs::write(&temporary, b"newer").unwrap();
        assert!(finalize_with(unsupported, &temporary, &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"payload");
        let linked = directory.path().join("linked.txt");
        finalize_with(|from, to| std::fs::hard_link(from, to), &temporary, &linked).unwrap();
        assert_eq!(std::fs::read(&linked).unwrap(), b"newer");
        assert!(!temporary.exists());
    }

    #[test]
    fn startup_sweep_removes_only_old_traplink_leftovers() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let part = root.join(format!(".{}.part", Uuid::new_v4()));
        let keep = [
            root.join("notes.part"),
            root.join(format!(".{}.part.txt", Uuid::new_v4())),
            root.join("Clipboard-abc123.txt"),
            root.join("photo.jpg"),
        ];
        for file in std::iter::once(&part).chain(&keep) {
            std::fs::write(file, b"x").unwrap();
        }
        // Received copies may be kept, opened or linked to by the user.
        let folders = [
            root.join("Clipboard-abc123"),
            root.join("Clipboard-backup"),
            root.join("Clipboard-projects"),
        ];
        for folder in &folders {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("file.txt"), b"x").unwrap();
        }
        let day = Duration::from_secs(24 * 60 * 60);
        // Leftovers of the current run are fresh and stay.
        sweep_receive_folder(root, day, SystemTime::now());
        assert!(part.exists());
        sweep_receive_folder(root, day, SystemTime::now() + day + day);
        assert!(!part.exists());
        assert!(folders
            .iter()
            .all(|folder| folder.join("file.txt").exists()));
        assert!(keep.iter().all(|file| file.exists()));
    }

    #[test]
    fn a_png_cannot_be_much_larger_than_the_picture_it_declares() {
        let png = |width, height, bytes| ClipboardFormat::Png { width, height }.validate(bytes);
        assert!(
            png(1, 1, 100 << 20).is_err(),
            "1x1 picture declaring 100 MiB"
        );
        assert!(png(1, 1, 64).is_ok());
        // Noise that did not compress, even at 16 bits per channel, still fits.
        let (width, height) = (3840, 2160);
        let raw = (width * height * 4) as u64;
        assert!(png(width, height, raw * 2 + 2 * height as u64 + 4096).is_ok());
        assert!(png(width, height, raw * 3).is_err());
        let rgba = crate::clipboard::screenshot(640, 480);
        let encoded = crate::clipboard::encode_png(640, 480, &rgba).unwrap();
        assert!(png(640, 480, encoded.len() as u64).is_ok());
    }

    #[tokio::test]
    async fn copied_files_with_the_same_name_are_refused_before_streaming() {
        let both = |second: &str| {
            ClipboardFormat::Files(vec![("a.txt".into(), 1), (second.into(), 1)]).validate(2)
        };
        assert!(both("A.TXT").is_err());
        assert!(both("b.txt").is_ok());

        let (directory, core, peer) = receiving_fixture();
        allow_clipboard(&core);
        let mut remote = connected_session(&core, &peer, crate::link::PROTOCOL).await;
        let format = ClipboardFormat::Files(vec![("a.txt".into(), 1), ("A.txt".into(), 1)]);
        assert!(remote
            .push(Some(format), "Clipboard", b"xy")
            .await
            .is_some());
        let folder = receive_folder(&core).unwrap();
        let partial = std::fs::read_dir(&folder)
            .map(|entries| entries.flatten().count())
            .unwrap_or(0);
        assert_eq!(partial, 0, "nothing was staged");

        let (first, second) = (directory.path().join("one"), directory.path().join("two"));
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(first.join("a.txt"), b"x").unwrap();
        std::fs::write(second.join("A.txt"), b"y").unwrap();
        core.clipboard
            .offer(vec![crate::clipboard::Content::Files(vec![
                first.join("a.txt"),
                second.join("A.txt"),
            ])]);
        assert_eq!(
            send_clipboard(core.clone(), &peer.id).await,
            Err("Copied files must have different names.".into())
        );
        remote.sync().await;
    }
}

#[cfg(all(test, windows))]
#[path = "network/handoff_tests.rs"]
mod handoff_tests;
