//! Keeps the clipboard with whoever has control.
//!
//! One Ctrl+C has to be enough however fast the pointer moves on. The app
//! that copies often fills the clipboard after control has already left, and
//! the clipboard or the other computer can be busy at that very moment. So
//! the computer that control left stays responsible for its copy: it offers
//! what the clipboard holds, tries again after a passing refusal, and offers
//! a copy that only shows up now.
use super::*;

/// How long after control leaves a changed clipboard still counts as the copy
/// the user made here just before. Large spreadsheet and picture copies take
/// seconds. Anything later comes from a program in the background, or from
/// someone else using this computer, and stays here.
const LATE_COPY: Duration = Duration::from_secs(10);
/// How long one copy is offered while something keeps getting in the way.
const PATIENCE: Duration = Duration::from_secs(30);
/// An app can empty the clipboard some time before it fills it, and on macOS
/// the change counter moves only for the first of the two.
const FILLING: Duration = Duration::from_secs(2);
/// The change counter costs one system call and does not open the clipboard.
const WATCH_CLOSELY: Duration = Duration::from_millis(50);
const WATCH: Duration = Duration::from_millis(250);

/// How control left this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Departure {
    /// This computer's pointer moved to the peer, on the visit with this token.
    Visit(Uuid),
    /// The peer's pointer went back home over the edge.
    Return,
    /// Someone chose Return control. That also follows a visit that never
    /// really started, so only what was copied here during the visit goes.
    Released,
}

/// What the person sees about the last copy between this computer and a peer.
/// It never holds content or file names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyStatus {
    /// `sent` by this computer or `received` here.
    pub direction: &'static str,
    /// `waiting`, `sending`, `delivered`, `kept` (the peer has a newer copy)
    /// or `failed`.
    pub state: &'static str,
    /// `text`, `picture` or `files`, once known.
    pub content: Option<&'static str>,
    /// Why the copy waits or did not arrive.
    pub reason: Option<String>,
    pub ago_ms: u64,
}

#[derive(Default)]
struct State {
    /// Moves on every change of control and ends the follower of the last one.
    epoch: u64,
    /// The peer this computer's pointer is on, with the visit.
    visiting: Option<(String, Uuid)>,
    /// The clipboard's change counter when control last arrived here, moved
    /// along with TrapLink's own writes. A different value now means that
    /// someone copied here since.
    arrived: Option<u64>,
    /// What the computer control moved to got from this one since.
    delivered: Option<ClipboardDigest>,
    copies: HashMap<String, (CopyStatus, Instant)>,
}

/// Where control went and what that means for this computer's clipboard.
#[derive(Default)]
pub struct ClipboardFollow(Mutex<State>);
impl ClipboardFollow {
    /// Control came to this computer: its earlier copies have been dealt with,
    /// and what is copied from here on is newer than what other computers have.
    pub(crate) fn arrived(&self, sequence: Option<u64>) {
        if let Ok(mut state) = self.0.lock() {
            state.epoch += 1;
            state.visiting = None;
            state.arrived = sequence;
        }
    }
    fn leave(&self, peer: &str, departure: Departure) -> Option<u64> {
        let mut state = self.0.lock().ok()?;
        state.epoch += 1;
        state.delivered = None;
        state.visiting = match departure {
            Departure::Visit(token) => Some((peer.to_owned(), token)),
            Departure::Return | Departure::Released => None,
        };
        Some(state.epoch)
    }
    /// Starts over for a copy that arrived here on its way to the computer
    /// being visited, and forgets nothing that one already got.
    pub(super) fn pass_on(&self) -> Option<u64> {
        let mut state = self.0.lock().ok()?;
        state.epoch += 1;
        Some(state.epoch)
    }
    /// Remembers what `peer` got, unless control has moved on since.
    fn deliver(&self, epoch: u64, peer: &str, departure: Departure, digest: &ClipboardDigest) {
        if let Ok(mut state) = self.0.lock() {
            let same_visit = state
                .visiting
                .as_ref()
                .is_some_and(|(to, token)| to == peer && departure == Departure::Visit(*token));
            if state.epoch == epoch || same_visit {
                state.delivered = Some(digest.clone());
            }
        }
    }
    fn delivered(&self) -> Option<ClipboardDigest> {
        self.0.lock().ok()?.delivered.clone()
    }
    fn is_current(&self, epoch: u64) -> bool {
        self.0.lock().is_ok_and(|state| state.epoch == epoch)
    }
    fn note(
        &self,
        peer: &str,
        direction: &'static str,
        state: &'static str,
        content: Option<&'static str>,
        reason: Option<String>,
    ) {
        if let Ok(mut follow) = self.0.lock() {
            let status = CopyStatus {
                direction,
                state,
                content,
                reason,
                ago_ms: 0,
            };
            follow
                .copies
                .insert(peer.to_owned(), (status, Instant::now()));
        }
    }
    /// A picture, files or long text is on its way to `peer`.
    pub(super) fn sending(&self, peer: &str, content: &'static str) {
        self.note(peer, "sent", "sending", Some(content), None);
    }
    /// Control moved on before the copy could go out. The next switch offers
    /// it again, so there is nothing to wait for on screen.
    fn forget_waiting(&self, peer: &str) {
        if let Ok(mut state) = self.0.lock() {
            if state
                .copies
                .get(peer)
                .is_some_and(|(status, _)| status.state == "waiting")
            {
                state.copies.remove(peer);
            }
        }
    }
    /// The last automatic copy to or from each peer.
    pub fn copies(&self) -> HashMap<String, CopyStatus> {
        let Ok(state) = self.0.lock() else {
            return HashMap::new();
        };
        state
            .copies
            .iter()
            .map(|(peer, (status, at))| {
                let mut status = status.clone();
                status.ago_ms = at.elapsed().as_millis() as u64;
                (peer.clone(), status)
            })
            .collect()
    }
}

