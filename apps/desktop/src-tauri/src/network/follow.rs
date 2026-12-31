//! Keeps the clipboard with whoever has control.
//!
//! One Ctrl+C has to be enough however fast the pointer moves on. The app
//! that copies often fills the clipboard after control has already left, and
//! the clipboard or the other computer can be busy at that very moment. So
//! the computer that control left stays responsible for its copy: it offers
//! what the clipboard holds, tries again after a passing refusal, and offers
//! a copy that only shows up now.
//!
//! Copies then arrive in any order, so each one says when it was made. That is
//! not a time: clocks differ, and a slow app fills the clipboard long after
//! the shortcut. It is the stay of the pointer during which it was made.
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

/// One stay of a pointer at one computer. The computer the pointer belongs to
/// counts them, so later stays have higher numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stay {
    /// The pointer, by the run of TrapLink on the computer it belongs to.
    by: Uuid,
    stay: u64,
}
#[cfg(test)]
impl Stay {
    /// The `copy`th copy of a computer, made during this stay.
    pub(super) fn copy(self, copy: u64) -> Option<Share> {
        let copy = CopyId { during: self, copy };
        Some(Share { copy, found: false })
    }
    /// A stay of the pointer of another computer.
    pub(super) fn of_another(stay: u64) -> Self {
        Self::by(Uuid::new_v4(), stay)
    }
    pub(super) fn by(by: Uuid, stay: u64) -> Self {
        Self { by, stay }
    }
    pub(super) fn is_when(self, share: Share) -> bool {
        share.copy.during == self
    }
}
/// Tells copies apart and puts those made with the same pointer in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyId {
    #[serde(flatten)]
    during: Stay,
    /// Counts the copies of one computer, and a stay is at one computer only.
    copy: u64,
}
impl CopyId {
    fn moment(self) -> (u64, u64) {
        (self.during.stay, self.copy)
    }
}
/// What a computer says about a copy that it shares because control moved.
/// Send clipboard and older versions leave it out: those are taken as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    #[serde(flatten)]
    pub(super) copy: CopyId,
    /// The pointer neither made nor brought this copy, it was there before.
    #[serde(default)]
    pub(super) found: bool,
}
/// A copy from another computer that is not on this clipboard yet.
#[derive(Clone, Copy, Debug)]
pub(super) struct Arriving {
    pub share: Option<Share>,
    /// What this clipboard held when it set off.
    pub started: Option<CopyId>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Take,
    /// It is the copy that this clipboard holds.
    Same,
    /// This clipboard holds a newer one.
    Keep,
}

/// How control left this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Departure {
    /// This computer's pointer moved to the peer, on the visit with this token.
    Visit(Uuid),
    /// The peer's pointer went back home over the edge.
    Return,
    /// Someone chose Return control. That also follows a visit that never
    /// really started, so only what the pointer copied here goes.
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

/// The pointer of another computer, here now or until `left`.
#[derive(Clone)]
struct Guest {
    peer: String,
    token: Option<Uuid>,
    stay: Stay,
    left: Option<Instant>,
}

struct State {
    /// Moves on every change of control and ends the follower of the last one.
    epoch: u64,
    /// Names this computer's pointer in `Stay`.
    run: Uuid,
    /// Counts the moves of this computer's pointer, and when it last came home.
    moves: u64,
    home: u64,
    /// The peer this computer's pointer is on or on its way to, with the visit
    /// and its start.
    visiting: Option<(String, Uuid, Instant)>,
    guest: Option<Guest>,
    /// The copy that was here when a pointer last arrived.
    arrived: Option<CopyId>,
    /// The copy on this clipboard, with the change counter that belongs to it.
    holds: Option<(u64, CopyId)>,
    /// The copy whose files were edited last, and the one it became.
    edited: Option<(CopyId, CopyId)>,
    /// Counts the copies seen on this clipboard.
    copied: u64,
    /// Writes under way. The change counter moves before their copy is known.
    writing: usize,
    /// Moves with `holds` and with every write, so that nobody goes by a
    /// change counter read before.
    version: u64,
    /// The last copy made with each pointer that this computer has dealt with.
    seen: HashMap<Uuid, (u64, u64)>,
    /// The last copy each peer had or refused.
    shared: HashMap<String, CopyId>,
    /// What the computer control moved to got from this one since.
    delivered: Option<ClipboardDigest>,
    copies: HashMap<String, (CopyStatus, Instant)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            epoch: 0,
            run: Uuid::new_v4(),
            moves: 0,
            home: 0,
            visiting: None,
            guest: None,
            arrived: None,
            holds: None,
            edited: None,
            copied: 0,
            writing: 0,
            version: 0,
            seen: HashMap::new(),
            shared: HashMap::new(),
            delivered: None,
            copies: HashMap::new(),
        }
    }
}
/// More pointers than anyone has. Past that, the oldest knowledge can go.
const POINTERS: usize = 64;

impl State {
    fn see(&mut self, copy: CopyId) {
        if self.seen.len() >= POINTERS && !self.seen.contains_key(&copy.during.by) {
            self.seen.clear();
        }
        let last = self.seen.entry(copy.during.by).or_default();
        *last = copy.moment().max(*last);
    }
    /// The copy that belongs to change counter `counter`. A counter that moved
    /// is a new copy, made during the stay that this computer had then.
    fn look(&mut self, counter: u64) -> CopyId {
        if let Some((_, copy)) = self.holds.filter(|(at, _)| *at == counter) {
            return copy;
        }
        // The user of a pointer that just left may still be waiting for an app.
        let guest = self
            .guest
            .as_ref()
            .filter(|guest| guest.left.is_none_or(|left| left.elapsed() < LATE_COPY));
        // Away from home, this is a late copy too, or one of a background app.
        let during = guest.map_or(
            Stay {
                by: self.run,
                stay: self.home,
            },
            |guest| guest.stay,
        );
        self.copied += 1;
        let copy = CopyId {
            during,
            copy: self.copied,
        };
        self.hold(counter, copy);
        copy
    }
    fn hold(&mut self, counter: u64, copy: CopyId) {
        self.version += 1;
        self.holds = Some((counter, copy));
        self.see(copy);
    }
    /// Whether the pointer that left for `peer` neither made nor brought `copy`.
    fn found(&self, peer: &str, departure: Departure, copy: CopyId) -> bool {
        let guest = self.guest.as_ref().filter(|guest| guest.peer == peer);
        !matches!(departure, Departure::Visit(_))
            && guest.is_none_or(|guest| guest.stay.by != copy.during.by)
    }
    fn come_home(&mut self) {
        self.visiting = None;
        self.moves += 1;
        self.home = self.moves;
    }
    fn judge(&self, peer: &str, here: CopyId, arriving: &Arriving) -> Verdict {
        let changed = arriving.started.is_some_and(|started| started != here);
        let Some(share) = arriving.share else {
            return Verdict::Take;
        };
        let keep = if share.copy == here {
            return Verdict::Same;
        } else if share.copy.during.by == here.during.by {
            here.moment() > share.copy.moment()
        } else if changed {
            // Copied here, with another pointer, after that one set off.
            true
        } else if share.found {
            // Newer than the copy here only if that computer had this one.
            self.shared.get(peer) != Some(&here)
        } else {
            // The pointer brings it. If it did so before, or if it was already
            // here when this one was copied, what is here now came later. Once
            // that pointer is gone, this computer's own may bring one from there.
            let guest = self.guest.as_ref().filter(|guest| guest.peer == peer);
            let brought_by =
                |guest: &Guest| guest.left.is_none() || share.copy.during.by != self.run;
            guest.is_some_and(|guest| guest.stay == here.during && brought_by(guest))
                || self
                    .seen
                    .get(&share.copy.during.by)
                    .is_some_and(|last| *last >= share.copy.moment())
        };
        if keep {
            Verdict::Keep
        } else {
            Verdict::Take
        }
    }
}