/// Starts keeping `id`, the computer control just moved to, up to date with
/// this computer's copy.
pub(crate) fn follow_clipboard(core: Arc<Core>, id: String, departure: Departure) {
    if let Some(epoch) = core.clipboard_follow.leave(&id, departure) {
        spawn(core, id, departure, epoch);
    }
}
fn spawn(core: Arc<Core>, id: String, departure: Departure, epoch: u64) {
    tokio::spawn(async move {
        follow(&core, &id, departure, epoch, Instant::now()).await;
        core.clipboard_follow.forget_waiting(&id);
    });
}

/// Records that a copy from `from` is on this clipboard now. When this
/// computer's pointer is on a third computer, the copy goes on to that one:
/// it was made before the pointer got there.
pub(super) fn received(core: &Arc<Core>, from: &str, content: &'static str, sequence: Option<u64>) {
    let target = {
        let Ok(mut state) = core.clipboard_follow.0.lock() else {
            return;
        };
        if state.arrived.is_some() {
            state.arrived = sequence;
        }
        state.visiting.clone().filter(|(peer, _)| peer != from)
    };
    core.clipboard_follow
        .note(from, "received", "delivered", Some(content), None);
    if let Some((peer, token)) = target {
        let departure = Departure::Visit(token);
        if departure.holds(core, &peer) && clipboard_permitted(core, &peer) {
            if let Some(epoch) = core.clipboard_follow.pass_on() {
                spawn(core.clone(), peer, departure, epoch);
            }
        }
    }
}

/// Keeps why this computer turned down a copy from `from`, for the person who
/// just came back here and finds it missing. Refusals that pass, and copies
/// that gave way to a newer one, need no explanation.
pub(super) fn refused(core: &Core, from: &str, content: &'static str, error: &str) {
    if error != NEWER_COPY && !passes(error) {
        core.clipboard_follow.note(
            from,
            "received",
            "failed",
            Some(content),
            Some(error.into()),
        );
    }
}

impl Departure {
    /// Whether control is still where this departure took it.
    fn holds(self, core: &Core, id: &str) -> bool {
        match self {
            Self::Visit(token) => core
                .input
                .lock()
                .is_ok_and(|state| state.flow.shares_clipboard(id, token)),
            // The next visit to this computer moves the epoch.
            Self::Return | Self::Released => true,
        }
    }
}

/// The change counter when control last arrived here. `None` when nobody saw
/// it arrive: a lost connection or a setting ended this computer's own visit.
pub(super) fn arrival(core: &Core) -> Option<u64> {
    let (arrived, visiting) = {
        let state = core.clipboard_follow.0.lock().ok()?;
        (state.arrived, state.visiting.clone())
    };
    arrived
        .filter(|_| visiting.is_none_or(|(peer, token)| Departure::Visit(token).holds(core, &peer)))
}

/// Refusals that pass on their own.
fn passes(error: &str) -> bool {
    [
        crate::clipboard::OCCUPIED,
        crate::clipboard::UNAVAILABLE,
        SHARING_OWN_CLIPBOARD,
        FINISHING_CLIPBOARD,
        TOO_MANY_TRANSFERS,
        TOO_MANY_REQUESTS,
        // Flow reconnects by itself.
        DISCONNECTED,
        NOT_CONNECTED,
    ]
    .contains(&error)
}