/// Where control went and what that means for this computer's clipboard.
#[derive(Default)]
pub struct ClipboardFollow(Mutex<State>, tokio::sync::Mutex<()>);
impl ClipboardFollow {
    /// Moves on to when nobody waits for a copy of the last guest any more.
    #[cfg(test)]
    pub(super) fn long_after_the_guest(&self) {
        let mut state = self.0.lock().unwrap();
        if let Some(left) = state.guest.as_mut().and_then(|guest| guest.left.as_mut()) {
            *left -= LATE_COPY;
        }
    }
    fn leave(&self, peer: &str, departure: Departure) -> Option<u64> {
        let mut state = self.0.lock().ok()?;
        state.epoch += 1;
        state.delivered = None;
        match departure {
            Departure::Visit(token) => {
                state.visiting = Some((peer.to_owned(), token, Instant::now()));
            }
            Departure::Return | Departure::Released => {
                state.visiting = None;
                if let Some(guest) = state.guest.as_mut().filter(|guest| guest.peer == peer) {
                    guest.left.get_or_insert_with(Instant::now);
                }
            }
        }
        Some(state.epoch)
    }
    /// The change counter moved because TrapLink read a copy that its app
    /// renders on demand.
    pub(super) fn rendered(&self, before: u64, after: u64) {
        if let Ok(mut state) = self.0.lock() {
            if let Some((_, copy)) = state.holds.filter(|(at, _)| *at == before) {
                state.hold(after, copy);
            }
        }
    }
    /// The copied files here are not what they were when they were last sent.
    /// That makes the one at `counter` another copy.
    pub(super) fn edited(&self, counter: u64) {
        if let Ok(mut state) = self.0.lock() {
            if let Some((_, old)) = state.holds.filter(|(at, _)| *at == counter) {
                state.holds = None;
                let new = state.look(counter);
                state.edited = Some((old, new));
            }
        }
    }
    /// What `copy` became if its files turned out to be edited.
    fn after_edit(&self, copy: CopyId) -> CopyId {
        let edited = self.0.lock().ok().and_then(|state| state.edited);
        edited.map_or(copy, |(old, new)| if old == copy { new } else { copy })
    }
    /// Remembers that `peer` had or refused `copy`.
    pub(super) fn dealt_with(&self, peer: &str, copy: CopyId) {
        if let Ok(mut state) = self.0.lock() {
            state.shared.insert(peer.to_owned(), copy);
        }
    }
    /// A copy that gave way here once does so again.
    pub(super) fn gave_way(&self, share: Option<Share>) {
        if let (Ok(mut state), Some(share)) = (self.0.lock(), share) {
            state.see(share.copy);
        }
    }
    /// Holds back the followers while a copy from another computer is written.
    /// The next write is judged by what this one leaves here, so it waits for
    /// its turn.
    pub(super) async fn write(&self) -> Writing<'_> {
        let turn = self.1.lock().await;
        if let Ok(mut state) = self.0.lock() {
            state.writing += 1;
            state.version += 1;
        }
        Writing {
            follow: self,
            _turn: turn,
        }
    }
    /// The copy that `peer` shared is on this clipboard at `counter`.
    pub(super) fn took(&self, peer: &str, share: Option<Share>, counter: Option<u64>) {
        let (Ok(mut state), Some(counter)) = (self.0.lock(), counter) else {
            return;
        };
        let copy = match share {
            Some(share) => {
                state.hold(counter, share.copy);
                share.copy
            }
            None => state.look(counter),
        };
        state.shared.insert(peer.to_owned(), copy);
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
                .is_some_and(|(to, token, _)| to == peer && departure == Departure::Visit(*token));
            if state.epoch == epoch || same_visit {
                state.delivered = Some(digest.clone());
            }
        }
    }
    fn delivered(&self) -> Option<ClipboardDigest> {
        self.0.lock().ok()?.delivered.clone()
    }
    fn found(&self, peer: &str, departure: Departure, copy: CopyId) -> bool {
        let state = self.0.lock();
        state.is_ok_and(|state| state.found(peer, departure, copy))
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
    /// Takes a `waiting` or `sending` that is over off the screen.
    fn forget(&self, peer: &str, stale: &str) {
        if let Ok(mut state) = self.0.lock() {
            if state
                .copies
                .get(peer)
                .is_some_and(|(status, _)| status.state == stale)
            {
                state.copies.remove(peer);
            }
        }
    }
    /// The last copy to or from each peer.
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
        spawn(core, id, departure, epoch, Instant::now());
    }
}
fn spawn(core: Arc<Core>, id: String, departure: Departure, epoch: u64, left: Instant) {
    tokio::spawn(async move {
        follow(&core, &id, departure, epoch, left).await;
        // Control moved on before the copy could go out. The next switch
        // offers it again, so there is nothing to wait for on screen.
        core.clipboard_follow.forget(&id, "waiting");
    });
}
/// Drops back to normal looks at the clipboard once a write is over.
pub(super) struct Writing<'a> {
    follow: &'a ClipboardFollow,
    _turn: tokio::sync::MutexGuard<'a, ()>,
}
impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.follow.0.lock() {
            state.writing -= 1;
        }
    }
}

/// Notices stays that ended by themselves, as with a lost connection.
fn settle_stays(core: &Core) {
    let Ok(state) = core.clipboard_follow.0.lock() else {
        return;
    };
    let (visiting, guest) = (state.visiting.clone(), state.guest.clone());
    drop(state);
    let Ok(input) = core.input.lock() else { return };
    let came_home = visiting
        .as_ref()
        .is_some_and(|(_, token, _)| input.flow.switch_id() != Some(*token));
    let guest = guest.filter(|guest| guest.left.is_none());
    let guest_left = guest
        .as_ref()
        .is_some_and(|guest| !input.hosts(&guest.peer, guest.token));
    let hosted_until = input.hosted_until.unwrap_or_else(Instant::now);
    drop(input);
    let Ok(mut state) = core.clipboard_follow.0.lock() else {
        return;
    };
    if came_home && state.visiting == visiting {
        state.come_home();
    }
    if let (true, Some(old), Some(now)) = (guest_left, guest, state.guest.as_mut()) {
        if now.token == old.token {
            now.left.get_or_insert(hosted_until);
        }
    }
}
/// The copy on this clipboard. `None` where the platform has no change counter
/// and while TrapLink itself is writing. A write looks at this state with the
/// clipboard locked, so nothing here may touch the clipboard the other way
/// round.
pub(super) fn copy_here(core: &Core) -> Option<CopyId> {
    settle_stays(core);
    look_here(core)
}
/// The same, as part of a stay that just ended.
fn look_here(core: &Core) -> Option<CopyId> {
    loop {
        let version = {
            let state = core.clipboard_follow.0.lock().ok()?;
            if state.writing > 0 {
                return None;
            }
            state.version
        };
        let counter = core.clipboard.sequence()?;
        let mut state = core.clipboard_follow.0.lock().ok()?;
        if state.version == version {
            return Some(state.look(counter));
        }
    }
}
/// Whether something else was copied here since `share` set off for `peer`. A
/// clipboard that was only emptied leaves nothing else to send. What others
/// copy here later does not replace what the pointer of `peer` did.
pub(super) fn replaced(core: &Core, peer: &str, share: Share) -> bool {
    let Some(here) = copy_here(core).filter(|here| *here != share.copy) else {
        return false;
    };
    let by_others = core.clipboard_follow.0.lock().is_ok_and(|state| {
        let guest = state.guest.as_ref().filter(|guest| guest.peer == peer);
        guest.is_some_and(|guest| {
            guest.stay.by == share.copy.during.by && guest.stay.by != here.during.by
        })
    });
    !by_others && !core.clipboard.is_empty()
}
/// Whether to take a copy from `peer` now.
pub(super) fn judge(core: &Core, peer: &str, arriving: &Arriving) -> Verdict {
    match (copy_here(core), core.clipboard_follow.0.lock()) {
        (Some(here), Ok(state)) => state.judge(peer, here, arriving),
        _ => Verdict::Take,
    }
}
/// The same for a write that is about to replace the copy at `counter`.
pub(super) fn judge_at(
    core: &Core,
    peer: &str,
    arriving: &Arriving,
    counter: Option<u64>,
) -> Verdict {
    settle_stays(core);
    match (counter, core.clipboard_follow.0.lock()) {
        (Some(counter), Ok(mut state)) => {
            let here = state.look(counter);
            state.judge(peer, here, arriving)
        }
        _ => Verdict::Take,
    }
}
/// Whether a copy from another computer comes before or after the one here for
/// certain: they were made with the same pointer.
pub(super) fn in_order(core: &Core, share: Option<Share>) -> bool {
    share.is_some_and(|share| {
        copy_here(core).is_some_and(|here| here.during.by == share.copy.during.by)
    })
}
/// What to say about the copy at `counter` when control went to `peer`. `None`
/// when that one is gone already.
pub(super) fn describe(
    core: &Core,
    peer: &str,
    departure: Departure,
    counter: u64,
) -> Option<Share> {
    let mut state = core.clipboard_follow.0.lock().ok()?;
    if state.writing > 0 || state.holds.is_some_and(|(at, _)| at > counter) {
        return None;
    }
    let copy = state.look(counter);
    let found = state.found(peer, departure, copy);
    Some(Share { copy, found })
}