/// One copy on its way out, told apart by the clipboard's change counter.
struct Offer {
    sequence: Option<u64>,
    /// When it first could not go out.
    trouble: Option<Instant>,
    failures: u32,
}

/// Offers this computer's copies to `id` until control moves again or `left`,
/// the moment it did, is too long ago for another late copy.
pub(super) async fn follow(
    core: &Arc<Core>,
    id: &str,
    departure: Departure,
    epoch: u64,
    left: Instant,
) {
    // The change counter of the last copy that needs nothing more.
    let mut settled = (departure == Departure::Released).then(|| arrival(core));
    let mut offer: Option<Offer> = None;
    while core.clipboard_follow.is_current(epoch)
        && departure.holds(core, id)
        && clipboard_permitted(core, id)
    {
        let sequence = core.clipboard.sequence();
        let late = left.elapsed() >= LATE_COPY;
        offer = offer.filter(|offer| offer.sequence == sequence);
        if settled == Some(sequence) || (late && settled.is_some() && offer.is_none()) {
            // Without a counter there is no telling when to look again.
            if late || sequence.is_none() {
                return;
            }
            let closely = left.elapsed() < FILLING;
            tokio::time::sleep(if closely { WATCH_CLOSELY } else { WATCH }).await;
            continue;
        }
        let offer = offer.get_or_insert_with(|| Offer {
            sequence,
            trouble: None,
            failures: 0,
        });
        // A copy that is still arriving here is newer than this clipboard,
        // and an earlier share to the peer may still be under way. Both end
        // by themselves, so this waits for them instead of giving up.
        let link = session(core, id).ok();
        let share = link.as_ref().and_then(|link| {
            (!clipboard_arriving(core)).then(|| AutomaticShare::begin(&link.clipboard))?
        });
        if link.is_some() && share.is_none() {
            tokio::time::sleep(WATCH_CLOSELY).await;
            continue;
        }
        let delivered = core.clipboard_follow.delivered();
        let automatic = Automatic {
            departure,
            delivered: delivered.as_ref(),
        };
        let result = offer_clipboard(core.clone(), id, Some(automatic)).await;
        if let Ok(Offered {
            sent: Some(digest), ..
        }) = &result
        {
            core.clipboard_follow.deliver(epoch, id, departure, digest);
        }
        drop(share);
        let error = match result {
            Ok(Offered { sent, sequence }) => {
                settled = Some(sequence);
                if let Some(digest) = sent {
                    core.clear_warnings(|warning| warning.starts_with(NOT_COPIED));
                    core.clipboard_follow.note(
                        id,
                        "sent",
                        "delivered",
                        Some(digest.content()),
                        None,
                    );
                }
                continue;
            }
            Err(error) => error,
        };
        let limit = if error == NO_CONTENT {
            FILLING
        } else if passes(&error) {
            PATIENCE
        } else {
            Duration::ZERO
        };
        let trouble = offer.trouble.get_or_insert_with(Instant::now);
        if trouble.elapsed() < limit {
            if error != NO_CONTENT && offer.failures > 0 {
                core.clipboard_follow
                    .note(id, "sent", "waiting", None, Some(error));
            }
            tokio::time::sleep(WATCH_CLOSELY * (1 << offer.failures.min(3))).await;
            offer.failures += 1;
            continue;
        }
        settled = Some(sequence);
        if error == NEWER_COPY {
            core.clipboard_follow.note(id, "sent", "kept", None, None);
        } else if error != NO_CONTENT {
            core.clear_warnings(|warning| warning.starts_with(NOT_COPIED));
            core.warning(format!("{NOT_COPIED} {}: {error}", peer_name(core, id)));
            core.clipboard_follow
                .note(id, "sent", "failed", None, Some(error));
        }
    }
}

const NOT_COPIED: &str = "The last copy did not reach";

fn peer_name(core: &Core, id: &str) -> String {
    core.data
        .lock()
        .ok()
        .and_then(|data| {
            data.peers
                .iter()
                .find(|p| p.peer.id == id)
                .map(|p| p.peer.name.clone())
        })
        .unwrap_or_else(|| "the other computer".into())
}

/// Whether any peer is still sending a copy to this computer.
fn clipboard_arriving(core: &Core) -> bool {
    core.sessions.lock().is_ok_and(|sessions| {
        sessions
            .values()
            .any(|link| link.clipboard.incoming.load(Ordering::SeqCst))
    })
}