/// Numbers the stay at `peer` that this computer's pointer sets off to, on the
/// visit with this token. It counts from now on, because `peer` may use the
/// number even if this computer never hears that the visit began.
pub(crate) fn set_off(core: &Core, peer: &str, token: Uuid) -> Option<Stay> {
    copy_here(core);
    let mut state = core.clipboard_follow.0.lock().ok()?;
    state.moves += 1;
    state.visiting = Some((peer.to_owned(), token, Instant::now()));
    Some(Stay {
        by: state.run,
        stay: state.moves,
    })
}
/// A stay ended without anything to share, as with a lost connection or a
/// visit that did not begin. What is copied from now on is not part of it.
pub(crate) fn stay_ended(core: &Core) {
    look_here(core);
    settle_stays(core);
}
/// This computer's pointer is home, or someone else's that was here is gone.
pub(crate) fn control_came_home(core: &Core) {
    // Whatever was copied until now belongs to the stay that ends.
    look_here(core);
    control_moved(core, State::come_home);
}
/// The pointer of `peer` arrived. Older versions do not number their stays.
pub(super) fn control_arrived(core: &Core, peer: &str, token: Option<Uuid>, stay: Option<Stay>) {
    copy_here(core);
    control_moved(core, |state| {
        state.visiting = None;
        state.arrived = state.holds.map(|(_, copy)| copy);
        state.guest = stay.map(|stay| Guest {
            peer: peer.to_owned(),
            token,
            stay,
            left: None,
        });
    });
}
fn control_moved(core: &Core, change: impl FnOnce(&mut State)) {
    if let Ok(mut state) = core.clipboard_follow.0.lock() {
        state.epoch += 1;
        change(&mut state);
    }
}

/// Records that a copy from `from` is on this clipboard now. When this
/// computer's pointer is on a third computer, the copy goes on to that one:
/// it was made before the pointer got there.
pub(super) fn received(core: &Arc<Core>, from: &str, content: &'static str) {
    let target = {
        let Ok(state) = core.clipboard_follow.0.lock() else {
            return;
        };
        state.visiting.clone().filter(|(peer, _, _)| peer != from)
    };
    core.clipboard_follow
        .note(from, "received", "delivered", Some(content), None);
    if let Some((peer, token, since)) = target {
        let departure = Departure::Visit(token);
        if departure.holds(core, &peer) && clipboard_permitted(core, &peer) {
            // The copy is as late as the visit is long for an older version.
            let left = if cannot_compare(core, &peer) {
                since
            } else {
                Instant::now()
            };
            if let Some(epoch) = core.clipboard_follow.pass_on() {
                spawn(core.clone(), peer, departure, epoch, left);
            }
        }
    }
}

/// Whether `peer` runs a version that takes every copy, even over a newer one.
fn cannot_compare(core: &Core, peer: &str) -> bool {
    session(core, peer).is_ok_and(|link| link.protocol < crate::link::CLIPBOARD_FOLLOWS)
}

/// Keeps why this computer turned down a copy from `from`, for the person who
/// just came back here and finds it missing. Refusals that pass, and copies
/// that are here already or gave way to a newer one, need no explanation.
pub(super) fn refused(core: &Core, from: &str, content: &'static str, error: &str) {
    if ![NEWER_COPY, ALREADY_THERE].contains(&error) && !passes(error) {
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

/// Refusals that pass on their own.
fn passes(error: &str) -> bool {
    [
        crate::clipboard::OCCUPIED,
        crate::clipboard::UNAVAILABLE,
        CHANGING,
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

/// One copy on its way out.
struct Offer {
    copy: Option<CopyId>,
    since: Instant,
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
    // The last copy that needs nothing more.
    let mut settled = None;
    if departure == Departure::Released {
        let counter = core.clipboard.sequence();
        let here = counter.and_then(|counter| describe(core, id, departure, counter));
        let arrived = core.clipboard_follow.0.lock().ok().and_then(|s| s.arrived);
        // A copy of this pointer from an earlier visit may still be due. With
        // an older version there is no telling.
        settled = here
            .filter(|here| here.found && Some(here.copy) == arrived)
            .map(|here| Some(here.copy));
    }
    let mut offer: Option<Offer> = None;
    // The delivery of one copy can outlast the time for late ones. The next
    // may have come in the meantime.
    let mut busy_until = left;
    // The copy that waits only for this computer's own earlier share.
    let mut queued = None;
    while core.clipboard_follow.is_current(epoch)
        && departure.holds(core, id)
        && clipboard_permitted(core, id)
    {
        let copy = copy_here(core);
        if copy.is_none() && core.clipboard.sequence().is_some() {
            // A copy from another computer is being written.
            tokio::time::sleep(WATCH_CLOSELY).await;
            continue;
        }
        let blunt = cannot_compare(core, id);
        let window = if blunt { FILLING } else { LATE_COPY };
        let late = left.elapsed() >= window;
        // The earlier share is written there anyway, and this one is newer.
        if blunt && late && queued != Some(copy) {
            return;
        }
        let caught_up = busy_until.elapsed() > WATCH_CLOSELY;
        offer = offer.filter(|offer| offer.copy == copy);
        let found = copy.is_some_and(|copy| core.clipboard_follow.found(id, departure, copy));
        if late && settled.is_some() && offer.is_none() && found {
            // Someone else copied this one, and it stays here.
            return;
        }
        if settled == Some(copy) || (late && caught_up && settled.is_some() && offer.is_none()) {
            // Without a counter there is no telling when to look again.
            if late || copy.is_none() {
                return;
            }
            let closely = left.elapsed() < FILLING;
            tokio::time::sleep(if closely { WATCH_CLOSELY } else { WATCH }).await;
            continue;
        }
        let offer = offer.get_or_insert_with(|| Offer {
            copy,
            since: Instant::now(),
            trouble: None,
            failures: 0,
        });
        // A copy that is still arriving here may be newer than this clipboard,
        // and an earlier share to the peer may still be under way. Both end
        // by themselves, so this waits for them instead of giving up. Another
        // computer that stalls does not hold this up for long.
        let link = session(core, id).ok();
        let patient = offer.since.elapsed() < PATIENCE;
        let waits = link.is_some() && arriving_first(core, id, copy, patient);
        let share = link
            .as_ref()
            .filter(|_| !waits)
            .and_then(|link| AutomaticShare::begin(&link.clipboard));
        queued = (link.is_some() && !waits && share.is_none()).then_some(copy);
        if link.is_some() && share.is_none() {
            if offer.since.elapsed() > FILLING {
                core.clipboard_follow
                    .note(id, "sent", "waiting", None, Some(ARRIVING.into()));
            }
            tokio::time::sleep(WATCH_CLOSELY).await;
            continue;
        }
        let delivered = core.clipboard_follow.delivered();
        let automatic = Automatic {
            departure,
            delivered: delivered.as_ref(),
        };
        let result = offer_clipboard(core.clone(), id, Some(automatic)).await;
        let copy = copy.map(|copy| core.clipboard_follow.after_edit(copy));
        offer.copy = copy;
        if let Ok(Some(digest)) = &result {
            core.clipboard_follow.deliver(epoch, id, departure, digest);
        }
        if result.is_err() {
            // The reason follows below, unless this ends with the visit.
            core.clipboard_follow.forget(id, "sending");
        }
        drop(share);
        busy_until = Instant::now();
        let error = match result {
            Ok(sent) => {
                settled = Some(copy);
                if let Some(digest) = sent {
                    reached(core, id, digest.content());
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
        let pause = WATCH_CLOSELY * (1 << offer.failures.min(3));
        if trouble.elapsed() < limit && !(blunt && left.elapsed() + pause >= window) {
            if error != NO_CONTENT && offer.failures > 0 {
                core.clipboard_follow
                    .note(id, "sent", "waiting", None, Some(error));
            }
            tokio::time::sleep(pause).await;
            offer.failures += 1;
            continue;
        }
        settled = Some(copy);
        if error == NEWER_COPY {
            core.clipboard_follow.note(id, "sent", "kept", None, None);
        } else if error != NO_CONTENT {
            let warning = clear_warning(core, id);
            core.warning(format!("{warning} {error}"));
            core.clipboard_follow
                .note(id, "sent", "failed", None, Some(error));
        }
    }
}

const ARRIVING: &str = "Another copy is still on its way to this computer.";

/// Drops the warning about the last copy for `id`. Returns how it starts.
fn clear_warning(core: &Core, id: &str) -> String {
    let start = format!("The last copy did not reach {}:", peer_name(core, id));
    core.clear_warnings(|warning| warning.starts_with(&start));
    start
}
/// Records that `id` has the last copy, sent by a switch or by hand. That
/// settles an earlier one that did not arrive.
pub(super) fn reached(core: &Core, id: &str, content: &'static str) {
    clear_warning(core, id);
    core.clipboard_follow
        .note(id, "sent", "delivered", Some(content), None);
}
/// The person turned off sharing with `id` on a switch. What was said about
/// the last copy to it is over too.
pub(crate) fn sharing_ended(core: &Core, id: &str) {
    clear_warning(core, id);
    if let Ok(mut state) = core.clipboard_follow.0.lock() {
        state
            .copies
            .retain(|peer, (status, _)| peer != id || status.direction != "sent");
    }
}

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

/// Whether a copy that is still on its way here goes before `copy`, which this
/// clipboard holds, to `target`. One that would give way to it does not.
fn arriving_first(core: &Core, target: &str, copy: Option<CopyId>, patient: bool) -> bool {
    let Ok(sessions) = core.sessions.lock() else {
        return false;
    };
    let arriving: Vec<(String, Arriving)> = sessions
        .iter()
        .filter_map(|(peer, link)| Some((peer.clone(), (*link.clipboard.incoming.lock().ok()?)?)))
        .collect();
    drop(sessions);
    let Ok(state) = core.clipboard_follow.0.lock() else {
        return false;
    };
    arriving.iter().any(|(peer, arriving)| {
        let from_target = peer == target;
        let Some(copy) = copy else {
            return from_target || patient;
        };
        match arriving.share {
            // It is taken as it is, but was sent before what is here now.
            None => from_target || (patient && arriving.started == Some(copy)),
            Some(_) => {
                (from_target || patient) && state.judge(peer, copy, arriving) == Verdict::Take
            }
        }
    })
}
