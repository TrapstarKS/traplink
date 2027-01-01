use crate::{
    link,
    model::{FlowEdge, FlowMode, InputEvent, SavedFlow},
    network::{FlowPacket, Session},
    screen::Layout,
    state::Core,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use uuid::Uuid;

mod pressed;
use pressed::{ButtonTracker, KeyTracker, Route, MODIFIER_IDS};

pub const MAX_DELAY_MS: u64 = 1000;
pub const REARM_PX: i32 = 24;
pub const RETURN_PUSH_PX: i32 = 6;
pub const EDGE_INSET_PX: i32 = 2;
pub const MAX_DELTA: i32 = 4096;
pub const UNSUPPORTED: &str = "Flow is not supported on this platform yet.";

pub fn supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "macos"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl Bounds {
    pub fn new(left: i32, top: i32, width: i32, height: i32) -> Option<Self> {
        (width > 0 && height > 0).then(|| Self {
            left,
            top,
            right: left + width - 1,
            bottom: top + height - 1,
        })
    }
    pub(crate) fn distance(&self, edge: FlowEdge, (x, y): (i32, i32)) -> i32 {
        match edge {
            FlowEdge::Left => x - self.left,
            FlowEdge::Right => self.right - x,
            FlowEdge::Top => y - self.top,
            FlowEdge::Bottom => self.bottom - y,
        }
    }
    pub fn entry(&self, edge: FlowEdge, (x, y): (i32, i32)) -> f64 {
        let (value, start, end) = match edge {
            FlowEdge::Left | FlowEdge::Right => (y, self.top, self.bottom),
            FlowEdge::Top | FlowEdge::Bottom => (x, self.left, self.right),
        };
        let span = (end - start).max(1);
        (f64::from(value - start) / f64::from(span)).clamp(0.0, 1.0)
    }
    pub fn point_on(&self, edge: FlowEdge, entry: f64, inset: i32) -> (i32, i32) {
        let entry = if entry.is_finite() {
            entry.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let along = |start: i32, end: i32| start + (entry * f64::from(end - start)).round() as i32;
        let point = match edge {
            FlowEdge::Left => (self.left + inset, along(self.top, self.bottom)),
            FlowEdge::Right => (self.right - inset, along(self.top, self.bottom)),
            FlowEdge::Top => (along(self.left, self.right), self.top + inset),
            FlowEdge::Bottom => (along(self.left, self.right), self.bottom - inset),
        };
        self.clamp(point)
    }
    pub fn clamp(&self, (x, y): (i32, i32)) -> (i32, i32) {
        (
            x.clamp(self.left, self.right),
            y.clamp(self.top, self.bottom),
        )
    }
    pub fn center(&self) -> (i32, i32) {
        (
            self.left + (self.right - self.left) / 2,
            self.top + (self.bottom - self.top) / 2,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlowConfig {
    pub edge: FlowEdge,
    pub mode: FlowMode,
    pub delay: Duration,
    pub block_while_button: bool,
    pub clipboard: bool,
}
impl FlowConfig {
    pub fn new(
        edge: FlowEdge,
        mode: FlowMode,
        delay_ms: u64,
        block_while_button: bool,
        clipboard: bool,
    ) -> Result<Self, String> {
        if delay_ms > MAX_DELAY_MS {
            return Err(format!(
                "The accidental-switch protection must be between 0 and {MAX_DELAY_MS} ms."
            ));
        }
        Ok(Self {
            edge,
            mode,
            delay: Duration::from_millis(delay_ms),
            block_while_button,
            clipboard,
        })
    }
}

#[derive(Clone, Debug)]
pub struct EdgeTracker {
    pub config: FlowConfig,
    since: Option<Instant>,
    pushes: u32,
    last: Option<(i32, i32)>,
    inside: Option<(i32, i32)>,
    armed: bool,
    crossing: Option<Crossing>,
}
#[derive(Clone, Copy, Debug)]
struct Crossing {
    at: Instant,
    entry: f64,
    display: Bounds,
}
impl Crossing {
    fn contains(&self, edge: FlowEdge, layout: &Layout, point: (i32, i32)) -> bool {
        let display = layout.monitor_for(point);
        if *display != self.display || display.distance(edge, point) >= REARM_PX {
            return false;
        }
        // The pointer can slide along an exposed edge into a seam without
        // its perpendicular distance changing. The seam is a local route.
        let boundary = match edge {
            FlowEdge::Left => (display.left, point.1),
            FlowEdge::Right => (display.right, point.1),
            FlowEdge::Top => (point.0, display.top),
            FlowEdge::Bottom => (point.0, display.bottom),
        };
        layout
            .outer_edge_overshoot_from(edge, boundary, point)
            .is_some()
    }
}
impl EdgeTracker {
    pub fn new(config: FlowConfig) -> Self {
        Self {
            config,
            since: None,
            pushes: 0,
            last: None,
            inside: None,
            armed: true,
            crossing: None,
        }
    }
    pub fn disarm_until_leave(&mut self) {
        self.crossing = None;
        self.armed = false;
        self.since = None;
        self.pushes = 0;
    }
    fn rearm_after_return(&mut self, point: (i32, i32)) {
        // A successful return places the cursor just inside this edge. The
        // next physical crossing is a new visit, even if it reverses at once.
        self.armed = true;
        self.crossing = None;
        self.last = Some(point);
        self.inside = Some(point);
        self.since = None;
        self.pushes = 0;
    }
    #[cfg(test)]
    pub fn update(
        &mut self,
        position: (i32, i32),
        bounds: Bounds,
        buttons_held: bool,
        ctrl_held: bool,
        now: Instant,
    ) -> Option<f64> {
        self.update_layout(
            position,
            None,
            &Layout::single(bounds),
            buttons_held,
            ctrl_held,
            now,
        )
    }
    pub fn update_layout(
        &mut self,
        position: (i32, i32),
        cursor: Option<(i32, i32)>,
        layout: &Layout,
        buttons_held: bool,
        ctrl_held: bool,
        now: Instant,
    ) -> Option<f64> {
        let edge = self.config.edge;
        let previous = self.last.replace(position);
        let from = if layout.clamp(position) == position {
            self.inside = Some(position);
            position
        } else if let Some(cursor) = cursor {
            let cursor = layout.clamp(cursor);
            self.inside = Some(cursor);
            cursor
        } else {
            self.inside.unwrap_or(position)
        };
        if !self.armed {
            let point = layout.clamp_from(position, from);
            if self
                .crossing
                .is_some_and(|hit| !hit.contains(edge, layout, point))
                || layout.distance_from_edge(edge, point) >= REARM_PX
            {
                self.armed = true;
                self.crossing = None;
            }
            return None;
        }
        let blocked = (self.config.block_while_button && buttons_held)
            || (self.config.mode == FlowMode::CtrlEdge && !ctrl_held);
        let overshoot = layout.outer_edge_overshoot_from(edge, position, from);
        let Some(overshoot) = overshoot.filter(|_| !blocked) else {
            self.since = None;
            self.pushes = 0;
            return None;
        };
        let along = |(x, y): (i32, i32)| match edge {
            FlowEdge::Left | FlowEdge::Right => y,
            FlowEdge::Top | FlowEdge::Bottom => x,
        };
        let cornered = edge.perpendicular().into_iter().any(|side| {
            layout
                .outer_edge_overshoot_from(side, position, from)
                .is_some()
        });
        let push = overshoot > 0
            || (!cornered
                && (self.since.is_none() || previous.is_none_or(|p| along(p) == along(position))));
        if !push && self.since.is_none() {
            return None;
        }
        let start = *self.since.get_or_insert(now);
        if push {
            self.pushes = self.pushes.saturating_add(1);
        }
        let delay = match self.config.mode {
            FlowMode::Edge => self.config.delay,
            FlowMode::CtrlEdge => Duration::ZERO,
        };
        let needed = if delay.is_zero() { 1 } else { 2 };
        if push && now.saturating_duration_since(start) >= delay && self.pushes >= needed {
            self.disarm_until_leave();
            let entry = layout.entry(edge, position);
            let point = layout.clamp_from(position, from);
            self.crossing = Some(Crossing {
                at: now,
                entry,
                display: *layout.monitor_for(point),
            });
            Some(entry)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReturnWatch {
    pub edge: FlowEdge,
    push: i32,
}
impl ReturnWatch {
    pub fn new(sender_edge: FlowEdge) -> Self {
        Self {
            edge: sender_edge.opposite(),
            push: 0,
        }
    }
    #[cfg(test)]
    pub fn step(
        &mut self,
        position: (i32, i32),
        dx: i32,
        dy: i32,
        bounds: Bounds,
    ) -> ((i32, i32), Option<f64>) {
        self.step_layout(position, dx, dy, &Layout::single(bounds), false)
    }
    pub fn step_layout(
        &mut self,
        position: (i32, i32),
        dx: i32,
        dy: i32,
        layout: &Layout,
        dragging: bool,
    ) -> ((i32, i32), Option<f64>) {
        let target = (position.0.saturating_add(dx), position.1.saturating_add(dy));
        let clamped = layout.clamp_from(target, position);
        // A drag cannot go on across computers. Leaving would drop the window
        // or end the selection the user is still making.
        if dragging {
            self.push = 0;
            return (clamped, None);
        }
        match layout.outer_edge_overshoot_from(self.edge, target, position) {
            Some(overshoot) if overshoot > 0 => {
                self.push = self.push.saturating_add(overshoot);
                if self.push >= RETURN_PUSH_PX {
                    self.push = 0;
                    return (clamped, Some(layout.entry(self.edge, clamped)));
                }
            }
            Some(_) => {}
            None => self.push = 0,
        }
        (clamped, None)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Switch {
    #[default]
    Local,
    Starting {
        peer: String,
        deadline: Instant,
    },
    Forwarding {
        peer: String,
    },
}
#[derive(Clone, Debug)]
pub enum SwitchEvent {
    Begin { peer: String, now: Instant },
    Started { peer: String, ok: bool },
    Returned { peer: String },
    Lost { peer: String },
    Emergency,
    HookLost,
    Tick { now: Instant },
}
pub const START_DEADLINE: Duration = Duration::from_millis(3500);
impl Switch {
    pub fn peer(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Starting { peer, .. } | Self::Forwarding { peer } => Some(peer),
        }
    }
    pub fn forwarding(&self) -> Option<&str> {
        match self {
            Self::Forwarding { peer } => Some(peer),
            _ => None,
        }
    }
    pub fn starting(&self) -> Option<&str> {
        match self {
            Self::Starting { peer, .. } => Some(peer),
            _ => None,
        }
    }
    pub fn apply(&mut self, event: SwitchEvent) -> bool {
        let next = match (&*self, event) {
            (Self::Local, SwitchEvent::Begin { peer, now }) => Self::Starting {
                peer,
                deadline: now + START_DEADLINE,
            },
            (Self::Starting { peer, .. }, SwitchEvent::Started { peer: p, ok }) if *peer == p => {
                if ok {
                    Self::Forwarding { peer: p }
                } else {
                    Self::Local
                }
            }
            (
                Self::Starting { peer, .. } | Self::Forwarding { peer },
                SwitchEvent::Lost { peer: p },
            ) if *peer == p => Self::Local,
            (Self::Forwarding { peer }, SwitchEvent::Returned { peer: p }) if *peer == p => {
                Self::Local
            }
            (Self::Starting { .. } | Self::Forwarding { .. }, SwitchEvent::Emergency)
            | (Self::Starting { .. } | Self::Forwarding { .. }, SwitchEvent::HookLost) => {
                Self::Local
            }
            (Self::Starting { deadline, .. }, SwitchEvent::Tick { now }) if now >= *deadline => {
                Self::Local
            }
            _ => return false,
        };
        *self = next;
        true
    }
}

/// Detects low-level hooks that Windows removed without telling us. Each
/// timer tick reports whether input the hooks should have seen reached the
/// system (the cursor moved, or with only the keyboard hook installed, a key
/// changed state) and how many events the hooks saw. Two such ticks in a row
/// with no hook events mean the hooks are gone.
#[derive(Clone, Debug, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct HookHealth {
    suspicious: u8,
    last_reinstall: Option<Instant>,
}
#[cfg_attr(not(windows), allow(dead_code))]
pub const REINSTALL_COOLDOWN: Duration = Duration::from_secs(5);
#[cfg_attr(not(windows), allow(dead_code))]
impl HookHealth {
    pub fn observe(&mut self, input_seen: bool, events: u32, now: Instant) -> bool {
        if !input_seen || events > 0 {
            self.suspicious = 0;
            return false;
        }
        self.suspicious = self.suspicious.saturating_add(1);
        let cooled = self
            .last_reinstall
            .is_none_or(|at| now.saturating_duration_since(at) >= REINSTALL_COOLDOWN);
        if self.suspicious >= 2 && cooled {
            self.suspicious = 0;
            self.last_reinstall = Some(now);
            return true;
        }
        false
    }
}

pub fn validate_entry(entry: f64) -> Result<(), String> {
    if entry.is_finite() && (0.0..=1.0).contains(&entry) {
        Ok(())
    } else {
        Err("Invalid edge position.".into())
    }
}

pub fn scan_code(scan: u32, extended: bool) -> Option<&'static str> {
    crate::keymap::code_for_scan(scan, extended)
}
pub fn key_id(scan: u32, extended: bool) -> u32 {
    scan | (u32::from(extended) << 8)
}
/// Scan code of a Windows low-level keyboard event. Codes above 0xFF are
/// synthetic, such as the fake left Ctrl (0x21D) that Windows sends with
/// AltGr. They stay at 0x200 and above, so they never become a real key id
/// and are never sent, but they are still tracked like any other key.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn ll_scan(scan_code: u32) -> u32 {
    if scan_code > 0xFF {
        0x200 | (scan_code & 0xFF)
    } else {
        scan_code
    }
}
/// Scan code and extended flag of a Windows low-level keyboard event as the
/// key tables know them. Windows reports right Shift as an extended key, and
/// Print Screen with Alt held under a scan code of its own.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn ll_key(scan_code: u32, extended: bool) -> (u32, bool) {
    match (scan_code, extended) {
        (0x36, true) => (0x36, false),
        (0x54, false) => (0x37, true),
        _ => (ll_scan(scan_code), extended),
    }
}
/// Button index of a Windows X button event: XBUTTON1 (back) is 3 and
/// XBUTTON2 (forward) is 4, so each keeps its own pressed state.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn x_button_index(mouse_data: u32) -> u8 {
    const XBUTTON2: u16 = 0x0002;
    if (mouse_data >> 16) as u16 == XBUTTON2 {
        4
    } else {
        3
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RawEvent {
    Move {
        x: i32,
        y: i32,
        from: Option<(i32, i32)>,
    },
    Button {
        index: u8,
        down: bool,
    },
    Wheel {
        delta: i32,
        horizontal: bool,
    },
    Key {
        scan: u32,
        extended: bool,
        down: bool,
    },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Swallow,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Captured {
    EdgeHit {
        peer: String,
        entry: f64,
        generation: u64,
        at: Instant,
    },
    CaptureStarted,
    Event(InputEvent),
    Forwarded {
        session: Uuid,
        event: InputEvent,
        caps_lock: Option<bool>,
    },
    Move {
        dx: i32,
        dy: i32,
    },
    /// The hook queued motion in `MOVES` while the controller was idle.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    MovesPending,
    Emergency,
    Returned {
        peer: String,
        session: Uuid,
        entry: f64,
    },
    CaptureStale {
        session: Option<Uuid>,
    },
    /// Windows shows another desktop, such as the one after Ctrl+Alt+Del. Its
    /// mouse and keyboard are this computer's.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    DesktopSwitched {
        session: Option<Uuid>,
    },
    HookReinstalled {
        removed: bool,
        session: Option<Uuid>,
    },
    HookFailed {
        session: Option<Uuid>,
    },
    Link {
        peer: String,
        result: Result<(), String>,
    },
    Shutdown,
}

pub struct Arm {
    pub peer: String,
    pub tracker: EdgeTracker,
}

#[derive(Default)]
pub struct CaptureLogic {
    #[cfg(windows)]
    sent_caps_lock: bool,
    pub arms: Vec<Arm>,
    session: Option<Uuid>,
    generation: u64,
    anchor: (i32, i32),
    buttons: ButtonTracker,
    keys: KeyTracker,
    /// What the peer has to get before the event `handle` returned.
    chord: Vec<InputEvent>,
    wheel: (i32, i32),
    pub swap_command_control: bool,
}
impl CaptureLogic {
    fn pending_crossing(&self, peer: &str, at: Instant) -> Option<(&Arm, Crossing)> {
        let arm = self.arms.iter().find(|arm| arm.peer == peer)?;
        let hit = arm.tracker.crossing.filter(|hit| hit.at == at)?;
        Some((arm, hit))
    }
    fn still_at_crossing(
        &self,
        peer: &str,
        at: Instant,
        layout: &Layout,
        cursor: Option<(i32, i32)>,
    ) -> bool {
        self.pending_crossing(peer, at).is_some_and(|(arm, hit)| {
            cursor.is_none_or(|point| {
                hit.contains(arm.tracker.config.edge, layout, layout.clamp(point))
            })
        })
    }
    fn after_retreat(&mut self, peer: &str, at: Instant) -> Option<Captured> {
        if let Some(arm) = self
            .arms
            .iter_mut()
            .find(|arm| arm.peer == peer && arm.tracker.crossing.is_some_and(|hit| hit.at == at))
        {
            // The native cursor moved ahead of the last hook sample.
            arm.tracker.crossing = None;
            arm.tracker.armed = true;
        }
        // A second physical crossing occurred while the first request was
        // pending. Retry its own entry once the first receiver is released.
        let (arm, hit) = self
            .arms
            .iter()
            .filter_map(|arm| Some((arm, arm.tracker.crossing.filter(|hit| hit.at > at)?)))
            .max_by_key(|(_, hit)| hit.at)?;
        Some(Captured::EdgeHit {
            peer: arm.peer.clone(),
            entry: hit.entry,
            generation: self.generation,
            at: hit.at,
        })
    }
    fn ctrl(&self) -> bool {
        self.keys.held(0x1D) || self.keys.held(0x11D)
    }
    fn alt(&self) -> bool {
        self.keys.held(0x38) || self.keys.held(0x138)
    }
    /// Whether a local sample is close enough to an armed edge to switch.
    /// A sample off the layout always counts: it presses against an edge.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn near_edge(&self, layout: &Layout, point: (i32, i32)) -> bool {
        layout.clamp(point) != point
            || self
                .arms
                .iter()
                .any(|arm| layout.distance_from_edge(arm.tracker.config.edge, point) < REARM_PX)
    }
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn key_held(&self, scan: u32, extended: bool) -> bool {
        self.keys.held(key_id(scan, extended))
    }
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn adopt_local_keys(&mut self, ids: impl IntoIterator<Item = u32>) {
        for id in ids {
            self.keys.adopt_local(id);
        }
    }
    /// Whether the tracked modifiers decide this event, so they should first
    /// be checked against the system: Esc with Ctrl and Alt (the emergency
    /// stop), or a local move while Ctrl is held and a Ctrl edge is armed.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn needs_modifier_sync(&self, event: &RawEvent, forwarding: bool) -> bool {
        match *event {
            RawEvent::Key {
                scan: 0x01,
                extended: false,
                down: true,
            } => self.ctrl() && self.alt(),
            RawEvent::Move { .. } if !forwarding => {
                self.ctrl()
                    && self
                        .arms
                        .iter()
                        .any(|arm| arm.tracker.config.mode == FlowMode::CtrlEdge)
            }
            _ => false,
        }
    }
    /// Drops modifiers that were passed to the local system but that it no
    /// longer reports down, because their release went to another desktop.
    /// Modifiers owned by the remote are kept: the local system never saw them.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn sync_local_modifiers(&mut self, down: impl Fn(u32) -> bool) {
        for id in MODIFIER_IDS {
            if self.keys.held(id) && !down(id) {
                self.keys.forget_local(id);
                if self.keys.unmirror(id) {
                    self.chord.extend(self.key_event(id, false));
                }
            }
        }
    }
    /// Starts a visit with the modifiers the system reports, where the system
    /// knows them wherever their presses went. One held through the end of the
    /// last visit belongs to this computer from here on.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn use_system_modifiers(&mut self, down: &[u32]) {
        for id in down {
            self.keys.take_home(*id);
        }
        self.sync_local_modifiers(|id| down.contains(&id));
        self.adopt_local_keys(down.iter().copied());
    }
    /// The events to send before the one `handle` returned.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn take_chord(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.chord)
    }
    /// Ctrl and Shift that are still held after the visit. The local system
    /// never saw them go down, so Ctrl+C there and V here would type a V.
    /// Alt and the Windows key open menus on their own, so they stay out.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn take_shortcut_keys_home(&mut self, wanted: impl Fn(u32) -> bool) -> Vec<u32> {
        [0x1D, 0x11D, 0x2A, 0x36]
            .into_iter()
            .filter(|id| wanted(*id) && self.keys.take_home(*id))
            .collect()
    }
    /// The input desktop changed (secure desktop, lock or UAC). Releases made
    /// there never reach the hook, so every press is forgotten. A key that is
    /// still held comes back with its next auto-repeat.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn forget_input(&mut self) {
        self.keys.forget_all();
        self.buttons.forget_all();
    }
    fn key_event(&self, id: u32, down: bool) -> Option<InputEvent> {
        if id >= 0x200 {
            return None;
        }
        let code = scan_code(id & 0xFF, id & 0x100 != 0)?;
        let code = if self.swap_command_control {
            crate::keymap::swap_command_control(code)
        } else {
            code
        };
        Some(InputEvent::Key {
            key: code.into(),
            down,
        })
    }
    pub fn set_arm(&mut self, peer: &str, config: FlowConfig) {
        self.generation = self.generation.wrapping_add(1);
        self.arms.retain(|a| a.peer != peer);
        self.arms.push(Arm {
            peer: peer.into(),
            tracker: EdgeTracker::new(config),
        });
    }
    pub fn remove_arm(&mut self, peer: &str) {
        self.generation = self.generation.wrapping_add(1);
        self.arms.retain(|a| a.peer != peer);
    }
    pub fn disarm_until_leave(&mut self, peer: &str) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(arm) = self.arms.iter_mut().find(|a| a.peer == peer) {
            arm.tracker.disarm_until_leave();
        }
    }
    fn rearm_after_return(&mut self, peer: &str, point: (i32, i32)) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(arm) = self.arms.iter_mut().find(|a| a.peer == peer) {
            arm.tracker.rearm_after_return(point);
        }
    }
    pub fn start_forwarding(&mut self, anchor: (i32, i32)) {
        #[cfg(windows)]
        {
            self.sent_caps_lock = false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.anchor = anchor;
        self.keys.begin();
        self.buttons.begin();
        self.chord.clear();
        self.wheel = (0, 0);
    }
    pub fn end_forwarding(&mut self, peer: &str) -> Vec<InputEvent> {
        self.session = None;
        let buttons = self.buttons.finish();
        let keys = self.keys.finish();
        let mut releases: Vec<InputEvent> = buttons
            .iter()
            .filter(|button| *button <= 2)
            .map(|button| InputEvent::Button {
                button,
                down: false,
            })
            .collect();
        let (modifiers, others): (Vec<u32>, Vec<u32>) =
            keys.iter().partition(|id| MODIFIER_IDS.contains(id));
        releases.extend(
            others
                .into_iter()
                .chain(modifiers)
                .filter_map(|id| self.key_event(id, false)),
        );
        self.wheel = (0, 0);
        self.disarm_until_leave(peer);
        releases
    }

    pub fn handle(
        &mut self,
        event: RawEvent,
        injected: bool,
        forwarding: bool,
        layout: &Layout,
        now: Instant,
    ) -> (Verdict, Option<Captured>) {
        if injected {
            let hold = forwarding && matches!(event, RawEvent::Move { .. });
            return (
                if hold {
                    Verdict::Swallow
                } else {
                    Verdict::Pass
                },
                None,
            );
        }
        match event {
            RawEvent::Key {
                scan,
                extended,
                down,
            } => {
                let id = key_id(scan, extended);
                if down && scan == 0x01 && !extended && self.ctrl() && self.alt() {
                    self.keys.route(id, true, false);
                    return (Verdict::Pass, Some(Captured::Emergency));
                }
                let route = self.keys.route(id, down, forwarding);
                // Windows owns the physical LED. Let the real press and its
                // release reach it, even if the visit ends between them.
                // Continue to suppress repeats and never echo injected events.
                #[cfg(windows)]
                if id == pressed::CAPS_LOCK {
                    if route == Route::Forward {
                        return (Verdict::Pass, self.key_event(id, down).map(Captured::Event));
                    }
                    if !down {
                        return (Verdict::Pass, None);
                    }
                }
                match route {
                    // A modifier from before the visit that a shortcut there
                    // used. It is up on both computers now.
                    Route::Local if forwarding && !down && self.keys.unmirror(id) => (
                        Verdict::Pass,
                        self.key_event(id, false).map(Captured::Event),
                    ),
                    Route::Local => (Verdict::Pass, None),
                    Route::Drop => (Verdict::Swallow, None),
                    Route::Forward => {
                        let event = self.key_event(id, down);
                        if event.is_some() && down && pressed::forwards_repeat(id) {
                            for modifier in MODIFIER_IDS {
                                if self.keys.mirror(modifier) {
                                    self.chord.extend(self.key_event(modifier, true));
                                }
                            }
                        }
                        (Verdict::Swallow, event.map(Captured::Event))
                    }
                }
            }
            RawEvent::Button { index, down } => {
                match self.buttons.route(u32::from(index), down, forwarding) {
                    Route::Local => (Verdict::Pass, None),
                    Route::Drop => (Verdict::Swallow, None),
                    Route::Forward => (
                        Verdict::Swallow,
                        (index <= 2).then_some(Captured::Event(InputEvent::Button {
                            button: index,
                            down,
                        })),
                    ),
                }
            }
            RawEvent::Wheel { delta, horizontal } => {
                if !forwarding {
                    return (Verdict::Pass, None);
                }
                let acc = if horizontal {
                    &mut self.wheel.0
                } else {
                    &mut self.wheel.1
                };
                *acc = acc.saturating_add(delta);
                let notches = *acc / 120;
                *acc -= notches * 120;
                let notches = notches.clamp(-10, 10);
                if notches == 0 {
                    return (Verdict::Swallow, None);
                }
                let event = if horizontal {
                    InputEvent::Scroll { x: notches, y: 0 }
                } else {
                    InputEvent::Scroll { x: 0, y: -notches }
                };
                (Verdict::Swallow, Some(Captured::Event(event)))
            }
            RawEvent::Move { x, y, from } => {
                if forwarding {
                    let (dx, dy) = (x - self.anchor.0, y - self.anchor.1);
                    let event = (dx != 0 || dy != 0).then_some(Captured::Move {
                        dx: dx.clamp(-MAX_DELTA, MAX_DELTA),
                        dy: dy.clamp(-MAX_DELTA, MAX_DELTA),
                    });
                    return (Verdict::Swallow, event);
                }
                let (buttons, ctrl) = (self.buttons.any_held(), self.ctrl());
                let mut captured = None;
                for arm in &mut self.arms {
                    // A pending visit must still observe a retreat when a
                    // different arm claims the same physical sample.
                    if captured.is_some() && arm.tracker.crossing.is_none() {
                        continue;
                    }
                    if let Some(entry) =
                        arm.tracker
                            .update_layout((x, y), from, layout, buttons, ctrl, now)
                    {
                        captured = Some(Captured::EdgeHit {
                            peer: arm.peer.clone(),
                            entry,
                            generation: self.generation,
                            at: now,
                        });
                    }
                }
                (Verdict::Pass, captured)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowError {
    pub code: &'static str,
    pub peer: Option<String>,
    pub detail: String,
}
impl FlowError {
    pub fn new(code: &'static str, peer: &str, detail: impl Into<String>) -> Self {
        Self {
            code,
            peer: Some(peer.into()),
            detail: detail.into(),
        }
    }
}
const CONNECTION_CODES: [&str; 3] = ["connection_lost", "reconnect_failed", "remote_closed"];

pub fn classify_start_error(message: &str) -> &'static str {
    let lower = message.to_lowercase();
    if lower.contains("accessibility") || lower.contains("input access is unavailable") {
        "peer_accessibility"
    } else if lower.contains("input requires") || lower.contains("permission") {
        "peer_denied"
    } else if lower.contains("already") {
        "peer_busy"
    } else if lower.contains("not connected") || lower.contains("connection") {
        "connection_lost"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout"
    } else {
        "start_failed"
    }
}

#[derive(Default)]
pub struct FlowState {
    pub peers: HashMap<String, FlowConfig>,
    pub switch: Switch,
    pub last_error: Option<FlowError>,
    last_handoff: Option<FlowTiming>,
    active: Option<Visit>,
    transitions: Arc<tokio::sync::Mutex<()>>,
    links: HashMap<String, link::Reconnect>,
    suspended: HashSet<String>,
    remote_closed: HashSet<String>,
    controller: Option<Controller>,
}
struct Visit {
    token: Uuid,
    edge: FlowEdge,
    link: Arc<Session>,
    started_at: Instant,
}
impl FlowState {
    pub fn connecting(&self) -> Option<&str> {
        self.switch.starting()
    }
    pub fn forwarding(&self) -> Option<&str> {
        self.switch.forwarding()
    }
    pub fn switch_id(&self) -> Option<Uuid> {
        self.active.as_ref().map(|visit| visit.token)
    }
    fn matches_session(&self, peer: &str, session: Uuid) -> bool {
        self.switch.peer() == Some(peer) && self.switch_id() == Some(session)
    }
    /// Whether the pointer is on `peer` in this visit.
    pub(super) fn is_on(&self, peer: &str, session: Uuid) -> bool {
        self.forwarding() == Some(peer) && self.switch_id() == Some(session)
    }
    /// The same, and the clipboard goes along.
    pub(super) fn shares_clipboard(&self, peer: &str, session: Uuid) -> bool {
        self.is_on(peer, session) && self.peers.get(peer).is_some_and(|config| config.clipboard)
    }
    pub(super) fn begin_switch(
        &mut self,
        peer: &str,
        edge: FlowEdge,
        now: Instant,
        link: Arc<Session>,
    ) -> Option<Uuid> {
        if !self.switch.apply(SwitchEvent::Begin {
            peer: peer.into(),
            now,
        }) {
            return None;
        }
        let session = Uuid::new_v4();
        self.active = Some(Visit {
            token: session,
            edge,
            link,
            started_at: now,
        });
        Some(session)
    }
    fn confirm_switch(&mut self, peer: &str, token: Uuid, at: Instant) -> bool {
        let Some(visit) = self.active.as_ref().filter(|visit| visit.token == token) else {
            return false;
        };
        if !self.switch.apply(SwitchEvent::Started {
            peer: peer.into(),
            ok: true,
        }) {
            return false;
        }
        self.last_handoff = Some(FlowTiming {
            peer: peer.into(),
            elapsed_ms: at.saturating_duration_since(visit.started_at).as_millis() as u64,
        });
        true
    }
    fn controller_is(&self, id: Uuid) -> bool {
        self.controller.as_ref().is_some_and(|c| c.id == id)
    }
}
struct Controller {
    id: Uuid,
    tx: UnboundedSender<Captured>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    hook: platform::HookThread,
}

fn shutdown(flow: &mut FlowState) {
    platform::set_forwarding(false);
    if let Some(controller) = flow.controller.take() {
        let _ = controller.tx.send(Captured::Shutdown);
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        controller.hook.stop();
    }
    flow.peers.clear();
    flow.switch.apply(SwitchEvent::Emergency);
    flow.active = None;
    flow.links.clear();
    flow.suspended.clear();
    flow.remote_closed.clear();
}
pub fn disarm_all(flow: &mut FlowState) {
    shutdown(flow);
}
fn disarm_peer(flow: &mut FlowState, peer: &str) {
    flow.peers.remove(peer);
    flow.links.remove(peer);
    flow.suspended.remove(peer);
    flow.remote_closed.remove(peer);
    platform::with_logic(|logic| logic.remove_arm(peer));
    if flow.switch.peer() == Some(peer) {
        local_end(flow, peer);
    }
    if flow.peers.is_empty() {
        shutdown(flow);
    }
}
pub fn session_ended(flow: &mut FlowState, peer: &str) {
    if flow.switch.peer() == Some(peer) {
        local_end(flow, peer);
    }
}
fn local_end(flow: &mut FlowState, peer: &str) -> Option<(Visit, Vec<InputEvent>)> {
    finish_switch(flow, peer, SwitchEvent::Lost { peer: peer.into() })
}
fn finish_switch(
    flow: &mut FlowState,
    peer: &str,
    reason: SwitchEvent,
) -> Option<(Visit, Vec<InputEvent>)> {
    if flow.switch.peer() != Some(peer) || !flow.switch.apply(reason) {
        return None;
    }
    platform::set_forwarding(false);
    let releases = platform::with_logic(|logic| {
        platform::take_moves();
        logic.end_forwarding(peer)
    })
    .unwrap_or_default();
    Some((flow.active.take()?, releases))
}
async fn release_remote(core: &Core, peer: &str, visit: Visit, releases: Vec<InputEvent>) {
    for event in releases {
        if crate::network::send_flow_on(
            core,
            peer,
            &visit.link,
            visit.token,
            FlowPacket::Input {
                event,
                caps_lock: None,
            },
        )
        .await
        .is_err()
        {
            break;
        }
    }
    let _ =
        crate::network::send_flow_on(core, peer, &visit.link, visit.token, FlowPacket::Stop).await;
}

pub(super) async fn transition(core: &Core) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    let transitions = core
        .input
        .lock()
        .map_err(|_| "Input lock unavailable.")?
        .flow
        .transitions
        .clone();
    Ok(transitions.lock_owned().await)
}

pub fn remote_closed(core: &Core, peer: &str) {
    if let Ok(mut state) = core.input.lock() {
        if state.flow.peers.contains_key(peer) {
            state.flow.remote_closed.insert(peer.into());
            state.flow.last_error = Some(FlowError::new(
                "remote_closed",
                peer,
                "The other computer closed the connection.",
            ));
        }
    }
}
pub fn user_disconnected(core: &Core, peer: &str) {
    if let Ok(mut guard) = core.input.lock() {
        let state = &mut *guard;
        if state.flow.peers.contains_key(peer) {
            if state.flow.switch.peer() == Some(peer) && state.sending_to.as_deref() == Some(peer) {
                state.sending_to = None;
            }
            disarm_peer(&mut state.flow, peer);
        }
    }
    if let Err(error) = forget_saved(core, peer) {
        core.warning(error);
    }
}

pub fn returned(
    core: &Core,
    peer: &str,
    session: Option<Uuid>,
    entry: f64,
) -> Result<bool, String> {
    validate_entry(entry)?;
    let mut state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
    let Some(visit) = state.flow.active.as_ref() else {
        return Ok(false);
    };
    let (active, edge) = (visit.token, visit.edge);
    let expected = (visit.link.protocol >= link::SCOPED_FLOW).then_some(active);
    if state.flow.forwarding() != Some(peer) || session != expected {
        return Ok(false);
    }
    if session.is_some() {
        // Restore control on receipt. Captured input may still be in the
        // controller queue, but its token can no longer touch this visit.
        finish_switch(
            &mut state.flow,
            peer,
            SwitchEvent::Returned { peer: peer.into() },
        );
        state.sending_to = None;
        platform::place_cursor(peer, edge, entry);
        // The hooks answer the keys this presses, so give the lock back first.
        drop(state);
        platform::bring_shortcut_keys_home();
        // The reader sends Stop directly on this connection. Receiver
        // teardown releases every injected key and button in that visit.
        return Ok(true);
    }
    // Older peers only recognize untagged input. Let the controller put
    // their stop behind the already queued input and ahead of another start.
    if let Some(controller) = &state.flow.controller {
        let _ = controller.tx.send(Captured::Returned {
            peer: peer.into(),
            session: active,
            entry,
        });
    }
    Ok(false)
}

fn ticker(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

/// Motion the hook captured that the controller has not sent yet. The hook
/// wakes the controller only for the first delta after a drain. Every access
/// is SeqCst: the hook adds then sets `wake`, the controller clears `wake`
/// then drains. With weaker orderings both sides may miss each other's
/// write (store buffering, seen on ARM) and leave the last motion unsent.
struct PendingMoves {
    dx: AtomicI32,
    dy: AtomicI32,
    wake: AtomicBool,
}
impl PendingMoves {
    const fn new() -> Self {
        Self {
            dx: AtomicI32::new(0),
            dy: AtomicI32::new(0),
            wake: AtomicBool::new(false),
        }
    }
    /// Adds a delta. Returns whether the controller must be woken for it.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    fn push(&self, dx: i32, dy: i32) -> bool {
        self.dx.fetch_add(dx, Ordering::SeqCst);
        self.dy.fetch_add(dy, Ordering::SeqCst);
        !self.wake.swap(true, Ordering::SeqCst)
    }
    /// Drains the motion. A delta added after this wakes the controller again.
    fn take(&self) -> (i32, i32) {
        self.wake.store(false, Ordering::SeqCst);
        (
            self.dx.swap(0, Ordering::SeqCst),
            self.dy.swap(0, Ordering::SeqCst),
        )
    }
    #[cfg(test)]
    fn pending(&self) -> (i32, i32) {
        (
            self.dx.load(Ordering::SeqCst),
            self.dy.load(Ordering::SeqCst),
        )
    }
}
static MOVES: PendingMoves = PendingMoves::new();

/// At most two paced motion flushes leave in any window this long, so on
/// average one per 500 µs. A 1000 Hz mouse is never held back, even when the
/// controller handles one report late and the next one early; faster reports
/// merge, which bounds the packet rate.
const MOVE_WINDOW: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pace {
    Now,
    At(tokio::time::Instant),
    Waiting,
}
/// Sends motion as soon as the hook reports it, unless two flushes already
/// left within `MOVE_WINDOW`. Motion arriving then waits for one timer and
/// merges.
#[derive(Default)]
struct MovePacer {
    /// The two most recent flushes, older first.
    recent: [Option<tokio::time::Instant>; 2],
    waiting: bool,
}
impl MovePacer {
    fn request(&mut self, now: tokio::time::Instant) -> Pace {
        if self.waiting {
            return Pace::Waiting;
        }
        match self.recent[0].map(|older| older + MOVE_WINDOW) {
            Some(next) if now < next => {
                self.waiting = true;
                Pace::At(next)
            }
            _ => Pace::Now,
        }
    }
    fn sent(&mut self, at: tokio::time::Instant) {
        self.recent = [self.recent[1], Some(at)];
        self.waiting = false;
    }
}

async fn controller(core: Arc<Core>, id: Uuid, mut rx: UnboundedReceiver<Captured>) {
    let mut keepalive = ticker(Duration::from_secs(1));
    let mut health = ticker(Duration::from_millis(250));
    let mut supervisor = Supervisor::new(&core);
    let mut pacer = MovePacer::default();
    let paced = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(paced);
    loop {
        if !controller_is_current(&core, id) {
            break;
        }
        tokio::select! {
            message = rx.recv() => {
                let Some(message) = message else { break; };
                if !controller_is_current(&core, id) {
                    break;
                }
                if matches!(message, Captured::MovesPending | Captured::CaptureStarted) {
                    match pacer.request(tokio::time::Instant::now()) {
                        Pace::Now => send_moves(&core, id, &mut pacer).await,
                        Pace::At(at) => paced.as_mut().reset(at),
                        Pace::Waiting => {}
                    }
                } else if !handle_capture(&core, id, &supervisor, message).await {
                    break;
                }
            },
            () = &mut paced, if pacer.waiting => send_moves(&core, id, &mut pacer).await,
            _ = keepalive.tick() => {
                if let Some((peer, session)) = forwarding(&core, id) {
                    if let Err(error) = send(&core, &peer, session, FlowPacket::Keepalive).await {
                        end(&core, &peer, session, None, Some(FlowError::new("connection_lost", &peer, error))).await;
                    }
                }
            }
            _ = health.tick() => {
                // Keeps the capture heartbeat fresh while the mouse is idle,
                // and sends motion whose wake-up was missed.
                if let Some((peer, session)) = forwarding(&core, id) {
                    flush_moves(&core, &peer, session).await;
                }
                if !supervisor.check(&core, id) { break; }
            }
        }
    }
}

async fn send_moves(core: &Core, id: Uuid, pacer: &mut MovePacer) {
    pacer.sent(tokio::time::Instant::now());
    if let Some((peer, session)) = forwarding(core, id) {
        flush_moves(core, &peer, session).await;
    }
}

async fn handle_capture(
    core: &Arc<Core>,
    id: Uuid,
    supervisor: &Supervisor,
    message: Captured,
) -> bool {
    match message {
        Captured::Shutdown => return false,
        Captured::EdgeHit {
            peer,
            entry,
            generation,
            at,
        } => begin(core, id, peer, entry, generation, at),
        // The controller loop paces motion; the hook never sends raw moves.
        Captured::CaptureStarted
        | Captured::MovesPending
        | Captured::Move { .. }
        | Captured::Event(_) => {}
        Captured::Forwarded {
            session,
            event,
            caps_lock,
        } => {
            if let Some((peer, _)) = forwarding(core, id).filter(|(_, token)| *token == session) {
                if flush_moves(core, &peer, session).await {
                    if let Err(error) =
                        send(core, &peer, session, FlowPacket::Input { event, caps_lock }).await
                    {
                        end(
                            core,
                            &peer,
                            session,
                            None,
                            Some(FlowError::new("connection_lost", &peer, error)),
                        )
                        .await;
                    }
                }
            }
        }
        Captured::Emergency => {
            crate::emergency_stop_core(core);
            return false;
        }
        Captured::Returned {
            peer,
            session,
            entry,
        } => end(core, &peer, session, Some(entry), None).await,
        Captured::DesktopSwitched { session } => {
            if let Some((peer, token)) =
                forwarding(core, id).filter(|(_, token)| Some(*token) == session)
            {
                end(core, &peer, token, None, None).await
            }
        }
        Captured::CaptureStale { session } => {
            if let Some((peer, token)) =
                forwarding(core, id).filter(|(_, token)| Some(*token) == session)
            {
                end(
                    core,
                    &peer,
                    token,
                    None,
                    Some(FlowError::new(
                        "hook_stale",
                        &peer,
                        "Input capture stopped responding. Local control was restored.",
                    )),
                )
                .await;
            }
        }
        Captured::HookReinstalled {
            removed: true,
            session,
        } => {
            if let Some((peer, token)) =
                forwarding(core, id).filter(|(_, token)| Some(*token) == session)
            {
                end(
                    core,
                    &peer,
                    token,
                    None,
                    Some(FlowError::new(
                        "hook_removed",
                        &peer,
                        platform::REMOVED_DETAIL,
                    )),
                )
                .await;
            }
        }
        Captured::HookReinstalled { removed: false, .. } => {}
        Captured::HookFailed { session } => {
            let detail = "The low-level input hooks could not be reinstalled.";
            if let Some((peer, token)) =
                forwarding(core, id).filter(|(_, token)| Some(*token) == session)
            {
                end(
                    core,
                    &peer,
                    token,
                    None,
                    Some(FlowError::new("hook_failed", &peer, detail)),
                )
                .await;
            } else if let Ok(mut state) = core.input.lock() {
                if state.flow.controller_is(id)
                    && state.flow.switch_id().is_none()
                    && platform::capture_status().is_some_and(|capture| !capture.installed)
                {
                    state.flow.last_error = Some(FlowError {
                        code: "hook_failed",
                        peer: None,
                        detail: detail.into(),
                    });
                }
            }
        }
        Captured::Link { peer, result } => {
            record_link(core, id, &peer, result, &supervisor.backoff)
        }
    }
    true
}

fn controller_is_current(core: &Core, id: Uuid) -> bool {
    core.input.lock().is_ok_and(|s| s.flow.controller_is(id))
}

fn forwarding(core: &Core, controller: Uuid) -> Option<(String, Uuid)> {
    core.input
        .lock()
        .ok()
        .filter(|s| s.flow.controller_is(controller))
        .and_then(|s| Some((s.flow.forwarding()?.to_owned(), s.flow.switch_id()?)))
}

async fn send(core: &Core, peer: &str, session: Uuid, message: FlowPacket) -> Result<(), String> {
    let link = core.input.lock().ok().and_then(|state| {
        state
            .flow
            .active
            .as_ref()
            .filter(|visit| visit.token == session)
            .map(|visit| visit.link.clone())
    });
    let Some(link) = link else {
        return Ok(());
    };
    crate::network::send_flow_on(core, peer, &link, session, message).await
}

async fn flush_moves(core: &Core, peer: &str, session: Uuid) -> bool {
    let mut pending = {
        let Ok(state) = core.input.lock() else {
            return false;
        };
        if state.flow.forwarding() != Some(peer) || state.flow.switch_id() != Some(session) {
            return false;
        }
        platform::heartbeat();
        platform::take_moves()
    };
    while pending != (0, 0) {
        let dx = pending.0.clamp(-MAX_DELTA, MAX_DELTA);
        let dy = pending.1.clamp(-MAX_DELTA, MAX_DELTA);
        pending.0 -= dx;
        pending.1 -= dy;
        let message = FlowPacket::Input {
            caps_lock: None,
            event: InputEvent::MoveBy { dx, dy },
        };
        if let Err(error) = send(core, peer, session, message).await {
            end(
                core,
                peer,
                session,
                None,
                Some(FlowError::new("connection_lost", peer, error)),
            )
            .await;
            return false;
        }
        if !core
            .input
            .lock()
            .is_ok_and(|s| s.flow.matches_session(peer, session))
        {
            return false;
        }
    }
    true
}

struct PeerProbe {
    peer: String,
    connected: bool,
    remote_closed: bool,
    permitted: Result<(), String>,
    address: Option<String>,
}
impl PeerProbe {
    /// Whether this peer is due a reconnect, the only use of local addresses.
    fn reconnects(&self) -> bool {
        !self.connected && !self.remote_closed && self.permitted.is_ok() && self.address.is_some()
    }
}

type LocalAddresses = Arc<Vec<std::net::Ipv4Addr>>;

struct Supervisor {
    backoff: link::Backoff,
    last_tick: Instant,
    last_wall: SystemTime,
    addresses: LocalAddresses,
}
impl Supervisor {
    fn new(core: &Core) -> Self {
        Self {
            backoff: link::Backoff::default(),
            last_tick: Instant::now(),
            last_wall: SystemTime::now(),
            addresses: core.local_ipv4.get(),
        }
    }

    fn check(&mut self, core: &Arc<Core>, controller: Uuid) -> bool {
        let now = Instant::now();
        let wall = SystemTime::now();
        let resumed = link::resumed(
            self.last_wall,
            wall,
            now.saturating_duration_since(self.last_tick),
            link::RESUME_GAP,
        );
        self.last_tick = now;
        self.last_wall = wall;
        let peers: Vec<(String, bool)> = match core.input.lock() {
            Ok(state) if state.flow.controller_is(controller) => state
                .flow
                .peers
                .keys()
                .map(|peer| (peer.clone(), state.flow.remote_closed.contains(peer)))
                .collect(),
            _ => return false,
        };
        let my_id = core
            .data
            .lock()
            .map(|d| d.device_id.clone())
            .unwrap_or_default();
        let probes: Vec<PeerProbe> = peers
            .into_iter()
            .map(|(peer, remote_closed)| PeerProbe {
                connected: crate::network::is_connected(core, &peer),
                remote_closed,
                permitted: crate::input::enabled(core, &peer),
                address: crate::network::peer_address(core, &peer),
                peer,
            })
            .collect();
        let network_changed = self.network_changed(&probes, || core.local_ipv4.get());
        let mut attempts = Vec::new();
        let Ok(mut guard) = core.input.lock() else {
            return false;
        };
        let state = &mut *guard;
        if !state.flow.controller_is(controller) {
            return false;
        }
        let starting = state.flow.connecting().map(str::to_owned);
        if state.flow.switch.apply(SwitchEvent::Tick { now }) {
            state.flow.active = None;
            if let Some(peer) = starting {
                if state.sending_to.as_deref() == Some(peer.as_str()) {
                    state.sending_to = None;
                }
                platform::with_logic(|logic| logic.disarm_until_leave(&peer));
                state.flow.last_error = Some(FlowError::new(
                    "timeout",
                    &peer,
                    "The start handshake did not finish.",
                ));
            }
        }
        if let Some(peer) = state.flow.forwarding().map(str::to_owned) {
            if state.sending_to.as_deref() != Some(peer.as_str()) {
                local_end(&mut state.flow, &peer);
            }
        }
        for probe in probes {
            let peer = probe.peer;
            if !state.flow.peers.contains_key(&peer) {
                continue;
            }
            if let Err(error) = probe.permitted {
                if state.sending_to.as_deref() == Some(peer.as_str()) {
                    state.sending_to = None;
                }
                disarm_peer(&mut state.flow, &peer);
                state.flow.last_error = Some(FlowError::new("permission_changed", &peer, error));
                continue;
            }
            let flow = &mut state.flow;
            if probe.connected {
                if flow.suspended.remove(&peer) {
                    if let Some(config) = flow.peers.get(&peer).copied() {
                        platform::with_logic(|logic| {
                            logic.set_arm(&peer, config);
                            logic.disarm_until_leave(&peer);
                        });
                    }
                }
                flow.links.entry(peer.clone()).or_default().connected();
                flow.remote_closed.remove(&peer);
                if flow.last_error.as_ref().is_some_and(|e| {
                    e.peer.as_deref() == Some(peer.as_str()) && CONNECTION_CODES.contains(&e.code)
                }) {
                    flow.last_error = None;
                }
                continue;
            }
            if flow.switch.peer() == Some(peer.as_str()) {
                if state.sending_to.as_deref() == Some(peer.as_str()) {
                    state.sending_to = None;
                }
                local_end(&mut state.flow, &peer);
                state.flow.last_error = Some(FlowError::new(
                    "connection_lost",
                    &peer,
                    "The connection dropped while Flow was active.",
                ));
            }
            let flow = &mut state.flow;
            if flow.suspended.insert(peer.clone()) {
                platform::with_logic(|logic| logic.remove_arm(&peer));
            }
            if flow.remote_closed.contains(&peer) {
                continue;
            }
            let Some(address) = probe.address else {
                continue;
            };
            let extra = if my_id.as_str() > peer.as_str() {
                link::TIE_BREAK
            } else {
                Duration::ZERO
            };
            let link = flow.links.entry(peer.clone()).or_default();
            if resumed || network_changed {
                link.kick(now, extra);
            } else {
                link.lost(&self.backoff, now, link::jitter(), extra);
            }
            if link.take_due(now) {
                attempts.push((peer, address));
            }
        }
        let tx = state.flow.controller.as_ref().map(|c| c.tx.clone());
        drop(guard);
        let Some(tx) = tx else {
            return false;
        };
        for (peer, address) in attempts {
            let (core, tx) = (core.clone(), tx.clone());
            tokio::spawn(async move {
                let result = reconnect(&core, &peer, address).await;
                let _ = tx.send(Captured::Link { peer, result });
            });
        }
        true
    }

    /// Reads the local addresses only while a peer waits for a reconnect, so
    /// a connected Flow never touches them. The read is the core's cached
    /// list, which refreshes itself in the background, so checking it on
    /// every tick notices a new network about as soon as the cache does.
    /// The first read after a quiet spell compares with an older list; a
    /// spurious change only starts that reconnect sooner.
    fn network_changed(
        &mut self,
        probes: &[PeerProbe],
        read: impl FnOnce() -> LocalAddresses,
    ) -> bool {
        if !probes.iter().any(PeerProbe::reconnects) {
            return false;
        }
        let addresses = read();
        let changed = addresses != self.addresses;
        self.addresses = addresses;
        changed
    }
}

fn record_link(
    core: &Core,
    controller: Uuid,
    peer: &str,
    result: Result<(), String>,
    backoff: &link::Backoff,
) {
    let Ok(mut state) = core.input.lock() else {
        return;
    };
    let flow = &mut state.flow;
    if !flow.controller_is(controller) {
        return;
    }
    let Some(link) = flow.links.get_mut(peer) else {
        return;
    };
    if !link.in_flight {
        return;
    }
    match result {
        Ok(()) => link.connected(),
        Err(error) => {
            link.failed(backoff, Instant::now(), link::jitter(), error.clone());
            if link.attempt >= backoff.fast_attempts {
                flow.last_error = Some(FlowError::new("reconnect_failed", peer, error));
            }
        }
    }
}

async fn reconnect(core: &Arc<Core>, peer: &str, address: String) -> Result<(), String> {
    if crate::network::is_connected(core, peer) {
        return Ok(());
    }
    tokio::time::timeout(
        Duration::from_secs(15),
        crate::network::connect(core.clone(), address, None, Some(peer.into())),
    )
    .await
    .map_err(|_| "Connection attempt timed out.".to_string())?
    .map(|_| ())
}

fn begin(
    core: &Arc<Core>,
    controller: Uuid,
    peer: String,
    entry: f64,
    generation: u64,
    at: Instant,
) {
    let link = crate::network::session(core, &peer);
    // Lock in the same order as input reservations. Revocation will either
    // precede this permission check or observe the new visit and release it.
    let Ok(data) = core.data.lock() else {
        return;
    };
    let Ok(mut state) = core.input.lock() else {
        return;
    };
    let permitted = crate::input::check_permission(&data, &peer);
    drop(data);
    if state.busy()
        || !state.flow.controller_is(controller)
        || platform::with_logic(|logic| {
            logic.generation == generation && logic.pending_crossing(&peer, at).is_some()
        }) != Some(true)
    {
        return;
    }
    let Some(config) = state.flow.peers.get(&peer).copied() else {
        return;
    };
    if let Err(error) = permitted {
        state.flow.last_error = Some(FlowError::new("permission_changed", &peer, error));
        return;
    }
    let link = match link {
        Ok(link) => link,
        Err(error) => {
            state.flow.last_error = Some(FlowError::new("connection_lost", &peer, error));
            return;
        }
    };
    let Some(session) = state.flow.begin_switch(&peer, config.edge, at, link) else {
        return;
    };
    state.sending_to = Some(peer.clone());
    tokio::spawn(complete_start(
        core.clone(),
        controller,
        peer,
        session,
        config,
        entry,
        platform::begin_forwarding,
    ));
}

async fn complete_start(
    core: Arc<Core>,
    controller: Uuid,
    peer: String,
    session: Uuid,
    config: FlowConfig,
    entry: f64,
    activate: impl FnOnce(Uuid, &str, Instant) -> Result<bool, String>,
) {
    let peer = peer.as_str();
    // Put a retry behind the previous visit's stop on legacy connections.
    let Ok(_transition) = transition(&core).await else {
        return;
    };
    let Some((link, at)) = core.input.lock().ok().and_then(|state| {
        if !state.flow.controller_is(controller) || !state.flow.matches_session(peer, session) {
            return None;
        }
        state
            .flow
            .active
            .as_ref()
            .map(|visit| (visit.link.clone(), visit.started_at))
    }) else {
        return;
    };
    let stay = crate::network::set_off(&core, peer, session);
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        crate::network::flow_start_on(&link, session, config.edge, entry, config.clipboard, stay),
    )
    .await
    .unwrap_or_else(|_| Err("timeout: the other computer did not confirm Flow.".into()))
    .map_err(|error| FlowError::new(classify_start_error(&error), peer, error));
    let receiver_may_have_started =
        result.is_ok() || result.as_ref().is_err_and(|e| e.code == "timeout");
    let started = {
        let Ok(mut state) = core.input.lock() else {
            return;
        };
        if !state.flow.matches_session(peer, session) || !state.flow.controller_is(controller) {
            false
        } else {
            let result = result.and_then(|()| {
                if state.sending_to.as_deref() != Some(peer)
                    || state.flow.peers.get(peer) != Some(&config)
                    || state.flow.connecting() != Some(peer)
                {
                    return Err(FlowError::new(
                        "start_failed",
                        peer,
                        "Flow changed while the other computer was confirming.",
                    ));
                }
                activate(session, peer, at)
                    .map_err(|error| FlowError::new("hook_failed", peer, error))
            });
            let ok = matches!(result, Ok(true));
            if ok {
                state.flow.confirm_switch(peer, session, Instant::now());
                if let Some(controller) = &state.flow.controller {
                    // Refresh the capture heartbeat at once and send motion
                    // queued during the handshake, even if input is idle.
                    let _ = controller.tx.send(Captured::CaptureStarted);
                }
            } else {
                state.flow.switch.apply(SwitchEvent::Started {
                    peer: peer.into(),
                    ok: false,
                });
                state.flow.active = None;
                if state.sending_to.as_deref() == Some(peer) {
                    state.sending_to = None;
                }
                if matches!(result, Ok(false)) {
                    if let Some(retry) =
                        platform::with_logic(|logic| logic.after_retreat(peer, at)).flatten()
                    {
                        if let Some(controller) = &state.flow.controller {
                            let _ = controller.tx.send(retry);
                        }
                    }
                } else {
                    platform::with_logic(|logic| logic.disarm_until_leave(peer));
                }
            }
            state.flow.last_error = result.err();
            ok
        }
    };
    if !started {
        crate::network::stay_ended(&core);
        // A missing acknowledgement can leave a receiver active. A negative
        // acknowledgement, such as a busy legacy peer, did not start a visit.
        if receiver_may_have_started {
            let _ =
                crate::network::send_flow_on(&core, peer, &link, session, FlowPacket::Stop).await;
        }
        return;
    }
    if config.clipboard && crate::network::clipboard_permitted(&core, peer) {
        crate::network::follow_clipboard(
            core.clone(),
            peer.to_string(),
            crate::network::Departure::Visit(session),
        );
    }
}

async fn end(core: &Core, peer: &str, session: Uuid, entry: Option<f64>, error: Option<FlowError>) {
    let Ok(_transition) = transition(core).await else {
        return;
    };
    let returned = entry.is_some();
    let (visit, releases) = {
        let Ok(mut state) = core.input.lock() else {
            return;
        };
        let state = &mut *state;
        if !state.flow.matches_session(peer, session) {
            return;
        }
        let reason = match (&entry, &error) {
            (Some(_), _) => SwitchEvent::Returned { peer: peer.into() },
            (None, Some(error)) if error.code.starts_with("hook_") => SwitchEvent::HookLost,
            _ => SwitchEvent::Lost { peer: peer.into() },
        };
        let Some((visit, releases)) = finish_switch(&mut state.flow, peer, reason) else {
            return;
        };
        if state.sending_to.as_deref() == Some(peer) {
            state.sending_to = None;
        }
        if error.is_some() {
            state.flow.last_error = error;
        }
        if let Some(entry) = entry {
            platform::place_cursor(peer, visit.edge, entry);
        }
        (visit, releases)
    };
    if returned {
        platform::bring_shortcut_keys_home();
    }
    crate::network::control_came_home(core);
    release_remote(core, peer, visit, releases).await;
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowPeerStatus {
    pub edge: FlowEdge,
    pub mode: FlowMode,
    pub delay_ms: u64,
    pub block_while_button: bool,
    pub clipboard: bool,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowLinkStatus {
    pub caps_lock_sync: bool,
    pub state: &'static str,
    pub attempt: u32,
    pub next_retry_ms: Option<u64>,
    pub rtt_ms: Option<u32>,
    pub last_error: Option<String>,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureStatus {
    pub installed: bool,
    pub reinstalls: u32,
    pub last_reinstall_ago_ms: Option<u64>,
    pub reason: Option<&'static str>,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowStatus {
    pub supported: bool,
    pub reason: Option<String>,
    pub peers: HashMap<String, FlowPeerStatus>,
    pub connecting: Option<String>,
    pub forwarding: Option<String>,
    pub last_error: Option<FlowError>,
    pub last_handoff: Option<FlowTiming>,
    pub last_return: Option<FlowTiming>,
    pub links: HashMap<String, FlowLinkStatus>,
    pub capture: Option<CaptureStatus>,
    pub saved: HashMap<String, FlowPeerStatus>,
    /// The last copy that went to or came from each computer by itself.
    pub copies: HashMap<String, crate::network::CopyStatus>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowTiming {
    pub(crate) peer: String,
    pub(crate) elapsed_ms: u64,
}
pub fn status(core: &Core) -> FlowStatus {
    let saved: HashMap<String, FlowPeerStatus> = core
        .data
        .lock()
        .map(|d| {
            d.flow_peers
                .iter()
                .map(|f| {
                    (
                        f.peer.clone(),
                        FlowPeerStatus {
                            edge: f.edge,
                            mode: f.mode,
                            delay_ms: f.delay_ms,
                            block_while_button: f.block_while_button,
                            clipboard: f.clipboard,
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let peers: Vec<String> = core
        .input
        .lock()
        .map(|s| s.flow.peers.keys().cloned().collect())
        .unwrap_or_default();
    let network: HashMap<_, _> = peers
        .into_iter()
        .filter_map(|peer| {
            let session = crate::network::session(core, &peer).ok()?;
            let rtt = session.rtt_ms.load(Ordering::Relaxed);
            Some((peer, (session.protocol, rtt)))
        })
        .collect();
    let now = Instant::now();
    let state = core.input.lock();
    let flow = state.as_ref().ok().map(|s| &s.flow);
    let capture = flow
        .filter(|f| f.controller.is_some())
        .and_then(|_| platform::capture_status());
    FlowStatus {
        supported: supported(),
        reason: (!supported()).then(|| UNSUPPORTED.into()),
        peers: flow
            .map(|f| {
                f.peers
                    .iter()
                    .map(|(id, c)| {
                        (
                            id.clone(),
                            FlowPeerStatus {
                                edge: c.edge,
                                mode: c.mode,
                                delay_ms: c.delay.as_millis() as u64,
                                block_while_button: c.block_while_button,
                                clipboard: c.clipboard,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        connecting: flow.and_then(|f| f.connecting().map(str::to_owned)),
        forwarding: flow.and_then(|f| f.forwarding().map(str::to_owned)),
        last_error: flow.and_then(|f| f.last_error.clone()),
        last_handoff: flow.and_then(|f| f.last_handoff.clone()),
        last_return: state.as_ref().ok().and_then(|s| s.last_return.clone()),
        links: flow
            .map(|f| {
                f.peers
                    .keys()
                    .map(|id| {
                        let info = network.get(id).copied();
                        let (protocol, rtt) = info.unwrap_or_default();
                        let link = f.links.get(id).cloned().unwrap_or_default();
                        let state = if info.is_some() {
                            "connected"
                        } else if f.remote_closed.contains(id) {
                            "remote_closed"
                        } else if link.in_flight {
                            "reconnecting"
                        } else if link.next_at.is_some() {
                            "waiting"
                        } else {
                            "offline"
                        };
                        (
                            id.clone(),
                            FlowLinkStatus {
                                state,
                                attempt: link.attempt,
                                next_retry_ms: link.retry_in(now).map(|d| d.as_millis() as u64),
                                rtt_ms: (rtt > 0).then_some(rtt),
                                caps_lock_sync: protocol >= link::CAPS_LOCK_SYNC,
                                last_error: link.last_error,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        capture,
        saved,
        copies: core.clipboard_follow.copies(),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn configure(
    core: &Arc<Core>,
    peer: &str,
    enabled: bool,
    edge: FlowEdge,
    mode: FlowMode,
    delay_ms: u64,
    block_while_button: bool,
    clipboard: bool,
) -> Result<FlowStatus, String> {
    if !enabled {
        let _transition = transition(core).await?;
        let cleanup = {
            let mut guard = core.input.lock().map_err(|_| "Input lock unavailable.")?;
            let state = &mut *guard;
            let cleanup = if state.flow.switch.peer() == Some(peer) {
                let forwarding = state.flow.forwarding().is_some();
                state.sending_to = None;
                local_end(&mut state.flow, peer).filter(|_| forwarding)
            } else {
                None
            };
            disarm_peer(&mut state.flow, peer);
            state.flow.last_error = None;
            cleanup
        };
        if let Some((visit, releases)) = cleanup {
            release_remote(core, peer, visit, releases).await;
        }
        if let Err(error) = forget_saved(core, peer) {
            core.warning(error);
        }
        crate::network::sharing_ended(core, peer);
        return Ok(status(core));
    }
    let config = FlowConfig::new(edge, mode, delay_ms, block_while_button, clipboard)?;
    arm(core, peer, config, false)?;
    if !clipboard {
        crate::network::sharing_ended(core, peer);
    }
    if let Err(error) = save(core, peer, config) {
        core.warning(format!(
            "Flow is on, but it could not be saved for the next launch: {error}"
        ));
    }
    Ok(status(core))
}

fn arm(core: &Arc<Core>, peer: &str, config: FlowConfig, restoring: bool) -> Result<(), String> {
    if !supported() {
        return Err(UNSUPPORTED.into());
    }
    crate::input::enabled(core, peer)?;
    let connected = crate::network::is_connected(core, peer);
    if !connected && !restoring {
        return Err("Connect to this computer before turning on Flow.".into());
    }
    let may_share = crate::network::clipboard_permitted(core, peer);
    let mut state = core.input.lock().map_err(|_| "Input lock unavailable.")?;
    // Turning sharing on needs the permission. A setup that already shares is
    // only paused without it, so its edge can still change.
    let shared = state.flow.peers.get(peer).is_some_and(|c| c.clipboard);
    if config.clipboard && !restoring && !shared && !may_share {
        return Err("To copy and paste between computers, turn on Clipboard in Preferences and allow it for this computer in Permissions.".into());
    }
    if state
        .flow
        .peers
        .iter()
        .any(|(id, c)| id != peer && c.edge == config.edge)
    {
        return Err("This edge is already assigned to another computer.".into());
    }
    if state.flow.controller.is_none() {
        let id = Uuid::new_v4();
        let (tx, rx) = unbounded_channel();
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let hook = platform::HookThread::start(tx.clone())?;
        state.flow.controller = Some(Controller {
            id,
            tx,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            hook,
        });
        tokio::spawn(controller(core.clone(), id, rx));
    }
    state.flow.peers.insert(peer.into(), config);
    state.flow.links.remove(peer);
    state.flow.remote_closed.remove(peer);
    if connected {
        state.flow.suspended.remove(peer);
        platform::with_logic(|logic| logic.set_arm(peer, config));
    } else {
        state.flow.suspended.insert(peer.into());
        platform::with_logic(|logic| logic.remove_arm(peer));
    }
    if !restoring
        || state
            .flow
            .last_error
            .as_ref()
            .is_some_and(|e| e.peer.as_deref() == Some(peer))
    {
        state.flow.last_error = None;
    }
    Ok(())
}

fn saved_entry(peer: &str, config: FlowConfig) -> SavedFlow {
    SavedFlow {
        peer: peer.into(),
        edge: config.edge,
        mode: config.mode,
        delay_ms: config.delay.as_millis() as u64,
        block_while_button: config.block_while_button,
        clipboard: config.clipboard,
    }
}

fn save(core: &Core, peer: &str, config: FlowConfig) -> Result<(), String> {
    let mut data = core.data.lock().map_err(|_| "Settings lock unavailable.")?;
    let entry = saved_entry(peer, config);
    let mut updated = data.clone();
    updated
        .flow_peers
        .retain(|f| f.peer != peer && f.edge != entry.edge);
    let pref = &mut updated
        .peers
        .iter_mut()
        .find(|p| p.peer.id == peer)
        .ok_or("Unknown peer.")?
        .peer
        .flow_clipboard;
    let changed = *pref != config.clipboard;
    *pref = config.clipboard;
    updated.flow_peers.push(entry);
    if !changed && updated.flow_peers == data.flow_peers {
        return Ok(());
    }
    crate::storage::save(&core.directory, &updated)?;
    *data = updated;
    Ok(())
}

pub fn forget_saved(core: &Core, peer: &str) -> Result<(), String> {
    let mut data = core.data.lock().map_err(|_| "Settings lock unavailable.")?;
    let mut updated = data.clone();
    if let Some(saved) = updated.flow_peers.iter().find(|entry| entry.peer == peer) {
        if let Some(trusted) = updated.peers.iter_mut().find(|p| p.peer.id == peer) {
            trusted.peer.flow_clipboard = saved.clipboard;
        }
    }
    if !updated.forget_flow(peer) {
        return Ok(());
    }
    crate::storage::save(&core.directory, &updated)?;
    *data = updated;
    Ok(())
}

pub fn restore_saved(core: &Arc<Core>) {
    let saved: Vec<SavedFlow> = core
        .data
        .lock()
        .map(|d| d.flow_peers.clone())
        .unwrap_or_default();
    for entry in saved {
        let armed = core
            .input
            .lock()
            .map(|s| s.flow.peers.contains_key(&entry.peer))
            .unwrap_or(true);
        if armed {
            continue;
        }
        let result = FlowConfig::new(
            entry.edge,
            entry.mode,
            entry.delay_ms,
            entry.block_while_button,
            entry.clipboard,
        )
        .and_then(|config| arm(core, &entry.peer, config, true));
        if let Err(error) = result {
            if let Ok(mut state) = core.input.lock() {
                state.flow.last_error = Some(FlowError::new(
                    "restore_failed",
                    &entry.peer,
                    format!("Flow could not be turned back on: {error}"),
                ));
            }
        }
    }
}

pub async fn repair(core: &Arc<Core>, peer: &str) -> Result<FlowStatus, String> {
    let transition = transition(core).await?;
    let (controller, cleanup) = {
        let mut guard = core.input.lock().map_err(|_| "Input lock unavailable.")?;
        let state = &mut *guard;
        if !state.flow.peers.contains_key(peer) {
            return Err("Turn on Flow for this computer before repairing.".into());
        }
        if state
            .flow
            .links
            .get(peer)
            .is_some_and(|link| link.in_flight)
        {
            return Err("A reconnection attempt is already in progress.".into());
        }
        let cleanup = if state.flow.switch.peer() == Some(peer) {
            let forwarding = state.flow.forwarding().is_some();
            if state.sending_to.as_deref() == Some(peer) {
                state.sending_to = None;
            }
            local_end(&mut state.flow, peer).filter(|_| forwarding)
        } else {
            None
        };
        let now = Instant::now();
        let link = state.flow.links.entry(peer.into()).or_default();
        link.kick(now, Duration::ZERO);
        link.take_due(now);
        state.flow.remote_closed.remove(peer);
        if state
            .flow
            .last_error
            .as_ref()
            .is_some_and(|e| e.peer.as_deref() != Some(peer) || e.code != "permission_changed")
        {
            state.flow.last_error = None;
        }
        (
            state
                .flow
                .controller
                .as_ref()
                .ok_or("Flow capture is unavailable.")?
                .id,
            cleanup,
        )
    };
    if let Some((visit, releases)) = cleanup {
        release_remote(core, peer, visit, releases).await;
    }
    platform::reinstall();
    let result = match crate::network::peer_address(core, peer) {
        Some(address) => {
            crate::network::drop_session(core, peer);
            drop(transition);
            reconnect(core, peer, address).await
        }
        None => Err("No known address for this computer yet.".into()),
    };
    record_link(
        core,
        controller,
        peer,
        result.clone(),
        &link::Backoff::default(),
    );
    if let Err(error) = result {
        if let Some(mut state) = core.input.lock().ok().filter(|state| {
            state.flow.controller_is(controller) && state.flow.peers.contains_key(peer)
        }) {
            state.flow.last_error = Some(FlowError::new("reconnect_failed", peer, error));
        }
    }
    Ok(status(core))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn set_flow(
    peer_id: String,
    enabled: bool,
    edge: FlowEdge,
    mode: Option<FlowMode>,
    delay_ms: u64,
    block_while_button: bool,
    clipboard: Option<bool>,
    state: tauri::State<'_, Arc<Core>>,
) -> Result<FlowStatus, String> {
    configure(
        state.inner(),
        &peer_id,
        enabled,
        edge,
        mode.unwrap_or_default(),
        delay_ms,
        block_while_button,
        clipboard.unwrap_or(false),
    )
    .await
}
/// Saves on the blocking pool: as a sync command the disk flush would stall the main thread.
#[tauri::command]
pub async fn remember_flow_clipboard(
    state: tauri::State<'_, Arc<Core>>,
    peer_id: String,
    enabled: bool,
) -> Result<(), String> {
    let core = state.inner().clone();
    tokio::task::spawn_blocking(move || save_flow_clipboard(&core, &peer_id, enabled))
        .await
        .map_err(|_| "Settings could not be saved.".to_string())?
}
fn save_flow_clipboard(core: &Core, peer_id: &str, enabled: bool) -> Result<(), String> {
    let mut data = core.data.lock().map_err(|_| "Settings lock unavailable.")?;
    let mut updated = data.clone();
    updated
        .peers
        .iter_mut()
        .find(|p| p.peer.id == peer_id)
        .ok_or("Unknown peer.")?
        .peer
        .flow_clipboard = enabled;
    if let Some(saved) = updated.flow_peers.iter_mut().find(|f| f.peer == peer_id) {
        saved.clipboard = enabled;
    }
    crate::storage::save(&core.directory, &updated)?;
    *data = updated;
    Ok(())
}

#[tauri::command]
pub fn get_flow_status(state: tauri::State<'_, Arc<Core>>) -> FlowStatus {
    status(state.inner())
}
#[tauri::command]
pub async fn repair_flow(
    peer_id: String,
    state: tauri::State<'_, Arc<Core>>,
) -> Result<FlowStatus, String> {
    repair(state.inner(), &peer_id).await
}

#[cfg(target_os = "macos")]
use mac as platform;
#[cfg(target_os = "windows")]
use win as platform;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "windows")]
pub(crate) mod hooks {
    pub use super::win::{acquire, installed, refresh, release, USER_REMAP};
}
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    use super::{CaptureLogic, CaptureStatus, FlowEdge};
    pub const REMOVED_DETAIL: &str = "The input capture was removed.";
    pub fn set_forwarding(_: bool) {}
    pub fn begin_forwarding(_: uuid::Uuid, _: &str, _: std::time::Instant) -> Result<bool, String> {
        Err(super::UNSUPPORTED.into())
    }
    pub fn heartbeat() {}
    pub fn place_cursor(_: &str, _: FlowEdge, _: f64) {}
    pub fn with_logic<R>(_: impl FnOnce(&mut CaptureLogic) -> R) -> Option<R> {
        None
    }
    pub fn take_moves() -> (i32, i32) {
        super::MOVES.take()
    }
    pub fn bring_shortcut_keys_home() {}
    pub fn reinstall() {}
    pub fn capture_status() -> Option<CaptureStatus> {
        None
    }
}

#[cfg(target_os = "windows")]
mod win {
    use super::{
        ll_key, x_button_index, Bounds, CaptureLogic, CaptureStatus, Captured, FlowEdge,
        HookHealth, RawEvent, Verdict, EDGE_INSET_PX,
    };
    use crate::screen::{self, Layout};
    use std::{
        sync::{
            atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
            Mutex, OnceLock,
        },
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc::UnboundedSender;
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
            WindowsAndMessaging::*,
        },
    };

    struct HookCtx {
        logic: CaptureLogic,
        tx: UnboundedSender<Captured>,
        layout: Layout,
    }
    static CTX: Mutex<Option<HookCtx>> = Mutex::new(None);
    static FORWARDING: AtomicBool = AtomicBool::new(false);
    static HEARTBEAT: AtomicU64 = AtomicU64::new(0);
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    static EVENTS: AtomicU32 = AtomicU32::new(0);
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    static REINSTALLS: AtomicU32 = AtomicU32::new(0);
    static LAST_REINSTALL_MS: AtomicU64 = AtomicU64::new(0);
    static REASON: AtomicU8 = AtomicU8::new(0);
    static THREAD_ID: AtomicU32 = AtomicU32::new(0);
    /// Whether the hook thread should hook the mouse. Flow always needs it,
    /// remapping only while a profile maps a mouse button, so keyboard-only
    /// remapping leaves every mouse move alone. Written under `RUNNING`.
    static WANT_MOUSE: AtomicBool = AtomicBool::new(false);
    /// The caller waiting for the hook thread to add the mouse hook.
    static MOUSE_ADDED: Mutex<Option<std::sync::mpsc::SyncSender<bool>>> = Mutex::new(None);
    /// Whether the mouse hook is installed. Written by the hook thread.
    static MOUSE_HOOKED: AtomicBool = AtomicBool::new(false);
    const REASON_REMOVED: u8 = 1;
    const REASON_REPAIR: u8 = 2;
    pub const REMOVED_DETAIL: &str = "Windows removed the low-level input hooks.";
    const WM_REPAIR: u32 = WM_APP + 1;
    /// Asks the hook thread to add or remove the mouse hook to match `WANT_MOUSE`.
    const WM_UPDATE_HOOKS: u32 = WM_APP + 2;
    const TIMER_MS: u32 = 500;
    const LAYOUT_REFRESH: Duration = Duration::from_secs(5);
    const STALE: Duration = Duration::from_secs(2);

    fn now_ms() -> u64 {
        EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
    }
    pub fn heartbeat() {
        HEARTBEAT.store(now_ms(), Ordering::Relaxed);
    }
    #[cfg(test)]
    pub fn heartbeat_age_ms() -> u64 {
        now_ms().saturating_sub(HEARTBEAT.load(Ordering::Relaxed))
    }
    static HIRES_TIMER: AtomicBool = AtomicBool::new(false);
    pub fn set_forwarding(value: bool) {
        FORWARDING.store(value, Ordering::SeqCst);
        // Paced motion from a fast mouse waits for a 1 ms timer step.
        if HIRES_TIMER.swap(value, Ordering::SeqCst) != value {
            unsafe {
                if value {
                    windows_sys::Win32::Media::timeBeginPeriod(1);
                } else {
                    windows_sys::Win32::Media::timeEndPeriod(1);
                }
            }
        }
    }
    pub fn with_logic<R>(f: impl FnOnce(&mut CaptureLogic) -> R) -> Option<R> {
        let mut guard = CTX.lock().ok()?;
        guard.as_mut().map(|ctx| f(&mut ctx.logic))
    }
    pub fn take_moves() -> (i32, i32) {
        super::MOVES.take()
    }
    fn send(message: Captured) {
        if let Ok(guard) = CTX.lock() {
            if let Some(ctx) = guard.as_ref() {
                let _ = ctx.tx.send(message);
            }
        }
    }
    fn current_layout() -> Option<Layout> {
        screen::win::layout().or_else(|| {
            let [x, y, cx, cy, _] = screen::win::signature();
            Bounds::new(x, y, cx, cy).map(Layout::single)
        })
    }
    const MODIFIER_VKS: [(u32, i32); 8] = [
        (0x2A, 0xA0),
        (0x36, 0xA1),
        (0x1D, 0xA2),
        (0x11D, 0xA3),
        (0x38, 0xA4),
        (0x138, 0xA5),
        (0x15B, 0x5B),
        (0x15C, 0x5C),
    ];
    fn vk_down(vk: i32) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        (unsafe { GetAsyncKeyState(vk) }) as u16 & 0x8000 != 0
    }
    fn modifiers_down() -> impl Iterator<Item = u32> {
        MODIFIER_VKS
            .into_iter()
            .filter(|(_, vk)| vk_down(*vk))
            .map(|(id, _)| id)
    }
    /// Whether this modifier is still physically down as far as the system can
    /// tell. A press swallowed by remapping never reaches the key state, so
    /// it counts as down while remapping holds it. Unknown ids count as down.
    fn modifier_down(id: u32) -> bool {
        MODIFIER_VKS
            .iter()
            .find(|(known, _)| *known == id)
            .is_none_or(|(_, vk)| vk_down(*vk))
            || crate::remap::holds_key(id)
    }
    fn cursor_captured(layout: &Layout) -> bool {
        let bounds = layout.virtual_bounds();
        unsafe {
            let mut clip = std::mem::zeroed();
            let mut info: CURSORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
            GetClipCursor(&mut clip) == 0
                || clip.left > bounds.left
                || clip.top > bounds.top
                || clip.right <= bounds.right
                || clip.bottom <= bounds.bottom
                || GetCursorInfo(&mut info) == 0
                || info.flags & CURSOR_SHOWING == 0
        }
    }
    pub fn begin_forwarding(session: uuid::Uuid, peer: &str, at: Instant) -> Result<bool, String> {
        screen::win::dpi_aware();
        let unavailable = "Windows input capture is unavailable.";
        let anchor = {
            let guard = CTX.lock().map_err(|_| unavailable)?;
            let ctx = guard.as_ref().filter(|_| installed()).ok_or(unavailable)?;
            if cursor_captured(&ctx.layout)
                || !ctx
                    .logic
                    .still_at_crossing(peer, at, &ctx.layout, screen::win::cursor())
            {
                return Ok(false);
            }
            ctx.layout.monitor_for((0, 0)).center()
        };
        // The hook must be able to service a cursor event during SetCursorPos.
        if !screen::win::set_cursor(anchor) {
            return Err("Windows could not reposition the local pointer for Flow.".into());
        }
        let mut guard = CTX.lock().map_err(|_| unavailable)?;
        let ctx = guard.as_mut().filter(|_| installed()).ok_or(unavailable)?;
        take_moves();
        ctx.logic.start_forwarding(anchor);
        ctx.logic.sync_local_modifiers(modifier_down);
        ctx.logic.adopt_local_keys(modifiers_down());
        ctx.logic.session = Some(session);
        heartbeat();
        set_forwarding(true);
        Ok(true)
    }
    pub fn place_cursor(peer: &str, edge: FlowEdge, entry: f64) {
        let point = CTX.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .map(|ctx| ctx.layout.entry_point(edge, entry, EDGE_INSET_PX))
        });
        if let Some(point) = point {
            if screen::win::set_cursor(point) {
                with_logic(|logic| logic.rearm_after_return(peer, point));
            }
        }
    }
    /// Presses Ctrl and Shift here if they are still held after the visit.
    /// The hooks answer every injected key, so no lock may be held.
    pub fn bring_shortcut_keys_home() {
        let keys =
            with_logic(|logic| logic.take_shortcut_keys_home(|id| !crate::remap::changes_key(id)));
        for id in keys.unwrap_or_default() {
            crate::remap::send_key(id, true);
            // Released before the press got here: nobody else will lift it.
            if with_logic(|logic| logic.keys.held(id)) != Some(true) {
                crate::remap::send_key(id, false);
            }
        }
    }
    pub fn reinstall() {
        let thread = THREAD_ID.load(Ordering::SeqCst);
        if thread != 0 {
            unsafe { PostThreadMessageW(thread, WM_REPAIR, 0, 0) };
        }
    }
    pub fn capture_status() -> Option<CaptureStatus> {
        if THREAD_ID.load(Ordering::SeqCst) == 0 {
            return None;
        }
        let last = LAST_REINSTALL_MS.load(Ordering::Relaxed);
        Some(CaptureStatus {
            installed: INSTALLED.load(Ordering::SeqCst),
            reinstalls: REINSTALLS.load(Ordering::Relaxed),
            last_reinstall_ago_ms: (last > 0).then(|| now_ms().saturating_sub(last)),
            reason: match REASON.load(Ordering::Relaxed) {
                REASON_REMOVED => Some("removed"),
                REASON_REPAIR => Some("repair"),
                _ => None,
            },
        })
    }

    fn handle(event: RawEvent, injected: bool) -> bool {
        EVENTS.fetch_add(1, Ordering::Relaxed);
        let Ok(mut guard) = CTX.lock() else {
            return false;
        };
        let Some(ctx) = guard.as_mut() else {
            return false;
        };
        // Read the mode after acquiring the context. A return can change it
        // while a callback is waiting for begin/end_forwarding's context lock.
        let forwarding = release_stale_capture(ctx);
        let HookCtx { logic, tx, layout } = ctx;
        let event = match event {
            // The verdict for our own injected motion never depends on it.
            RawEvent::Move { .. } if injected => event,
            RawEvent::Move { x, y, from } if forwarding => {
                // The actual Windows cursor can drift from the parked point (DPI,
                // a touchpad or an application warp). Forward only this report's delta.
                let from = from.or_else(screen::win::cursor);
                let origin = from.unwrap_or(logic.anchor);
                RawEvent::Move {
                    x: logic.anchor.0.saturating_add(x.saturating_sub(origin.0)),
                    y: logic.anchor.1.saturating_add(y.saturating_sub(origin.1)),
                    from,
                }
            }
            RawEvent::Move { x, y, from } => {
                if logic.arms.is_empty() {
                    return false;
                }
                // A confined or hidden cursor only matters where a switch can
                // happen. begin_forwarding checks it again before a visit.
                if logic.near_edge(layout, (x, y)) && cursor_captured(layout) {
                    for arm in &mut logic.arms {
                        arm.tracker.disarm_until_leave();
                    }
                    return false;
                }
                // The edge tracker reads the cursor only for an off-layout report.
                let from = from.or_else(|| {
                    (layout.clamp((x, y)) != (x, y))
                        .then(screen::win::cursor)
                        .flatten()
                });
                RawEvent::Move { x, y, from }
            }
            other => other,
        };
        if !injected && logic.needs_modifier_sync(&event, forwarding) {
            logic.sync_local_modifiers(modifier_down);
        }
        let (verdict, output) = logic.handle(event, injected, forwarding, layout, Instant::now());
        match output {
            Some(Captured::Move { dx, dy }) => {
                if super::MOVES.push(dx, dy) {
                    let _ = tx.send(Captured::MovesPending);
                }
            }
            Some(Captured::Emergency) => {
                set_forwarding(false);
                let _ = tx.send(Captured::Emergency);
            }
            Some(Captured::Event(event)) => {
                if let Some(session) = logic.session {
                    for event in logic.take_chord() {
                        let _ = tx.send(Captured::Forwarded {
                            session,
                            event,
                            caps_lock: None,
                        });
                    }
                    let caps_lock = match &event {
                        crate::model::InputEvent::Key { key, down: true }
                            if !logic.sent_caps_lock || key == "CapsLock" =>
                        {
                            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                                GetKeyState, VK_CAPITAL,
                            };
                            // The low-level hook runs before Windows updates the toggle bit.
                            logic.sent_caps_lock = true;
                            Some(unsafe { GetKeyState(VK_CAPITAL.into()) } & 1 != 0)
                        }
                        _ => None,
                    };
                    let _ = tx.send(Captured::Forwarded {
                        session,
                        event,
                        caps_lock,
                    });
                }
            }
            Some(other) => {
                let _ = tx.send(other);
            }
            None => {}
        }
        verdict == Verdict::Swallow
    }

    fn release_stale_capture(ctx: &HookCtx) -> bool {
        let forwarding = FORWARDING.load(Ordering::SeqCst);
        if forwarding
            && now_ms().saturating_sub(HEARTBEAT.load(Ordering::Relaxed)) > STALE.as_millis() as u64
        {
            set_forwarding(false);
            let _ = ctx.tx.send(Captured::CaptureStale {
                session: ctx.logic.session,
            });
            return false;
        }
        forwarding
    }

    unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam != 0 {
            let info = &*(lparam as *const MSLLHOOKSTRUCT);
            let injected = info.flags & LLMHF_INJECTED != 0;
            let wheel = ((info.mouseData >> 16) as u16 as i16) as i32;
            let event = match wparam as u32 {
                WM_MOUSEMOVE => Some(RawEvent::Move {
                    x: info.pt.x,
                    y: info.pt.y,
                    // Forwarding corrects drift from the cursor before this
                    // report. Local reports read it later, only when needed.
                    from: (!injected && FORWARDING.load(Ordering::SeqCst))
                        .then(screen::win::cursor)
                        .flatten(),
                }),
                WM_LBUTTONDOWN | WM_LBUTTONUP => Some(RawEvent::Button {
                    index: 0,
                    down: wparam as u32 == WM_LBUTTONDOWN,
                }),
                WM_MBUTTONDOWN | WM_MBUTTONUP => Some(RawEvent::Button {
                    index: 1,
                    down: wparam as u32 == WM_MBUTTONDOWN,
                }),
                WM_RBUTTONDOWN | WM_RBUTTONUP => Some(RawEvent::Button {
                    index: 2,
                    down: wparam as u32 == WM_RBUTTONDOWN,
                }),
                WM_XBUTTONDOWN | WM_XBUTTONUP => Some(RawEvent::Button {
                    index: x_button_index(info.mouseData),
                    down: wparam as u32 == WM_XBUTTONDOWN,
                }),
                WM_MOUSEWHEEL => Some(RawEvent::Wheel {
                    delta: wheel,
                    horizontal: false,
                }),
                WM_MOUSEHWHEEL => Some(RawEvent::Wheel {
                    delta: wheel,
                    horizontal: true,
                }),
                _ => None,
            };
            if let Some(event) = event {
                let flow = handle(event, injected);
                let remap = !injected && remap_mouse(wparam as u32, info.mouseData);
                if flow || remap {
                    return 1;
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }
    fn remap_mouse(message: u32, data: u32) -> bool {
        use crate::remap::MouseButton;
        let (button, down) = match message {
            WM_MBUTTONDOWN | WM_MBUTTONUP => (MouseButton::Middle, message == WM_MBUTTONDOWN),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                let button = match (data >> 16) as u16 {
                    XBUTTON1 => MouseButton::Back,
                    XBUTTON2 => MouseButton::Forward,
                    _ => return false,
                };
                (button, message == WM_XBUTTONDOWN)
            }
            _ => return false,
        };
        crate::remap::hook_mouse(button, down, FORWARDING.load(Ordering::SeqCst))
    }
    unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && lparam != 0 {
            let info = &*(lparam as *const KBDLLHOOKSTRUCT);
            let message = wparam as u32;
            if matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP) {
                let (scan, extended) = ll_key(info.scanCode, info.flags & LLKHF_EXTENDED != 0);
                let down = info.flags & LLKHF_UP == 0;
                let injected = info.flags & LLKHF_INJECTED != 0;
                let event = RawEvent::Key {
                    scan,
                    extended,
                    down,
                };
                let flow = handle(event, injected);
                let remap = !injected
                    && crate::remap::hook_key(
                        scan,
                        extended,
                        down,
                        FORWARDING.load(Ordering::SeqCst),
                    );
                if flow || remap {
                    return 1;
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    /// The secure desktop (Ctrl+Alt+Del, UAC) and the lock screen take the
    /// releases of keys pressed here, so the hooks never see them.
    unsafe extern "system" fn desktop_proc(
        _: HWINEVENTHOOK,
        _: u32,
        _: HWND,
        _: i32,
        _: i32,
        _: u32,
        _: u32,
    ) {
        if let Some(ctx) = CTX.lock().ok().as_deref_mut().and_then(Option::as_mut) {
            // The keys that opened it are down on the peer, and only the end
            // of the visit releases them there.
            if FORWARDING.load(Ordering::SeqCst) {
                set_forwarding(false);
                let _ = ctx.tx.send(Captured::DesktopSwitched {
                    session: ctx.logic.session,
                });
            }
            ctx.logic.forget_input();
        }
        crate::remap::desktop_switched();
    }
    unsafe fn install_desktop_hook() -> HWINEVENTHOOK {
        SetWinEventHook(
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_DESKTOPSWITCH,
            std::ptr::null_mut(),
            Some(desktop_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    }

    struct Hooks {
        /// Null while only the keyboard hook is wanted.
        mouse: HHOOK,
        keyboard: HHOOK,
    }
    impl Hooks {
        fn has_mouse(&self) -> bool {
            !self.mouse.is_null()
        }
        /// Adds or removes the mouse hook. Returns false if it could not be added.
        unsafe fn set_mouse(&mut self, wanted: bool) -> bool {
            if wanted == self.has_mouse() {
                return true;
            }
            if wanted {
                let module = GetModuleHandleW(std::ptr::null());
                let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
                if mouse.is_null() {
                    return false;
                }
                self.mouse = mouse;
            } else {
                UnhookWindowsHookEx(self.mouse);
                self.mouse = std::ptr::null_mut();
            }
            MOUSE_HOOKED.store(wanted, Ordering::SeqCst);
            true
        }
    }
    /// Installs the keyboard hook, and the mouse hook if `mouse`. All or nothing.
    unsafe fn install(mouse: bool) -> Option<Hooks> {
        let module = GetModuleHandleW(std::ptr::null());
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0);
        if keyboard.is_null() {
            return None;
        }
        let mut hooks = Hooks {
            mouse: std::ptr::null_mut(),
            keyboard,
        };
        if !hooks.set_mouse(mouse) {
            uninstall(hooks);
            return None;
        }
        Some(hooks)
    }
    unsafe fn uninstall(hooks: Hooks) {
        if hooks.has_mouse() {
            UnhookWindowsHookEx(hooks.mouse);
            MOUSE_HOOKED.store(false, Ordering::SeqCst);
        }
        UnhookWindowsHookEx(hooks.keyboard);
    }
    unsafe fn reinstall_hooks(hooks: &mut Option<Hooks>, reason: u8) {
        let removed = reason == REASON_REMOVED;
        INSTALLED.store(false, Ordering::SeqCst);
        let session = with_logic(|logic| {
            if removed {
                set_forwarding(false);
            }
            logic.session
        })
        .flatten();
        if let Some(old) = hooks.take() {
            uninstall(old);
        }
        if removed {
            // The keyboard hook may have missed the release of a key that
            // remapping holds down, so let go of everything it holds.
            crate::remap::release_held();
        }
        match install(WANT_MOUSE.load(Ordering::SeqCst)) {
            Some(new) => {
                *hooks = Some(new);
                INSTALLED.store(true, Ordering::SeqCst);
                REINSTALLS.fetch_add(1, Ordering::Relaxed);
                LAST_REINSTALL_MS.store(now_ms().max(1), Ordering::Relaxed);
                REASON.store(reason, Ordering::Relaxed);
                send(Captured::HookReinstalled { removed, session });
            }
            None => {
                set_forwarding(false);
                send(Captured::HookFailed { session });
            }
        }
    }
    fn refresh_layout() {
        // Only Flow reads the layout, and HookThread::start reads a fresh one.
        if !CTX.lock().is_ok_and(|ctx| ctx.is_some()) {
            return;
        }
        if let Some(layout) = current_layout() {
            if let Ok(mut guard) = CTX.lock() {
                if let Some(ctx) = guard.as_mut() {
                    ctx.layout = layout;
                }
            }
        }
    }

    pub const USER_FLOW: u8 = 1;
    pub const USER_REMAP: u8 = 2;
    struct Running {
        users: u8,
        thread_id: u32,
        handle: Option<std::thread::JoinHandle<()>>,
        /// Whether the hook thread has, or was told to drop, the mouse hook.
        mouse: bool,
    }
    static RUNNING: Mutex<Running> = Mutex::new(Running {
        users: 0,
        thread_id: 0,
        handle: None,
        mouse: false,
    });
    fn running() -> std::sync::MutexGuard<'static, Running> {
        RUNNING.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn mouse_added() -> std::sync::MutexGuard<'static, Option<std::sync::mpsc::SyncSender<bool>>> {
        MOUSE_ADDED.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn installed() -> bool {
        INSTALLED.load(Ordering::SeqCst)
    }
    /// Flow always reads the mouse; remapping only for a mouse mapping.
    fn wants_mouse(users: u8) -> bool {
        users & USER_FLOW != 0 || (users & USER_REMAP != 0 && crate::remap::needs_mouse())
    }
    fn thread_running(running: &Running) -> bool {
        running.handle.as_ref().is_some_and(|h| !h.is_finished())
    }
    pub fn acquire(user: u8) -> Result<(), String> {
        let mut running = running();
        let users = running.users | user;
        let mouse = wants_mouse(users);
        if thread_running(&running) {
            set_mouse(&mut running, mouse)?;
        } else {
            if let Some(old) = running.handle.take() {
                let _ = old.join();
            }
            WANT_MOUSE.store(mouse, Ordering::SeqCst);
            let (handle, thread_id) = spawn()?;
            running.handle = Some(handle);
            running.thread_id = thread_id;
            running.mouse = mouse;
        }
        running.users = users;
        Ok(())
    }
    pub fn release(user: u8) {
        let mut running = running();
        running.users &= !user;
        if running.users != 0 {
            // Only ever drops the mouse hook here, which does not wait.
            if thread_running(&running) && !wants_mouse(running.users) {
                let _ = set_mouse(&mut running, false);
            }
            return;
        }
        if let Some(handle) = running.handle.take() {
            unsafe { PostThreadMessageW(running.thread_id, WM_QUIT, 0, 0) };
            let _ = handle.join();
        }
        running.thread_id = 0;
        running.mouse = false;
    }
    /// Adds or drops the mouse hook after remapping's mouse mappings changed.
    pub fn refresh() -> Result<(), String> {
        let mut running = running();
        if !thread_running(&running) {
            return Ok(());
        }
        let mouse = wants_mouse(running.users);
        set_mouse(&mut running, mouse)
    }
    /// Has the hook thread add or drop the mouse hook: a hook belongs to the
    /// thread that installed it. Dropping is posted without waiting, so a stop
    /// never blocks on the hook thread. Adding waits for the answer, so the
    /// caller learns when the mouse cannot be captured.
    fn set_mouse(running: &mut Running, mouse: bool) -> Result<(), String> {
        if running.mouse == mouse {
            return Ok(());
        }
        let post = |thread| unsafe { PostThreadMessageW(thread, WM_UPDATE_HOOKS, 0, 0) != 0 };
        WANT_MOUSE.store(mouse, Ordering::SeqCst);
        if !mouse {
            running.mouse = false;
            post(running.thread_id);
            return Ok(());
        }
        let (done, added) = std::sync::mpsc::sync_channel(1);
        *mouse_added() = Some(done);
        let posted = post(running.thread_id);
        if posted && added.recv_timeout(Duration::from_secs(3)) == Ok(true) {
            running.mouse = true;
            return Ok(());
        }
        mouse_added().take();
        // A late answer must not leave a hook nobody asked for.
        WANT_MOUSE.store(false, Ordering::SeqCst);
        if posted {
            post(running.thread_id);
        }
        Err("Could not install the global mouse capture.".into())
    }

    /// Keyboard input that reached the system, read from the async key state.
    /// Every key passes the keyboard hook before it gets there, and a key the
    /// hook swallows never does, so a change here while the hook saw nothing
    /// means Windows removed the hook. Unlike "any input happened", this
    /// leaves out mouse buttons and the wheel, which no hook sees while only
    /// the keyboard is hooked.
    struct KeyActivity {
        down: [bool; 256],
    }
    impl KeyActivity {
        fn new() -> Self {
            let mut keys = Self { down: [false; 256] };
            keys.poll();
            keys
        }
        /// Whether a key was pressed or changed state since the last poll.
        fn poll(&mut self) -> bool {
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
            // 0x01, 0x02 and 0x04-0x06 are mouse buttons.
            let keys = (0x03..0xFF).filter(|vk| !(0x04..=0x06).contains(vk));
            let mut seen = false;
            for vk in keys {
                let state = unsafe { GetAsyncKeyState(vk as i32) } as u16;
                let down = state & 0x8000 != 0;
                // Bit 0 marks a press since the previous read. Another process
                // reading first can clear it, which only delays detection.
                seen |= state & 1 != 0 || down != self.down[vk];
                self.down[vk] = down;
            }
            seen
        }
    }

    fn spawn() -> Result<(std::thread::JoinHandle<()>, u32), String> {
        let (ready, wait) = std::sync::mpsc::sync_channel(0);
        let handle = std::thread::Builder::new()
            .name("traplink-input-hooks".into())
            .spawn(move || unsafe {
                screen::win::dpi_aware();
                let mut msg: MSG = std::mem::zeroed();
                PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
                let mut hooks = install(WANT_MOUSE.load(Ordering::SeqCst));
                if hooks.is_none() {
                    let _ = ready.send(Err(
                        "Could not install the global mouse and keyboard capture.".to_string(),
                    ));
                    return;
                }
                let id = GetCurrentThreadId();
                if ready.send(Ok(id)).is_err() {
                    if let Some(hooks) = hooks.take() {
                        uninstall(hooks);
                    }
                    return;
                }
                INSTALLED.store(true, Ordering::SeqCst);
                THREAD_ID.store(id, Ordering::SeqCst);
                let foreground = crate::remap::platform::install_foreground_hook();
                let desktop = install_desktop_hook();
                let timer = SetTimer(std::ptr::null_mut(), 0, TIMER_MS, None);
                let mut health = HookHealth::default();
                let mut last_cursor = screen::win::cursor();
                let mut keys = KeyActivity::new();
                let mut signature = screen::win::signature();
                let mut layout_at = Instant::now();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    match msg.message {
                        WM_TIMER => {
                            if let Ok(guard) = CTX.lock() {
                                if let Some(ctx) = guard.as_ref() {
                                    release_stale_capture(ctx);
                                }
                            }
                            let now = Instant::now();
                            let current = screen::win::signature();
                            if current != signature
                                || now.saturating_duration_since(layout_at) >= LAYOUT_REFRESH
                            {
                                signature = current;
                                layout_at = now;
                                refresh_layout();
                            }
                            let cursor = screen::win::cursor();
                            let moved = cursor.is_some() && cursor != last_cursor;
                            last_cursor = cursor;
                            let mouse = hooks.as_ref().map_or_else(
                                || WANT_MOUSE.load(Ordering::SeqCst),
                                Hooks::has_mouse,
                            );
                            // Without the mouse hook, cursor motion says nothing
                            // about the keyboard hook. Read the keys before the
                            // count: a key's hook call comes before its state.
                            let input_seen = if mouse { moved } else { keys.poll() };
                            let events = EVENTS.swap(0, Ordering::Relaxed);
                            if health.observe(input_seen, events, now) {
                                reinstall_hooks(&mut hooks, REASON_REMOVED);
                            }
                            crate::remap::refresh_foreground(false);
                        }
                        WM_REPAIR => {
                            refresh_layout();
                            reinstall_hooks(&mut hooks, REASON_REPAIR);
                            health = HookHealth::default();
                        }
                        WM_UPDATE_HOOKS => {
                            let wanted = WANT_MOUSE.load(Ordering::SeqCst);
                            let added = match hooks.as_mut() {
                                Some(current) => {
                                    let had = current.has_mouse();
                                    let done = current.set_mouse(wanted);
                                    if current.has_mouse() != had {
                                        // The health check now watches other input.
                                        health = HookHealth::default();
                                        keys.poll();
                                        EVENTS.store(0, Ordering::Relaxed);
                                    }
                                    done
                                }
                                // The health check reinstalls missing hooks.
                                None => false,
                            };
                            if let Some(done) = mouse_added().take() {
                                let _ = done.try_send(added);
                            }
                        }
                        _ => {
                            DispatchMessageW(&msg);
                        }
                    }
                }
                KillTimer(std::ptr::null_mut(), timer);
                crate::remap::platform::remove_foreground_hook(foreground);
                if !desktop.is_null() {
                    UnhookWinEvent(desktop);
                }
                set_forwarding(false);
                if let Some(hooks) = hooks.take() {
                    uninstall(hooks);
                }
                INSTALLED.store(false, Ordering::SeqCst);
                let _ = THREAD_ID.compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst);
            })
            .map_err(|_| "Could not start mouse and keyboard capture.".to_string())?;
        match wait
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "Mouse and keyboard capture did not respond.".to_string())
            .and_then(|r| r)
        {
            Ok(thread_id) => Ok((handle, thread_id)),
            Err(error) => {
                if handle.is_finished() {
                    let _ = handle.join();
                }
                Err(error)
            }
        }
    }

    pub struct HookThread;
    impl HookThread {
        pub fn start(tx: UnboundedSender<Captured>) -> Result<Self, String> {
            let layout =
                current_layout().ok_or_else(|| "Could not read the display layout.".to_string())?;
            *CTX.lock().map_err(|_| "Flow lock unavailable.")? = Some(HookCtx {
                logic: CaptureLogic::default(),
                tx,
                layout,
            });
            set_forwarding(false);
            take_moves();
            REINSTALLS.store(0, Ordering::Relaxed);
            LAST_REINSTALL_MS.store(0, Ordering::Relaxed);
            REASON.store(0, Ordering::Relaxed);
            if let Err(error) = acquire(USER_FLOW) {
                if let Ok(mut ctx) = CTX.lock() {
                    *ctx = None;
                }
                return Err(error);
            }
            Ok(Self)
        }
        pub fn stop(&self) {
            set_forwarding(false);
            if let Ok(mut ctx) = CTX.lock() {
                *ctx = None;
            }
            release(USER_FLOW);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn mouse_hooked_soon(expected: bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(2);
            while MOUSE_HOOKED.load(Ordering::SeqCst) != expected && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            MOUSE_HOOKED.load(Ordering::SeqCst) == expected
        }

        /// Ctrl went down on the peer and is still held when the pointer
        /// comes back. Current peers return through `returned`, only those
        /// before protocol 4 through the controller and `end`.
        #[tokio::test]
        async fn ctrl_comes_home_from_every_peer() {
            use crate::flow::{returned, SwitchEvent};
            let ctrl_here = |scoped: bool| async move {
                let directory = tempfile::tempdir().unwrap();
                let core = crate::state::Core::for_test(directory.path().to_path_buf(), 48372);
                let (tx, _captured) = tokio::sync::mpsc::unbounded_channel();
                *CTX.lock().unwrap() = Some(HookCtx {
                    logic: CaptureLogic::default(),
                    tx,
                    layout: current_layout().unwrap(),
                });
                let (outgoing, _packets) = tokio::sync::mpsc::channel(8);
                let (cancel, _) = tokio::sync::watch::channel(false);
                let link = crate::network::Session::new(outgoing, cancel, uuid::Uuid::new_v4());
                let token = {
                    let mut state = core.input.lock().unwrap();
                    let token = state
                        .flow
                        .begin_switch("peer", FlowEdge::Left, Instant::now(), link.into())
                        .unwrap();
                    state.sending_to = Some("peer".into());
                    assert!(state.flow.switch.apply(SwitchEvent::Started {
                        peer: "peer".into(),
                        ok: true,
                    }));
                    token
                };
                with_logic(|logic| {
                    logic.start_forwarding((0, 0));
                    logic.session = Some(token);
                });
                set_forwarding(true);
                let ctrl = RawEvent::Key {
                    scan: 0x1D,
                    extended: false,
                    down: true,
                };
                heartbeat();
                assert!(handle(ctrl, false), "the peer gets Ctrl");
                if scoped {
                    assert!(returned(&core, "peer", Some(token), 0.5).unwrap());
                } else {
                    crate::flow::end(&core, "peer", token, Some(0.5), None).await;
                }
                let home = with_logic(|logic| logic.keys.local_down(0x1D)).unwrap();
                crate::remap::send_key(0x1D, false);
                *CTX.lock().unwrap() = None;
                home
            };
            assert!(ctrl_here(false).await, "peer before protocol 4");
            assert!(ctrl_here(true).await, "current peer");
        }

        /// Installs real low-level hooks (they pass every event on) and shares
        /// the hook thread with any test that arms Flow, so it runs only on
        /// request, alone: `cargo test the_mouse_hook_follows -- --ignored`.
        #[test]
        #[ignore = "installs system-wide input hooks"]
        fn the_mouse_hook_follows_who_needs_it() {
            assert!(
                !crate::remap::needs_mouse(),
                "no profile maps a mouse button"
            );
            acquire(USER_REMAP).unwrap();
            assert!(installed());
            assert!(mouse_hooked_soon(false), "keyboard-only remapping");
            acquire(USER_FLOW).unwrap();
            assert!(
                MOUSE_HOOKED.load(Ordering::SeqCst),
                "Flow waits for the mouse hook"
            );
            release(USER_FLOW);
            assert!(installed());
            assert!(mouse_hooked_soon(false), "dropped when Flow stops");
            assert!(refresh().is_ok());
            acquire(USER_FLOW).unwrap();
            assert!(MOUSE_HOOKED.load(Ordering::SeqCst));
            release(USER_REMAP);
            assert!(MOUSE_HOOKED.load(Ordering::SeqCst), "Flow keeps it");
            release(USER_FLOW);
            assert!(!installed());
            assert!(!MOUSE_HOOKED.load(Ordering::SeqCst));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::Wire;

    fn screen() -> Bounds {
        Bounds::new(0, 0, 1920, 1080).unwrap()
    }
    fn config(edge: FlowEdge, mode: FlowMode, delay: u64, block: bool) -> FlowConfig {
        FlowConfig::new(edge, mode, delay, block, false).unwrap()
    }

    #[test]
    fn dead_zone_requires_dwell_at_edge() {
        let mut tracker = EdgeTracker::new(config(FlowEdge::Right, FlowMode::Edge, 250, true));
        let t0 = Instant::now();
        assert_eq!(
            tracker.update((1000, 540), screen(), false, false, t0),
            None
        );
        assert_eq!(
            tracker.update((1919, 540), screen(), false, false, t0),
            None
        );
        let early = t0 + Duration::from_millis(200);
        assert_eq!(
            tracker.update((1919, 540), screen(), false, false, early),
            None
        );
        assert_eq!(
            tracker.update((1900, 540), screen(), false, false, early),
            None
        );
        let t1 = t0 + Duration::from_millis(300);
        assert_eq!(
            tracker.update((1919, 540), screen(), false, false, t1),
            None
        );
        let entry = tracker
            .update(
                (1919, 540),
                screen(),
                false,
                false,
                t1 + Duration::from_millis(250),
            )
            .unwrap();
        assert!((entry - 540.0 / 1079.0).abs() < 1e-9);
    }

    #[test]
    fn rearm_after_trigger_requires_leaving_edge() {
        let mut tracker = EdgeTracker::new(config(FlowEdge::Left, FlowMode::Edge, 0, true));
        let now = Instant::now();
        assert!(tracker
            .update((0, 10), screen(), false, false, now)
            .is_some());
        assert!(tracker
            .update((0, 10), screen(), false, false, now)
            .is_none());
        assert!(tracker
            .update((10, 10), screen(), false, false, now)
            .is_none());
        assert!(tracker
            .update((0, 10), screen(), false, false, now)
            .is_none());
        assert!(tracker
            .update((REARM_PX, 10), screen(), false, false, now)
            .is_none());
        assert!(tracker
            .update((0, 10), screen(), false, false, now)
            .is_some());
    }

    #[test]
    fn rapid_reversals_rearm_from_the_return_inset_on_every_edge() {
        let layout = Layout::single(screen());
        let now = Instant::now();
        for edge in [
            FlowEdge::Left,
            FlowEdge::Right,
            FlowEdge::Top,
            FlowEdge::Bottom,
        ] {
            let outward = match edge {
                FlowEdge::Left => (-1, 0),
                FlowEdge::Right => (1, 0),
                FlowEdge::Top => (0, -1),
                FlowEdge::Bottom => (0, 1),
            };
            for entry in [0.0, 0.5, 1.0] {
                let mut logic = armed_logic(edge);
                let point = layout.entry_point(edge, entry, EDGE_INSET_PX);
                for _ in 0..20 {
                    logic.start_forwarding(layout.virtual_bounds().center());
                    logic.end_forwarding("peer");
                    logic.rearm_after_return("peer", point);
                    let sample = |dx, dy| RawEvent::Move {
                        x: point.0 + dx,
                        y: point.1 + dy,
                        from: Some(point),
                    };
                    // Repositioning or sliding along the perpendicular edge
                    // must stay local, even when the return landed at a corner.
                    assert_eq!(
                        logic.handle(sample(0, 0), false, false, &layout, now).1,
                        None
                    );
                    let tangent = if outward.0 != 0 { (0, 1) } else { (1, 0) };
                    assert_eq!(
                        logic
                            .handle(sample(tangent.0, tangent.1), false, false, &layout, now)
                            .1,
                        None
                    );
                    let reversal = sample(4 * outward.0 + tangent.0, 4 * outward.1 + tangent.1);
                    assert!(
                        matches!(
                            logic.handle(reversal, false, false, &layout, now).1,
                            Some(Captured::EdgeHit { .. })
                        ),
                        "{edge:?} / {entry}"
                    );
                    assert_eq!(logic.handle(reversal, false, false, &layout, now).1, None);
                }
            }
        }
    }

    #[test]
    fn a_return_keeps_the_modifier_button_and_dwell_protections() {
        let now = Instant::now();
        let edge = FlowEdge::Left;
        let point = screen().point_on(edge, 0.5, EDGE_INSET_PX);
        let push = (-1, point.1);
        let mut tracker = EdgeTracker::new(config(edge, FlowMode::CtrlEdge, 250, true));
        tracker.rearm_after_return(point);
        assert_eq!(tracker.update(push, screen(), false, false, now), None);
        assert_eq!(tracker.update(push, screen(), true, true, now), None);
        assert!(tracker.update(push, screen(), false, true, now).is_some());

        let mut tracker = EdgeTracker::new(config(edge, FlowMode::Edge, 250, true));
        tracker.rearm_after_return(point);
        assert_eq!(tracker.update(push, screen(), false, false, now), None);
        assert_eq!(
            tracker.update(
                push,
                screen(),
                false,
                false,
                now + Duration::from_millis(249)
            ),
            None
        );
        assert!(tracker
            .update(
                push,
                screen(),
                false,
                false,
                now + Duration::from_millis(250)
            )
            .is_some());
    }

    #[test]
    fn a_pending_crossing_stays_on_its_original_exposed_display_edge() {
        let layout = Layout::new(vec![
            Bounds::new(0, 0, 200, 200).unwrap(),
            Bounds::new(200, 100, 200, 100).unwrap(),
        ])
        .unwrap();
        let mut logic = armed_logic(FlowEdge::Right);
        let now = Instant::now();
        let sample = |x, y, from| RawEvent::Move {
            x,
            y,
            from: Some(from),
        };
        assert!(matches!(
            logic
                .handle(sample(204, 0, (199, 0)), false, false, &layout, now)
                .1,
            Some(Captured::EdgeHit { .. })
        ));
        // Slipping a few pixels inward or sliding along the exposed edge
        // leaves the original crossing intact, including at its corner.
        assert!(logic.still_at_crossing("peer", now, &layout, Some((198, 0))));
        assert!(logic.still_at_crossing("peer", now, &layout, Some((199, 99))));
        assert!(!logic.still_at_crossing("peer", now, &layout, Some((174, 20))));
        assert!(!logic.still_at_crossing("peer", now, &layout, Some((199, 100))));
        assert!(!logic.still_at_crossing("peer", now, &layout, Some((399, 100))));

        logic.handle(sample(199, 100, (199, 99)), false, false, &layout, now);
        assert!(!logic.still_at_crossing("peer", now, &layout, Some((199, 20))));
        let next = now + Duration::from_millis(10);
        logic.handle(sample(203, 20, (199, 20)), false, false, &layout, next);
        assert!(!logic.still_at_crossing("peer", now, &layout, Some((199, 20))));
        assert!(logic.still_at_crossing("peer", next, &layout, Some((199, 20))));
        assert!(
            matches!(logic.after_retreat("peer", now), Some(Captured::EdgeHit { at, .. }) if at == next)
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn delayed_start_ack_respects_the_physical_cursor_and_releases_a_cancelled_receiver() {
        let layout = Layout::single(screen());
        for retreat in [true, false] {
            let (_directory, core, peer) = saved_fixture();
            {
                let mut data = core.data.lock().unwrap();
                data.settings.clipboard_enabled = true;
                data.peers[0].peer.permissions.clipboard = true;
            }
            let mode = FlowConfig {
                clipboard: true,
                ..config(FlowEdge::Right, FlowMode::Edge, 0, true)
            };
            let hit = Instant::now();
            let logic = Arc::new(std::sync::Mutex::new(armed_logic(mode.edge)));
            let sample = |x, y| RawEvent::Move {
                x,
                y,
                from: Some((1919, y)),
            };
            logic
                .lock()
                .unwrap()
                .handle(sample(1922, 540), false, false, &layout, hit);
            let (outgoing, mut packets) = tokio::sync::mpsc::channel(4);
            let (cancel, _) = tokio::sync::watch::channel(false);
            let link = Arc::new(Session::new(outgoing, cancel, Uuid::new_v4()));
            core.sessions
                .lock()
                .unwrap()
                .insert(peer.clone(), link.clone());
            let (notifications, _events) = unbounded_channel();
            let controller = Uuid::new_v4();
            let token = {
                let mut state = core.input.lock().unwrap();
                state.flow.controller = Some(Controller {
                    id: controller,
                    tx: notifications,
                    hook: platform::HookThread,
                });
                state.flow.peers.insert(peer.clone(), mode);
                state.sending_to = Some(peer.clone());
                state
                    .flow
                    .begin_switch(&peer, mode.edge, hit, link)
                    .unwrap()
            };
            let source = logic.clone();
            let source_layout = layout.clone();
            let pending = tokio::spawn(complete_start(
                core.clone(),
                controller,
                peer.clone(),
                token,
                mode,
                0.5,
                move |_, _, at| {
                    Ok(source
                        .lock()
                        .unwrap()
                        .still_at_crossing("peer", at, &source_layout, None))
                },
            ));
            let request = packets.recv().await.unwrap();
            assert!(
                matches!(request.message, Wire::FlowStart { session: Some(id), .. } if id == token)
            );
            let x = if retreat { 1800 } else { 1917 };
            logic.lock().unwrap().handle(
                sample(x, 535),
                false,
                false,
                &layout,
                hit + Duration::from_millis(30),
            );
            request.result.unwrap().send(Ok(())).unwrap();
            pending.await.unwrap();
            // The app that copies is slower than the pointer.
            let copied = crate::clipboard::Content::Text("copied late".into());
            core.clipboard.write(copied).await.unwrap();
            {
                let state = core.input.lock().unwrap();
                assert!(state.flow.last_error.is_none());
                assert_eq!(state.flow.last_handoff.is_none(), retreat);
                assert_eq!(state.busy(), !retreat);
                let on = (!retreat).then_some(peer.as_str());
                assert_eq!(state.flow.forwarding(), on);
            }
            if retreat {
                let stop = packets.try_recv().unwrap().message;
                assert!(
                    matches!(stop, Wire::Flow { session, packet: FlowPacket::Stop } if session == token)
                );
                // The pointer stayed, and so does the copy.
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(packets.try_recv().is_err());
            } else {
                assert!(packets.try_recv().is_err());
                let shared = tokio::time::timeout(Duration::from_secs(2), packets.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    matches!(shared.message, Wire::Clipboard { text, .. } if text == "copied late")
                );
            }
        }
    }

    #[test]
    fn a_late_return_from_the_same_peer_preserves_the_next_visit() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let now = Instant::now();
        let (outgoing, _rx) = tokio::sync::mpsc::channel(1);
        let (cancel, _) = tokio::sync::watch::channel(false);
        let link = Arc::new(Session::new(outgoing, cancel, Uuid::new_v4()));
        let start_visit = || {
            let mut state = core.input.lock().unwrap();
            let token = state
                .flow
                .begin_switch("peer", FlowEdge::Left, now, link.clone())
                .unwrap();
            state.sending_to = Some("peer".into());
            assert!(state.flow.switch.apply(SwitchEvent::Started {
                peer: "peer".into(),
                ok: true
            }));
            token
        };
        let first = start_visit();
        assert!(returned(&core, "peer", Some(first), 1.0).unwrap());
        let second = start_visit();
        assert_ne!(first, second);
        assert!(!returned(&core, "peer", None, 0.0).unwrap());
        assert!(!returned(&core, "peer", Some(first), 0.0).unwrap());
        assert!(!returned(&core, "other", Some(second), 0.0).unwrap());
        assert!(core
            .input
            .lock()
            .unwrap()
            .flow
            .matches_session("peer", second));
        assert!(returned(&core, "peer", Some(second), 0.5).unwrap());
        let state = core.input.lock().unwrap();
        assert_eq!(state.flow.switch_id(), None);
        assert!(!state.busy());
    }

    #[test]
    fn only_the_confirmed_visit_records_edge_to_capture_time() {
        let (outgoing, _rx) = tokio::sync::mpsc::channel(1);
        let (cancel, _) = tokio::sync::watch::channel(false);
        let link = Arc::new(Session::new(outgoing, cancel, Uuid::new_v4()));
        let mut flow = FlowState::default();
        let edge_hit = Instant::now();
        let previous = flow
            .begin_switch("peer", FlowEdge::Left, edge_hit, link.clone())
            .unwrap();
        assert!(flow.confirm_switch("peer", previous, edge_hit + Duration::from_millis(17)));
        assert_eq!(flow.last_handoff.as_ref().unwrap().elapsed_ms, 17);
        assert!(flow.switch.apply(SwitchEvent::Lost {
            peer: "peer".into()
        }));

        let next_hit = edge_hit + Duration::from_secs(1);
        let next = flow
            .begin_switch("peer", FlowEdge::Left, next_hit, link)
            .unwrap();
        assert!(!flow.confirm_switch("peer", previous, next_hit));
        assert!(!flow.confirm_switch("other", next, next_hit));
        assert_eq!(flow.last_handoff.as_ref().unwrap().elapsed_ms, 17);
        assert!(flow.confirm_switch("peer", next, next_hit + Duration::from_millis(3)));
        assert_eq!(
            flow.last_handoff,
            Some(FlowTiming {
                peer: "peer".into(),
                elapsed_ms: 3
            })
        );
        assert!(!flow.confirm_switch("peer", next, next_hit + Duration::from_secs(2)));
        assert_eq!(flow.last_handoff.as_ref().unwrap().elapsed_ms, 3);
    }

    #[test]
    fn mouse_button_blocks_switch_when_configured() {
        let now = Instant::now();
        let mut blocked = EdgeTracker::new(config(FlowEdge::Top, FlowMode::Edge, 0, true));
        assert!(blocked
            .update((50, 0), screen(), true, false, now)
            .is_none());
        assert!(blocked
            .update((50, 0), screen(), false, false, now)
            .is_some());
        let mut allowed = EdgeTracker::new(config(FlowEdge::Top, FlowMode::Edge, 0, false));
        assert!(allowed
            .update((50, 0), screen(), true, false, now)
            .is_some());
    }

    #[test]
    fn ctrl_mode_switches_only_with_ctrl() {
        let now = Instant::now();
        let mut tracker =
            EdgeTracker::new(config(FlowEdge::Bottom, FlowMode::CtrlEdge, 1000, true));
        assert!(tracker
            .update((5, 1079), screen(), false, false, now)
            .is_none());
        assert!(tracker
            .update(
                (5, 1079),
                screen(),
                false,
                false,
                now + Duration::from_secs(5)
            )
            .is_none());
        assert!(tracker
            .update(
                (5, 1079),
                screen(),
                false,
                true,
                now + Duration::from_secs(5)
            )
            .is_some());
    }

    #[test]
    fn delay_is_bounded() {
        assert!(FlowConfig::new(FlowEdge::Left, FlowMode::Edge, 1001, true, false).is_err());
        assert!(FlowConfig::new(FlowEdge::Left, FlowMode::Edge, 1000, true, false).is_ok());
    }

    #[test]
    fn negative_virtual_screen_edges() {
        let bounds = Bounds::new(-1280, -200, 3200, 1280).unwrap();
        let mut tracker = EdgeTracker::new(config(FlowEdge::Left, FlowMode::Edge, 0, true));
        assert!(tracker
            .update((-1279, 0), bounds, false, false, Instant::now())
            .is_none());
        assert_eq!(
            tracker.update((-1280, -200), bounds, false, false, Instant::now()),
            None
        );
        assert_eq!(
            tracker.update((-1280, -206), bounds, false, false, Instant::now()),
            None
        );
        assert_eq!(
            tracker.update((-1281, -200), bounds, false, false, Instant::now()),
            Some(0.0)
        );
        assert_eq!(bounds.point_on(FlowEdge::Right, 1.0, 2), (1917, 1079));
    }

    #[test]
    fn return_watch_requires_push_past_opposite_edge() {
        let mut watch = ReturnWatch::new(FlowEdge::Right);
        assert_eq!(watch.edge, FlowEdge::Left);
        let bounds = screen();
        let (target, ret) = watch.step((100, 300), -50, 0, bounds);
        assert_eq!((target, ret), ((50, 300), None));
        let (target, ret) = watch.step((2, 300), -4, 0, bounds);
        assert_eq!((target, ret), ((0, 300), None));
        let (_, ret) = watch.step((0, 300), -3, 0, bounds);
        assert!(ret.is_none(), "below the push threshold");
        let (_, ret) = watch.step((0, 300), -1, 0, bounds);
        assert!(ret.is_some());
        let mut watch = ReturnWatch::new(FlowEdge::Right);
        assert_eq!(watch.step((1919, 5), 500, 0, bounds).1, None);
        assert_eq!(watch.step((0, 0), 0, -500, bounds).1, None);
    }

    #[test]
    fn protocol_messages_parse_and_validate() {
        let start: Wire = serde_json::from_str(
            r#"{"kind":"flow_start","request":"r1","edge":"right","entry":0.25,"clipboard":false}"#,
        )
        .unwrap();
        assert!(matches!(
            start,
            Wire::FlowStart { edge: FlowEdge::Right, entry, clipboard: false, .. } if entry == 0.25
        ));
        assert!(serde_json::from_str::<Wire>(
            r#"{"kind":"flow_start","request":"r1","edge":"diagonal","entry":0.25,"clipboard":false}"#
        )
        .is_err());
        let back: Wire = serde_json::from_str(r#"{"kind":"flow_return","entry":1.5}"#).unwrap();
        let Wire::FlowReturn { entry } = back else {
            panic!("wrong variant")
        };
        assert!(validate_entry(entry).is_err());
        assert!(validate_entry(f64::NAN).is_err());
        assert!(validate_entry(0.0).is_ok() && validate_entry(1.0).is_ok());
        let delta: InputEvent =
            serde_json::from_str(r#"{"type":"move_by","dx":5,"dy":-3}"#).unwrap();
        assert!(crate::input::validate(&delta).is_ok());
        assert!(crate::input::validate(&InputEvent::MoveBy {
            dx: MAX_DELTA + 1,
            dy: 0
        })
        .is_err());
    }

    #[test]
    fn scan_codes_map_to_physical_codes() {
        assert_eq!(scan_code(0x1E, false), Some("KeyA"));
        assert_eq!(scan_code(0x10, false), Some("KeyQ"));
        assert_eq!(scan_code(0x0B, false), Some("Digit0"));
        assert_eq!(scan_code(0x1C, true), Some("NumpadEnter"));
        assert_eq!(scan_code(0x4B, true), Some("ArrowLeft"));
        assert_eq!(scan_code(0x4B, false), Some("Numpad4"));
        assert_eq!(scan_code(0x45, false), None);
        for scan in 0..=0xFF {
            for extended in [false, true] {
                if let Some(code) = scan_code(scan, extended) {
                    let event = InputEvent::Key {
                        key: code.into(),
                        down: true,
                    };
                    let typeable = !(cfg!(target_os = "macos")
                        && ["ContextMenu", "PrintScreen"].contains(&code));
                    assert_eq!(crate::input::validate(&event).is_ok(), typeable, "{code}");
                }
            }
        }
    }

    fn armed_logic(edge: FlowEdge) -> CaptureLogic {
        let mut logic = CaptureLogic::default();
        logic.set_arm("peer", config(edge, FlowMode::Edge, 0, true));
        logic
    }

    #[test]
    fn capture_switches_forwards_and_swallows() {
        let mut logic = armed_logic(FlowEdge::Right);
        let now = Instant::now();
        let s = &Layout::single(screen());
        assert_eq!(
            logic.handle(
                RawEvent::Move {
                    x: 1919,
                    y: 0,
                    from: None
                },
                true,
                false,
                s,
                now
            ),
            (Verdict::Pass, None)
        );
        let (verdict, out) = logic.handle(
            RawEvent::Move {
                x: 1921,
                y: 0,
                from: None,
            },
            false,
            false,
            s,
            now,
        );
        assert_eq!(verdict, Verdict::Pass);
        assert_eq!(
            out,
            Some(Captured::EdgeHit {
                peer: "peer".into(),
                entry: 0.0,
                generation: logic.generation,
                at: now,
            })
        );
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(
                RawEvent::Move {
                    x: 970,
                    y: 535,
                    from: None
                },
                false,
                true,
                s,
                now
            ),
            (Verdict::Swallow, Some(Captured::Move { dx: 10, dy: -5 }))
        );
        let key = RawEvent::Key {
            scan: 0x1E,
            extended: false,
            down: true,
        };
        assert_eq!(
            logic.handle(key, false, true, s, now),
            (
                Verdict::Swallow,
                Some(Captured::Event(InputEvent::Key {
                    key: "KeyA".into(),
                    down: true
                }))
            )
        );
        assert_eq!(
            logic.handle(key, false, true, s, now),
            (
                Verdict::Swallow,
                Some(Captured::Event(InputEvent::Key {
                    key: "KeyA".into(),
                    down: true
                }))
            ),
            "auto-repeat of a forwarded key reaches the remote"
        );
        assert_eq!(
            logic.handle(
                RawEvent::Wheel {
                    delta: 60,
                    horizontal: false
                },
                false,
                true,
                s,
                now
            ),
            (Verdict::Swallow, None)
        );
        assert_eq!(
            logic.handle(
                RawEvent::Wheel {
                    delta: 60,
                    horizontal: false
                },
                false,
                true,
                s,
                now
            ),
            (
                Verdict::Swallow,
                Some(Captured::Event(InputEvent::Scroll { x: 0, y: -1 }))
            )
        );
        assert_eq!(
            logic.handle(
                RawEvent::Button {
                    index: 3,
                    down: true
                },
                false,
                true,
                s,
                now
            ),
            (Verdict::Swallow, None)
        );
    }

    #[cfg(windows)]
    #[test]
    fn caps_led_gets_one_real_press_and_a_release_even_after_return() {
        let mut logic = armed_logic(FlowEdge::Right);
        let screen = Layout::single(screen());
        let now = Instant::now();
        let caps = |down| key(pressed::CAPS_LOCK, false, down);
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(caps(true), true, true, &screen, now),
            (Verdict::Pass, None)
        );
        assert_eq!(
            logic.handle(caps(true), false, true, &screen, now),
            (Verdict::Pass, key_out("CapsLock", true))
        );
        assert_eq!(
            logic.handle(caps(true), false, true, &screen, now),
            (Verdict::Swallow, None)
        );
        assert_eq!(
            logic.handle(caps(false), false, true, &screen, now),
            (Verdict::Pass, key_out("CapsLock", false))
        );
        logic.handle(caps(true), false, true, &screen, now);
        assert_eq!(
            logic.end_forwarding("peer"),
            vec![InputEvent::Key {
                key: "CapsLock".into(),
                down: false,
            }]
        );
        assert_eq!(
            logic.handle(caps(false), false, false, &screen, now),
            (Verdict::Pass, None)
        );
    }

    #[test]
    fn keys_held_before_switch_release_locally() {
        let mut logic = armed_logic(FlowEdge::Right);
        let s = &Layout::single(screen());
        let now = Instant::now();
        let shift = |down| RawEvent::Key {
            scan: 0x2A,
            extended: false,
            down,
        };
        assert_eq!(
            logic.handle(shift(true), false, false, s, now).0,
            Verdict::Pass
        );
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(shift(false), false, true, s, now),
            (Verdict::Pass, None)
        );
        let left = |down| RawEvent::Button { index: 0, down };
        logic.end_forwarding("peer");
        assert_eq!(
            logic.handle(left(true), false, false, s, now).0,
            Verdict::Pass
        );
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(left(false), false, true, s, now),
            (Verdict::Pass, None)
        );
    }

    fn button(index: u8, down: bool) -> RawEvent {
        RawEvent::Button { index, down }
    }
    fn key(scan: u32, extended: bool, down: bool) -> RawEvent {
        RawEvent::Key {
            scan,
            extended,
            down,
        }
    }
    fn key_out(code: &str, down: bool) -> Option<Captured> {
        Some(Captured::Event(InputEvent::Key {
            key: code.into(),
            down,
        }))
    }

    #[test]
    fn alt_held_across_the_edge_is_released_locally_and_never_reaches_the_remote() {
        let mut logic = armed_logic(FlowEdge::Right);
        let s = &Layout::single(screen());
        let now = Instant::now();
        assert_eq!(
            logic.handle(key(0x38, false, true), false, false, s, now).0,
            Verdict::Pass
        );
        assert_eq!(
            logic.handle(key(0x0F, false, true), false, false, s, now).0,
            Verdict::Pass
        );
        assert_eq!(
            logic
                .handle(key(0x0F, false, false), false, false, s, now)
                .0,
            Verdict::Pass
        );
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(key(0x38, false, true), false, true, s, now),
            (Verdict::Swallow, None),
            "auto-repeat of a local Alt is not forwarded"
        );
        assert_eq!(
            logic.handle(key(0x38, false, false), false, true, s, now),
            (Verdict::Pass, None)
        );
        assert_eq!(
            logic.handle(key(0x38, false, true), false, true, s, now),
            (Verdict::Swallow, key_out("AltLeft", true))
        );
        assert_eq!(
            logic.end_forwarding("peer"),
            vec![InputEvent::Key {
                key: "AltLeft".into(),
                down: false
            }]
        );
    }

    #[test]
    fn returning_releases_the_remote_and_swallows_the_late_local_release() {
        let mut logic = armed_logic(FlowEdge::Right);
        let s = &Layout::single(screen());
        let now = Instant::now();
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(key(0x1D, false, true), false, true, s, now),
            (Verdict::Swallow, key_out("ControlLeft", true))
        );
        assert_eq!(
            logic.handle(key(0x2C, false, true), false, true, s, now),
            (Verdict::Swallow, key_out("KeyZ", true))
        );
        let left = |down| RawEvent::Button { index: 0, down };
        assert_eq!(
            logic.handle(left(true), false, true, s, now),
            (
                Verdict::Swallow,
                Some(Captured::Event(InputEvent::Button {
                    button: 0,
                    down: true
                }))
            )
        );
        assert_eq!(
            logic.end_forwarding("peer"),
            vec![
                InputEvent::Button {
                    button: 0,
                    down: false
                },
                InputEvent::Key {
                    key: "KeyZ".into(),
                    down: false
                },
                InputEvent::Key {
                    key: "ControlLeft".into(),
                    down: false
                },
            ]
        );
        assert!(logic.end_forwarding("peer").is_empty());
        assert_eq!(
            logic.handle(key(0x1D, false, false), false, false, s, now),
            (Verdict::Swallow, None),
            "the local system never saw this Ctrl go down"
        );
        assert_eq!(
            logic.handle(left(false), false, false, s, now),
            (Verdict::Swallow, None)
        );
        assert_eq!(
            logic.handle(key(0x2C, false, true), false, false, s, now),
            (Verdict::Pass, None)
        );
        assert_eq!(
            logic.handle(key(0x2C, false, false), false, false, s, now),
            (Verdict::Pass, None)
        );
        assert_eq!(
            logic.handle(key(0x1D, false, false), false, false, s, now),
            (Verdict::Pass, None)
        );
    }

    #[test]
    fn modifiers_reported_down_by_the_system_release_locally() {
        let mut logic = armed_logic(FlowEdge::Right);
        let s = &Layout::single(screen());
        let now = Instant::now();
        logic.start_forwarding((960, 540));
        logic.adopt_local_keys([0x38, 0x15B]);
        assert_eq!(
            logic.handle(key(0x5B, true, false), false, true, s, now),
            (Verdict::Pass, None)
        );
        assert_eq!(
            logic.handle(key(0x38, false, false), false, true, s, now),
            (Verdict::Pass, None)
        );
        assert!(logic.end_forwarding("peer").is_empty());
    }

    #[test]
    fn swapped_command_and_control_release_with_the_forwarded_code() {
        let mut logic = armed_logic(FlowEdge::Right);
        logic.swap_command_control = true;
        let s = &Layout::single(screen());
        let now = Instant::now();
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(key(0x5B, true, true), false, true, s, now),
            (Verdict::Swallow, key_out("ControlLeft", true))
        );
        assert!(logic.key_held(0x5B, true));
        assert_eq!(
            logic.end_forwarding("peer"),
            vec![InputEvent::Key {
                key: "ControlLeft".into(),
                down: false
            }]
        );
    }

    #[test]
    fn emergency_escape_stays_local() {
        let mut logic = armed_logic(FlowEdge::Right);
        let s = &Layout::single(screen());
        let now = Instant::now();
        logic.start_forwarding((960, 540));
        logic.handle(key(0x1D, false, true), false, true, s, now);
        logic.handle(key(0x38, false, true), false, true, s, now);
        assert_eq!(
            logic.handle(key(0x01, false, true), false, true, s, now),
            (Verdict::Pass, Some(Captured::Emergency))
        );
        let releases = logic.end_forwarding("peer");
        assert_eq!(releases.len(), 2);
        assert_eq!(
            logic.handle(key(0x01, false, false), false, false, s, now),
            (Verdict::Pass, None)
        );
    }

    #[test]
    fn ctrl_alt_escape_is_always_an_emergency() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        for forwarding in [false, true] {
            let mut logic = armed_logic(FlowEdge::Left);
            logic.start_forwarding((960, 540));
            for (scan, extended) in [(0x1D, false), (0x38, true)] {
                logic.handle(
                    RawEvent::Key {
                        scan,
                        extended,
                        down: true,
                    },
                    false,
                    forwarding,
                    s,
                    now,
                );
            }
            assert_eq!(
                logic.handle(
                    RawEvent::Key {
                        scan: 0x01,
                        extended: false,
                        down: true
                    },
                    false,
                    forwarding,
                    s,
                    now
                ),
                (Verdict::Pass, Some(Captured::Emergency))
            );
        }
    }

    #[test]
    fn modifiers_released_on_another_desktop_do_not_trigger_emergency() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let esc = key(0x01, false, true);
        let mut logic = armed_logic(FlowEdge::Right);
        // Ctrl+Alt+Del: both releases happen on the secure desktop.
        logic.handle(key(0x1D, false, true), false, false, s, now);
        logic.handle(key(0x38, false, true), false, false, s, now);
        assert!(logic.needs_modifier_sync(&esc, false));
        logic.sync_local_modifiers(|_| false);
        assert_eq!(
            logic.handle(esc, false, false, s, now),
            (Verdict::Pass, None)
        );
        logic.handle(key(0x01, false, false), false, false, s, now);
        // The stale Ctrl must not swallow the first Ctrl sent to the remote.
        logic.start_forwarding((960, 540));
        assert_eq!(
            logic.handle(key(0x1D, false, true), false, true, s, now),
            (Verdict::Swallow, key_out("ControlLeft", true))
        );
    }

    #[test]
    fn the_key_state_check_keeps_real_and_remote_modifiers() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let esc = key(0x01, false, true);
        let mut logic = armed_logic(FlowEdge::Right);
        logic.handle(key(0x1D, false, true), false, false, s, now);
        logic.handle(key(0x38, true, true), false, false, s, now);
        logic.sync_local_modifiers(|_| true);
        assert_eq!(
            logic.handle(esc, false, false, s, now),
            (Verdict::Pass, Some(Captured::Emergency))
        );
        // Sent to the remote, so the local key state never reports them down.
        let mut logic = armed_logic(FlowEdge::Right);
        logic.start_forwarding((960, 540));
        logic.handle(key(0x1D, false, true), false, true, s, now);
        logic.handle(key(0x38, false, true), false, true, s, now);
        assert!(logic.needs_modifier_sync(&esc, true));
        logic.sync_local_modifiers(|_| false);
        assert_eq!(
            logic.handle(esc, false, true, s, now),
            (Verdict::Pass, Some(Captured::Emergency))
        );
    }

    /// Ctrl+Alt+Del while controlling the peer: Ctrl and Alt went to the
    /// peer, their releases go to the secure desktop and never reach the hook.
    #[test]
    fn a_desktop_switch_leaves_no_key_held() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.handle(key(0x2A, false, true), false, false, s, now);
        logic.start_forwarding((960, 540));
        logic.handle(key(0x1D, false, true), false, true, s, now);
        logic.handle(key(0x38, false, true), false, true, s, now);
        logic.handle(button(0, true), false, true, s, now);
        // Once on the way there and once on the way back.
        logic.forget_input();
        logic.forget_input();
        assert!(logic.end_forwarding("peer").is_empty());
        assert_eq!(
            logic.handle(key(0x01, false, true), false, false, s, now),
            (Verdict::Pass, None),
            "Esc alone must not run the emergency stop"
        );
        assert!(logic.take_shortcut_keys_home(|_| true).is_empty());
        assert!(!logic.buttons.any_held());
    }

    /// The keys that `events` leave down on the peer, in order.
    fn held_there(logic: &mut CaptureLogic, down: &mut Vec<String>, event: RawEvent) -> Verdict {
        let layout = Layout::single(screen());
        let (verdict, out) = logic.handle(event, false, true, &layout, Instant::now());
        let main = match out {
            Some(Captured::Event(event)) => Some(event),
            _ => None,
        };
        for event in logic.take_chord().into_iter().chain(main) {
            if let InputEvent::Key { key, down: pressed } = event {
                assert_eq!(down.contains(&key), !pressed, "{key} twice");
                down.retain(|held| *held != key);
                if pressed {
                    down.push(key);
                }
            }
        }
        verdict
    }

    /// Ctrl+C here, cross with Ctrl still held, then V on the other computer.
    #[test]
    fn a_shortcut_works_across_the_edge_with_the_modifier_still_held() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        for event in [
            key(0x1D, false, true),
            key(0x2E, false, true),
            key(0x2E, false, false),
        ] {
            let local = logic.handle(event, false, false, s, now);
            assert_eq!(local, (Verdict::Pass, None));
        }
        // What begin_forwarding does while the system reports Ctrl down. It
        // also reports a left Alt that only remapping holds.
        logic.start_forwarding((960, 540));
        logic.adopt_local_keys([0x1D, 0x38]);
        let mut there = vec![];
        // A click, the wheel or the Ctrl of a Ctrl edge alone sends nothing.
        held_there(&mut logic, &mut there, button(0, true));
        held_there(&mut logic, &mut there, button(0, false));
        assert!(there.is_empty());
        held_there(&mut logic, &mut there, key(0x2F, false, true));
        assert_eq!(there, ["ControlLeft", "KeyV"]);
        held_there(&mut logic, &mut there, key(0x2F, false, false));
        held_there(&mut logic, &mut there, key(0x2F, false, true));
        held_there(&mut logic, &mut there, key(0x2F, false, false));
        // The release counts on both computers.
        let release = held_there(&mut logic, &mut there, key(0x1D, false, false));
        assert_eq!(release, Verdict::Pass);
        assert!(there.is_empty());
        // From here on Ctrl is an ordinary key of the visit.
        held_there(&mut logic, &mut there, key(0x1D, false, true));
        assert_eq!(there, ["ControlLeft"]);
    }

    #[test]
    fn a_mirrored_modifier_ends_with_the_visit() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.handle(key(0x1D, false, true), false, false, s, now);
        logic.start_forwarding((960, 540));
        let mut there = vec![];
        held_there(&mut logic, &mut there, key(0x2F, false, true));
        let released = logic.end_forwarding("peer");
        assert_eq!(
            released,
            ["KeyV", "ControlLeft"].map(|key| InputEvent::Key {
                key: key.into(),
                down: false
            })
        );
        // It was pressed here, and so it is released here.
        assert!(logic.take_shortcut_keys_home(|_| true).is_empty());
        assert_eq!(
            logic.handle(key(0x1D, false, false), false, false, s, now),
            (Verdict::Pass, None)
        );
        // The system lost track of it, for example on another desktop.
        logic.handle(key(0x1D, false, true), false, false, s, now);
        logic.start_forwarding((960, 540));
        there.clear();
        held_there(&mut logic, &mut there, key(0x2F, false, true));
        logic.sync_local_modifiers(|_| false);
        held_there(&mut logic, &mut there, key(0x2F, false, false));
        assert!(there.is_empty());
    }

    /// The tap missed the release of Command: it was disabled, or the screen
    /// was locked with Control+Command+Q. The system reports nothing down.
    #[test]
    fn a_modifier_the_mac_no_longer_holds_is_not_pressed_on_the_peer() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.swap_command_control = true;
        logic.handle(key(0x5B, true, true), false, false, s, now);
        logic.start_forwarding((960, 540));
        logic.use_system_modifiers(&[]);
        let mut there = vec![];
        held_there(&mut logic, &mut there, key(0x1E, false, true));
        assert_eq!(there, ["KeyA"]);
    }

    /// Command+C on one computer, through this Mac and on to the next with
    /// Command held all the time, then V.
    #[test]
    fn a_modifier_held_across_two_visits_reaches_the_second_computer() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.swap_command_control = true;
        logic.start_forwarding((960, 540));
        // Command and C on the first computer.
        logic.handle(key(0x5B, true, true), false, true, s, now);
        logic.handle(key(0x2E, false, true), false, true, s, now);
        logic.handle(key(0x2E, false, false), false, true, s, now);
        logic.end_forwarding("peer");
        logic.start_forwarding((960, 540));
        logic.use_system_modifiers(&[0x15B]);
        let mut there = vec![];
        held_there(&mut logic, &mut there, key(0x2F, false, true));
        assert_eq!(there, ["ControlLeft", "KeyV"]);
        held_there(&mut logic, &mut there, key(0x2F, false, false));
        let release = held_there(&mut logic, &mut there, key(0x5B, true, false));
        assert!(release == Verdict::Pass && there.is_empty());
    }

    /// Ctrl+C on the other computer, come back with Ctrl held, then V here.
    #[test]
    fn ctrl_and_shift_come_home_with_the_pointer() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.start_forwarding((960, 540));
        for scan in [0x1D, 0x38, 0x2E] {
            logic.handle(key(scan, false, true), false, true, s, now);
        }
        logic.end_forwarding("peer");
        assert!(logic.take_shortcut_keys_home(|_| false).is_empty());
        assert_eq!(logic.take_shortcut_keys_home(|_| true), [0x1D]);
        // The local system gets the release of what it was told is down.
        assert_eq!(
            logic.handle(key(0x1D, false, false), false, false, s, now),
            (Verdict::Pass, None)
        );
        assert_eq!(
            logic.handle(key(0x38, false, false), false, false, s, now),
            (Verdict::Swallow, None)
        );
    }

    /// The keyboard layout tables mark right Shift as extended (kbdus.c:
    /// `T36 | KBDEXT`), and Alt turns Print Screen into scan code 0x54.
    #[test]
    fn keys_that_windows_reports_unlike_the_tables_reach_the_remote() {
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.start_forwarding((960, 540));
        for (scan_code, flag, name) in [
            (0x36, true, "ShiftRight"),
            (0x36, false, "ShiftRight"),
            (0x37, true, "PrintScreen"),
            (0x54, false, "PrintScreen"),
            (0x37, false, "NumpadMultiply"),
            (0x2A, false, "ShiftLeft"),
        ] {
            let (scan, extended) = ll_key(scan_code, flag);
            for down in [true, false] {
                assert_eq!(
                    logic.handle(key(scan, extended, down), false, true, s, now),
                    (Verdict::Swallow, key_out(name, down))
                );
            }
        }
        // AltGr's fake Ctrl and the PS/2 fake Shift stay what they are.
        assert_eq!(ll_key(0x21D, false), (0x21D, false));
        assert_eq!(ll_key(0x236, true), (0x236, true));
    }

    #[test]
    fn a_stale_ctrl_does_not_switch_a_ctrl_edge() {
        let mut logic = CaptureLogic::default();
        logic.set_arm(
            "peer",
            config(FlowEdge::Left, FlowMode::CtrlEdge, 250, true),
        );
        let s = &Layout::single(screen());
        let now = Instant::now();
        let edge = RawEvent::Move {
            x: 0,
            y: 5,
            from: None,
        };
        assert!(!logic.needs_modifier_sync(&edge, false));
        logic.handle(key(0x1D, true, true), false, false, s, now);
        assert!(logic.needs_modifier_sync(&edge, false));
        assert!(!logic.needs_modifier_sync(&edge, true));
        logic.sync_local_modifiers(|_| false);
        assert_eq!(
            logic.handle(edge, false, false, s, now),
            (Verdict::Pass, None)
        );
        // Still held: auto-repeat restores it and the system reports it down.
        logic.handle(key(0x1D, true, true), false, false, s, now);
        logic.sync_local_modifiers(|_| true);
        assert!(matches!(
            logic.handle(edge, false, false, s, now).1,
            Some(Captured::EdgeHit { .. })
        ));
    }

    #[test]
    fn altgr_fake_ctrl_is_never_a_real_ctrl() {
        assert_eq!(ll_scan(0x1D), 0x1D);
        assert_eq!(ll_scan(0xFF), 0xFF);
        let fake = ll_scan(0x21D);
        assert!(key_id(fake, false) >= 0x200 && key_id(fake, true) >= 0x200);
        let altgr = |down| {
            [
                key(ll_scan(0x21D), false, down),
                key(ll_scan(0x38), true, down),
            ]
        };
        let s = &Layout::single(screen());
        let now = Instant::now();
        // Locally AltGr+Esc is not Ctrl+Alt+Esc.
        let mut logic = armed_logic(FlowEdge::Right);
        for event in altgr(true) {
            assert_eq!(
                logic.handle(event, false, false, s, now),
                (Verdict::Pass, None)
            );
        }
        let esc = key(0x01, false, true);
        assert!(!logic.needs_modifier_sync(&esc, false));
        assert_eq!(
            logic.handle(esc, false, false, s, now),
            (Verdict::Pass, None)
        );
        // Forwarding: only AltRight reaches the remote, never Ctrl or Command.
        let mut logic = armed_logic(FlowEdge::Right);
        logic.swap_command_control = true;
        logic.start_forwarding((960, 540));
        for down in [true, false] {
            let [ctrl, alt] = altgr(down);
            assert_eq!(
                logic.handle(ctrl, false, true, s, now),
                (Verdict::Swallow, None)
            );
            assert_eq!(
                logic.handle(alt, false, true, s, now),
                (Verdict::Swallow, key_out("AltRight", down))
            );
        }
        assert!(logic.end_forwarding("peer").is_empty());
    }

    #[test]
    fn altgr_held_across_the_edge_is_released_locally() {
        let altgr = |down| {
            [
                key(ll_scan(0x21D), false, down),
                key(ll_scan(0x38), true, down),
            ]
        };
        let s = &Layout::single(screen());
        let now = Instant::now();
        // Pressed locally, released while forwarding: the local system saw
        // both downs, so both ups must reach it too.
        let mut logic = armed_logic(FlowEdge::Right);
        for event in altgr(true) {
            assert_eq!(
                logic.handle(event, false, false, s, now),
                (Verdict::Pass, None)
            );
        }
        logic.start_forwarding((960, 540));
        for event in altgr(false) {
            assert_eq!(
                logic.handle(event, false, true, s, now),
                (Verdict::Pass, None)
            );
        }
        assert!(logic.end_forwarding("peer").is_empty());
        // Pressed while forwarding, released after: the local system never
        // saw the fake Ctrl down, so its up stays away from it.
        let mut logic = armed_logic(FlowEdge::Right);
        logic.start_forwarding((960, 540));
        let [ctrl, alt] = altgr(true);
        logic.handle(ctrl, false, true, s, now);
        logic.handle(alt, false, true, s, now);
        assert_eq!(
            logic.end_forwarding("peer"),
            vec![InputEvent::Key {
                key: "AltRight".into(),
                down: false
            }]
        );
        for event in altgr(false) {
            assert_eq!(
                logic.handle(event, false, false, s, now),
                (Verdict::Swallow, None)
            );
        }
    }

    #[test]
    fn back_and_forward_buttons_keep_separate_state() {
        let (back, forward) = (x_button_index(0x0001_0000), x_button_index(0x0002_0000));
        assert_eq!((back, forward), (3, 4));
        let button = |index, down| RawEvent::Button { index, down };
        let s = &Layout::single(screen());
        let now = Instant::now();
        let mut logic = armed_logic(FlowEdge::Right);
        logic.handle(button(back, true), false, false, s, now);
        logic.start_forwarding((960, 540));
        logic.handle(button(forward, true), false, true, s, now);
        logic.handle(button(forward, false), false, true, s, now);
        assert_eq!(
            logic.handle(button(back, false), false, true, s, now),
            (Verdict::Pass, None),
            "Back was pressed locally, so its release goes to the local system"
        );
    }

    #[test]
    fn capture_respects_ctrl_mode_and_buttons() {
        let mut logic = CaptureLogic::default();
        logic.set_arm(
            "peer",
            config(FlowEdge::Left, FlowMode::CtrlEdge, 250, true),
        );
        let s = &Layout::single(screen());
        let now = Instant::now();
        assert_eq!(
            logic
                .handle(
                    RawEvent::Move {
                        x: 0,
                        y: 5,
                        from: None
                    },
                    false,
                    false,
                    s,
                    now
                )
                .1,
            None
        );
        logic.handle(
            RawEvent::Key {
                scan: 0x1D,
                extended: true,
                down: true,
            },
            false,
            false,
            s,
            now,
        );
        logic.handle(
            RawEvent::Button {
                index: 0,
                down: true,
            },
            false,
            false,
            s,
            now,
        );
        assert_eq!(
            logic
                .handle(
                    RawEvent::Move {
                        x: 0,
                        y: 5,
                        from: None
                    },
                    false,
                    false,
                    s,
                    now
                )
                .1,
            None
        );
        logic.handle(
            RawEvent::Button {
                index: 0,
                down: false,
            },
            false,
            false,
            s,
            now,
        );
        assert!(matches!(
            logic
                .handle(
                    RawEvent::Move {
                        x: 0,
                        y: 5,
                        from: None
                    },
                    false,
                    false,
                    s,
                    now
                )
                .1,
            Some(Captured::EdgeHit { .. })
        ));
    }

    fn mixed() -> Layout {
        Layout::new(vec![
            Bounds::new(0, 0, 1920, 1080).unwrap(),
            Bounds::new(-2560, -360, 2560, 1440).unwrap(),
        ])
        .unwrap()
    }

    #[test]
    fn edge_pressure_ignores_sliding_along_the_edge() {
        let mut tracker = EdgeTracker::new(config(FlowEdge::Right, FlowMode::Edge, 250, true));
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert_eq!(
            tracker.update((1919, 100), screen(), false, false, at(0)),
            None
        );
        for (i, ms) in [300u64, 400, 500, 600].into_iter().enumerate() {
            let y = 110 + i as i32 * 10;
            assert_eq!(
                tracker.update((1919, y), screen(), false, false, at(ms)),
                None
            );
        }
        assert!(tracker
            .update((1919, 140), screen(), false, false, at(650))
            .is_some());

        let mut tracker = EdgeTracker::new(config(FlowEdge::Right, FlowMode::Edge, 250, true));
        assert_eq!(
            tracker.update((1919, 100), screen(), false, false, at(0)),
            None
        );
        assert!(tracker
            .update((1925, 160), screen(), false, false, at(260))
            .is_some());
    }

    #[test]
    fn only_outer_edges_of_a_multi_monitor_layout_switch() {
        let layout = mixed();
        let now = Instant::now();
        let mut tracker = EdgeTracker::new(config(FlowEdge::Left, FlowMode::Edge, 0, true));
        assert_eq!(
            tracker.update_layout((0, 500), None, &layout, false, false, now),
            None
        );
        let entry = tracker
            .update_layout(
                (-2561, -360),
                Some((-2560, -360)),
                &layout,
                false,
                false,
                now,
            )
            .unwrap();
        assert!(entry.abs() < 1e-9, "top of the virtual desktop is entry 0");
        let top = || EdgeTracker::new(config(FlowEdge::Top, FlowMode::Edge, 0, true));
        assert!(top()
            .update_layout((500, 0), None, &layout, false, false, now)
            .is_some());
        assert_eq!(
            top().update_layout((-500, 0), None, &layout, false, false, now),
            None
        );
        assert!(top()
            .update_layout((-500, -360), None, &layout, false, false, now)
            .is_some());
    }

    #[test]
    fn return_watch_uses_the_receivers_whole_layout() {
        let layout = mixed();
        let mut watch = ReturnWatch::new(FlowEdge::Right);
        let (target, crossed) = watch.step_layout((0, 500), -40, 0, &layout, false);
        assert_eq!((target, crossed), ((-40, 500), None));
        let (target, crossed) = watch.step_layout((-2558, 500), -4, 0, &layout, false);
        assert_eq!((target, crossed), ((-2560, 500), None));
        let (_, crossed) = watch.step_layout((-2560, 500), -RETURN_PUSH_PX, 0, &layout, false);
        assert!(crossed.is_some());
    }

    /// Selecting text up to the start of the line pushes past the edge.
    #[test]
    fn a_drag_on_the_other_computer_stays_there() {
        let layout = Layout::single(screen());
        let mut watch = ReturnWatch::new(FlowEdge::Right);
        let mut push =
            |dragging| watch.step_layout((0, 500), 1 - RETURN_PUSH_PX, 0, &layout, dragging);
        push(false);
        for _ in 0..20 {
            assert_eq!(push(true), ((0, 500), None));
        }
        // The button is up. What the drag pushed does not count.
        assert_eq!(push(false), ((0, 500), None));
        assert!(push(false).1.is_some());
    }

    #[test]
    fn capture_logic_switches_only_at_outer_edges() {
        let mut logic = CaptureLogic::default();
        logic.set_arm("peer", config(FlowEdge::Left, FlowMode::Edge, 0, true));
        let layout = mixed();
        let now = Instant::now();
        let seam = logic.handle(
            RawEvent::Move {
                x: 0,
                y: 200,
                from: None,
            },
            false,
            false,
            &layout,
            now,
        );
        assert_eq!(seam, (Verdict::Pass, None));
        let outer = logic.handle(
            RawEvent::Move {
                x: -2560,
                y: 200,
                from: None,
            },
            false,
            false,
            &layout,
            now,
        );
        assert!(matches!(outer.1, Some(Captured::EdgeHit { .. })));
    }

    #[test]
    fn hook_health_detects_silent_removal_with_cooldown() {
        let t0 = Instant::now();
        let mut health = HookHealth::default();
        assert!(!health.observe(false, 0, t0));
        assert!(!health.observe(true, 12, t0));
        assert!(!health.observe(true, 0, t0));
        assert!(!health.observe(true, 3, t0), "events reset the count");
        assert!(!health.observe(true, 0, t0));
        assert!(health.observe(true, 0, t0), "two in a row reinstall");
        let soon = t0 + Duration::from_secs(1);
        assert!(!health.observe(true, 0, soon));
        assert!(!health.observe(true, 0, soon));
        let later = t0 + REINSTALL_COOLDOWN;
        assert!(health.observe(true, 0, later));
        assert!(
            !health.observe(true, 0, later),
            "count restarts after a reinstall"
        );
    }

    #[test]
    fn start_errors_are_classified_for_the_interface() {
        let cases = [
            ("Input requires the global switch and this peer's input permission on both computers.", "peer_denied"),
            ("This computer is already controlling another peer; stop it before receiving input.", "peer_busy"),
            ("An input session is already active on this computer.", "peer_busy"),
            ("Input access is unavailable. On macOS, allow TrapLink in System Settings > Privacy & Security > Accessibility, then retry.", "peer_accessibility"),
            ("Peer is not connected.", "connection_lost"),
            ("timeout: the other computer did not confirm Flow.", "timeout"),
            ("Native input injection failed: blocked", "start_failed"),
        ];
        for (message, code) in cases {
            assert_eq!(classify_start_error(message), code, "{message}");
        }
    }

    #[test]
    fn switch_always_returns_local() {
        let peers = ["a", "b"];
        let mut seed: u64 = 0x5EED_F10E;
        let mut next = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let t0 = Instant::now();
        for _ in 0..500 {
            let mut switch = Switch::default();
            let mut clock = t0;
            for _ in 0..40 {
                clock += Duration::from_millis(next(1500));
                let peer = peers[next(2) as usize].to_string();
                let event = match next(7) {
                    0 => SwitchEvent::Begin { peer, now: clock },
                    1 => SwitchEvent::Started {
                        peer,
                        ok: next(2) == 0,
                    },
                    2 => SwitchEvent::Returned { peer },
                    3 => SwitchEvent::Lost { peer },
                    4 => SwitchEvent::Emergency,
                    5 => SwitchEvent::HookLost,
                    _ => SwitchEvent::Tick { now: clock },
                };
                let before = switch.clone();
                switch.apply(event.clone());
                if let Switch::Forwarding { peer } = &switch {
                    let allowed = matches!(&before, Switch::Forwarding { peer: p } if p == peer)
                        || matches!((&before, &event),
                            (Switch::Starting { peer: p, .. }, SwitchEvent::Started { ok: true, .. }) if p == peer);
                    assert!(allowed, "{before:?} --{event:?}--> {switch:?}");
                }
                if let Switch::Starting { deadline, .. } = &switch {
                    assert!(*deadline <= clock + START_DEADLINE);
                }
                let mut exits = vec![
                    SwitchEvent::Emergency,
                    SwitchEvent::HookLost,
                    SwitchEvent::Tick {
                        now: clock + START_DEADLINE,
                    },
                ];
                if let Some(peer) = switch.peer() {
                    exits.push(SwitchEvent::Lost { peer: peer.into() });
                }
                for exit in exits {
                    let mut probe = switch.clone();
                    probe.apply(exit.clone());
                    let timer_only = matches!(exit, SwitchEvent::Tick { .. })
                        && matches!(switch, Switch::Forwarding { .. });
                    if !timer_only {
                        assert_eq!(probe, Switch::Local, "{switch:?} --{exit:?}-->");
                    }
                }
            }
        }
    }

    fn saved_fixture() -> (tempfile::TempDir, Arc<Core>, String) {
        use crate::model::{Peer, PeerPermissions, TrustedPeer};
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let id = uuid::Uuid::new_v4().to_string();
        let mut data = core.data.lock().unwrap();
        data.peers.push(TrustedPeer {
            peer: Peer {
                flow_clipboard: false,
                id: id.clone(),
                name: "Test peer".into(),
                address: "127.0.0.1:48373".into(),
                platform: "windows".into(),
                fingerprint: "test".into(),
                connected: false,
                trusted: true,
                last_seen: None,
                permissions: PeerPermissions {
                    files: false,
                    clipboard: false,
                    input: true,
                },
            },
            public_key: String::new(),
        });
        data.flow_peers.push(SavedFlow {
            peer: id.clone(),
            edge: FlowEdge::Right,
            mode: FlowMode::CtrlEdge,
            delay_ms: 250,
            block_while_button: true,
            clipboard: false,
        });
        crate::storage::save(&core.directory, &data).unwrap();
        drop(data);
        (directory, core, id)
    }

    #[test]
    fn saved_flow_survives_a_restart() {
        let (directory, core, id) = saved_fixture();
        let reloaded = crate::storage::load(directory.path(), "ignored".into()).unwrap();
        assert_eq!(reloaded.flow_peers, core.data.lock().unwrap().flow_peers);
        assert_eq!(reloaded.flow_peers[0].peer, id);
        assert_eq!(reloaded.flow_peers[0].mode, FlowMode::CtrlEdge);
        let status = status(&core);
        assert!(status.saved.contains_key(&id));
        assert!(status.peers.is_empty());
    }

    #[tokio::test]
    async fn turning_flow_off_preserves_clipboard_preference_without_rearming() {
        let (directory, core, id) = saved_fixture();
        core.data.lock().unwrap().flow_peers[0].clipboard = true;
        let status = configure(
            &core,
            &id,
            false,
            FlowEdge::Right,
            FlowMode::Edge,
            250,
            true,
            false,
        )
        .await
        .unwrap();
        assert!(status.saved.is_empty());
        let reloaded = crate::storage::load(directory.path(), "ignored".into()).unwrap();
        assert!(reloaded.flow_peers.is_empty());
        assert!(reloaded.peers[0].peer.flow_clipboard);
    }

    #[test]
    fn disconnecting_removes_the_saved_choice() {
        let (directory, core, id) = saved_fixture();
        user_disconnected(&core, &id);
        let reloaded = crate::storage::load(directory.path(), "ignored".into()).unwrap();
        assert!(reloaded.flow_peers.is_empty());
    }

    #[test]
    fn a_failed_restore_keeps_the_choice_and_reports_why() {
        let (directory, core, id) = saved_fixture();
        assert!(!core.data.lock().unwrap().settings.input_enabled);
        restore_saved(&core);
        let status = status(&core);
        assert!(status.peers.is_empty(), "nothing may look armed");
        let error = status.last_error.expect("restore error");
        assert_eq!(error.code, "restore_failed");
        assert_eq!(error.peer.as_deref(), Some(id.as_str()));
        assert!(status.saved.contains_key(&id));
        let reloaded = crate::storage::load(directory.path(), "ignored".into()).unwrap();
        assert_eq!(reloaded.flow_peers.len(), 1);
    }

    #[test]
    fn emergency_stop_keeps_saved_flow() {
        let (directory, core, id) = saved_fixture();
        crate::stop_all_input(&core, true);
        let reloaded = crate::storage::load(directory.path(), "ignored".into()).unwrap();
        assert_eq!(reloaded.flow_peers.len(), 1);
        assert_eq!(reloaded.flow_peers[0].peer, id);
        assert!(!reloaded.settings.input_enabled);
    }

    fn edge_layouts() -> Vec<(&'static str, Layout)> {
        let b = |l, t, w, h| Bounds::new(l, t, w, h).unwrap();
        vec![
            ("mac", Layout::single(b(0, 0, 1512, 982))),
            (
                "mac with external",
                Layout::new(vec![b(0, 0, 1512, 982), b(1512, -200, 2560, 1440)]).unwrap(),
            ),
            ("pc 1080p", Layout::single(b(0, 0, 1920, 1080))),
            (
                "pc 1440p and 1080p",
                Layout::new(vec![b(0, 0, 2560, 1440), b(2560, 0, 1920, 1080)]).unwrap(),
            ),
            (
                "pc left monitor",
                Layout::new(vec![b(-1920, 0, 1920, 1080), b(0, 0, 1920, 1080)]).unwrap(),
            ),
            ("pc mixed", mixed()),
        ]
    }
    fn non_armed_samples(layout: &Layout) -> Vec<((f64, f64), (f64, f64))> {
        let v = layout.virtual_bounds();
        let mut samples = Vec::new();
        for m in [
            *layout.monitor_for((v.left, v.top)),
            *layout.monitor_for((v.right, v.top)),
            *layout.monitor_for((v.left, v.bottom)),
            *layout.monitor_for((v.right, v.bottom)),
            *layout.monitor_for((0, 0)),
        ] {
            let (l, t, r, b) = (
                f64::from(m.left),
                f64::from(m.top),
                f64::from(m.right) + 0.9,
                f64::from(m.bottom) + 0.9,
            );
            for i in 0..=20 {
                let k = f64::from(i) / 20.0;
                let x = l + (r - l) * k;
                let y = t + (b - t) * k;
                samples.push(((r, y), (5.0, 3.0)));
                samples.push(((r, y), (5.0, -3.0)));
                samples.push(((x, t), (2.0, -6.0)));
                samples.push(((x, t), (0.0, -6.0)));
                samples.push(((x, b), (2.0, 6.0)));
                samples.push(((x, b), (0.0, 6.0)));
            }
            for (corner, vertical) in [((l, t), -1.0), ((r, t), -1.0), ((l, b), 1.0), ((r, b), 1.0)]
            {
                for d in [
                    (0.0, 30.0 * vertical),
                    (8.0, 8.0 * vertical),
                    (3.0, 30.0 * vertical),
                ] {
                    for _ in 0..8 {
                        samples.push((corner, d));
                    }
                }
            }
        }
        samples
    }

    #[test]
    fn only_the_armed_edge_switches_and_other_edges_and_corners_pass_through() {
        for (name, layout) in edge_layouts() {
            for delay in [0, 250] {
                let mut logic = CaptureLogic::default();
                logic.set_arm("peer", config(FlowEdge::Left, FlowMode::Edge, delay, true));
                let t0 = Instant::now();
                for (i, (location, delta)) in non_armed_samples(&layout).into_iter().enumerate() {
                    let now = t0 + Duration::from_millis(i as u64 * 50);
                    let cursor = crate::screen::pointer_location(&layout, location);
                    let mac = crate::screen::pointer_sample(&layout, location, delta);
                    let raw = (
                        location.0.floor() as i32 + delta.0 as i32,
                        location.1.floor() as i32 + delta.1 as i32,
                    );
                    for (x, y) in [mac, raw] {
                        let out = logic.handle(
                            RawEvent::Move {
                                x,
                                y,
                                from: Some(cursor),
                            },
                            false,
                            false,
                            &layout,
                            now,
                        );
                        assert_eq!(
                            out,
                            (Verdict::Pass, None),
                            "{name} delay {delay} at {x},{y}"
                        );
                    }
                }
                let v = layout.virtual_bounds();
                let outer = *layout.monitor_for((v.left, v.top + (v.bottom - v.top) / 2));
                let y = outer.center().1;
                let hits = (0..10u64)
                    .filter_map(|i| {
                        let now = t0 + Duration::from_secs(60) + Duration::from_millis(i * 60);
                        logic
                            .handle(
                                RawEvent::Move {
                                    x: outer.left - 3,
                                    y,
                                    from: Some((outer.left, y)),
                                },
                                false,
                                false,
                                &layout,
                                now,
                            )
                            .1
                    })
                    .count();
                assert_eq!(
                    hits, 1,
                    "{name} delay {delay}: the armed edge switches once"
                );
            }
        }
    }

    #[test]
    fn receiver_returns_only_at_the_return_edge_and_moves_freely_elsewhere() {
        for (name, layout) in edge_layouts() {
            let mut watch = ReturnWatch::new(FlowEdge::Left);
            assert_eq!(watch.edge, FlowEdge::Right);
            let v = layout.virtual_bounds();
            let start = layout.monitor_for((0, 0)).center();
            let mut p = start;
            for (dx, dy) in [
                (-4000, 0),
                (0, -4000),
                (0, 37),
                (0, 4000),
                (0, -51),
                (-3, 9),
                (-7, -7),
            ] {
                for _ in 0..6 {
                    let (next, crossed) = watch.step_layout(p, dx, dy, &layout, false);
                    assert_eq!(crossed, None, "{name}: {p:?} by {dx},{dy}");
                    assert_eq!(layout.clamp(next), next, "{name}: stays on a monitor");
                    p = next;
                }
            }
            let mut sweep = |p: &mut (i32, i32), dx: i32, dy: i32, steps: usize| {
                for _ in 0..steps {
                    let (next, crossed) = watch.step_layout(*p, dx, dy, &layout, false);
                    assert_eq!(crossed, None, "{name}: {p:?} by {dx},{dy}");
                    *p = next;
                }
            };
            let left = *layout.monitor_for((v.left, v.top + (v.bottom - v.top) / 2));
            let mut corner = (left.left, left.top);
            sweep(&mut corner, -9, -9, 20);
            assert_eq!(corner, (left.left, left.top), "{name}: rests in the corner");
            sweep(&mut corner, 0, 25, 4);
            assert_eq!(
                corner,
                (left.left, left.top + 100),
                "{name}: slides along the edge"
            );
            sweep(&mut corner, -9, 0, 4);
            assert_eq!(
                corner.0, left.left,
                "{name}: the left edge only stops the pointer"
            );
            sweep(&mut corner, 30, 0, 3);
            assert_eq!(corner.0, left.left + 90, "{name}: leaves the edge freely");
            let mut bottom = (left.left + 200, left.bottom);
            sweep(&mut bottom, -2, 9, 10);
            assert_eq!(
                bottom,
                (left.left + 180, left.bottom),
                "{name}: slides along the bottom"
            );
            sweep(&mut bottom, 0, -40, 2);
            assert_eq!(
                bottom.1,
                left.bottom - 80,
                "{name}: leaves the bottom freely"
            );
            let mut right = start;
            let mut returned = None;
            for _ in 0..4000 {
                let (next, crossed) = watch.step_layout(right, 3, 1, &layout, false);
                right = next;
                if crossed.is_some() {
                    returned = crossed;
                    break;
                }
            }
            assert!(returned.is_some(), "{name}: the return edge returns");
            assert_eq!(layout.clamp(right), right);
        }
    }

    #[test]
    fn pushing_into_a_corner_along_another_edge_never_switches() {
        let layout = Layout::single(Bounds::new(0, 0, 1512, 982).unwrap());
        for delay in [0, 250] {
            let mut logic = CaptureLogic::default();
            logic.set_arm("peer", config(FlowEdge::Left, FlowMode::Edge, delay, true));
            let t0 = Instant::now();
            for i in 0..20u64 {
                let now = t0 + Duration::from_millis(i * 40);
                for (location, delta) in [((0.0, 0.0), (0.0, -6.0)), ((0.0, 981.5), (0.0, 6.0))] {
                    let (x, y) = crate::screen::pointer_sample(&layout, location, delta);
                    let from = Some(crate::screen::pointer_location(&layout, location));
                    let out =
                        logic.handle(RawEvent::Move { x, y, from }, false, false, &layout, now);
                    assert_eq!(out, (Verdict::Pass, None), "delay {delay} at {x},{y}");
                }
            }
            let hits = (0..10u64)
                .filter_map(|i| {
                    let now = t0 + Duration::from_secs(5) + Duration::from_millis(i * 60);
                    let (x, y) = crate::screen::pointer_sample(&layout, (0.0, 0.0), (-4.0, -4.0));
                    let from = Some((0, 0));
                    logic
                        .handle(RawEvent::Move { x, y, from }, false, false, &layout, now)
                        .1
                })
                .count();
            assert_eq!(
                hits, 1,
                "delay {delay}: pushing out past the armed edge still switches"
            );
        }
    }

    #[test]
    fn a_neighbouring_monitor_never_lends_its_edge_to_the_current_one() {
        let b = |l, t, w, h| Bounds::new(l, t, w, h).unwrap();
        let layout = Layout::new(vec![b(0, 0, 1512, 982), b(1512, -200, 2560, 1440)]).unwrap();
        let mut logic = CaptureLogic::default();
        logic.set_arm("peer", config(FlowEdge::Left, FlowMode::Edge, 0, true));
        let now = Instant::now();
        for _ in 0..10 {
            let (x, y) = crate::screen::pointer_sample(&layout, (1511.7, 0.0), (0.0, -3.0));
            assert_eq!((x, y), (1511, -3));
            let out = logic.handle(
                RawEvent::Move {
                    x,
                    y,
                    from: Some((1511, 0)),
                },
                false,
                false,
                &layout,
                now,
            );
            assert_eq!(out, (Verdict::Pass, None));
        }

        let mut watch = ReturnWatch::new(FlowEdge::Right);
        assert_eq!(watch.edge, FlowEdge::Left);
        let mut p = (1511, 0);
        for _ in 0..10 {
            let (next, crossed) = watch.step_layout(p, 0, -3, &layout, false);
            assert_eq!((next, crossed), ((1511, 0), None));
            p = next;
        }
        let (next, crossed) = watch.step_layout(p, 0, 40, &layout, false);
        assert_eq!((next, crossed), ((1511, 40), None));
        let mut p = (0, 400);
        let mut crossed = None;
        for _ in 0..3 {
            let step = watch.step_layout(p, -4, 0, &layout, false);
            p = step.0;
            crossed = crossed.or(step.1);
        }
        assert!(crossed.is_some(), "the real return edge still returns");
    }

    #[test]
    fn pending_motion_wakes_once_per_drain() {
        let moves = PendingMoves::new();
        assert!(moves.push(3, -1), "the first delta wakes the controller");
        assert!(!moves.push(2, 4));
        assert!(!moves.push(-1, 0));
        assert_eq!(moves.take(), (4, 3));
        assert_eq!(moves.take(), (0, 0));
        assert!(moves.push(0, 1), "a delta after a drain wakes it again");
        assert_eq!(moves.take(), (0, 1));
    }

    #[test]
    fn a_consumer_that_drains_only_when_woken_never_strands_motion() {
        const TOTAL: i64 = 200_000;
        let moves = Arc::new(PendingMoves::new());
        let (wake, woken) = std::sync::mpsc::channel::<()>();
        let hook = {
            let moves = moves.clone();
            std::thread::spawn(move || {
                for _ in 0..TOTAL {
                    if moves.push(1, -2) {
                        wake.send(()).unwrap();
                    }
                }
            })
        };
        let mut sum = (0i64, 0i64);
        while sum.0 < TOTAL || sum.1 > -2 * TOTAL {
            // No final sweep: a lost wake-up leaves motion behind and the
            // channel disconnects once the hook thread is done.
            woken
                .recv_timeout(Duration::from_secs(10))
                .expect("queued motion never woke the controller");
            let (dx, dy) = moves.take();
            sum = (sum.0 + i64::from(dx), sum.1 + i64::from(dy));
        }
        hook.join().unwrap();
        assert_eq!(sum, (TOTAL, -2 * TOTAL));
        assert_eq!(moves.take(), (0, 0));
    }

    #[test]
    fn motion_after_a_pause_leaves_at_once_and_a_fast_mouse_is_paced() {
        let t0 = tokio::time::Instant::now();
        let ms = Duration::from_millis(1);
        let mut pacer = MovePacer::default();
        assert_eq!(pacer.request(t0), Pace::Now);
        pacer.sent(t0);
        let early = t0 + Duration::from_micros(100);
        assert_eq!(pacer.request(early), Pace::Now, "a second flush may follow");
        pacer.sent(early);
        let third = t0 + Duration::from_micros(200);
        assert_eq!(pacer.request(third), Pace::At(t0 + MOVE_WINDOW));
        assert_eq!(pacer.request(third), Pace::Waiting, "one timer at a time");
        pacer.sent(t0 + MOVE_WINDOW);

        // A 1000 Hz mouse whose reports the controller handles late, then early.
        let mut pacer = MovePacer::default();
        for at in [0, 1000, 2700, 3000, 4000, 4300, 5000, 6000] {
            let now = t0 + Duration::from_micros(at);
            assert_eq!(pacer.request(now), Pace::Now, "held back at {at} µs");
            pacer.sent(now);
        }
        assert_eq!(pacer.request(t0 + 7 * ms), Pace::Now, "never held back");

        // An 8000 Hz mouse for 100 ms, with timers that fire on time.
        let mut pacer = MovePacer::default();
        let (mut packets, mut due) = (0u32, None);
        for report in 0..800u32 {
            let now = t0 + Duration::from_micros(125) * report;
            if let Some(at) = due.filter(|at| *at <= now) {
                pacer.sent(at);
                packets += 1;
                due = None;
            }
            match pacer.request(now) {
                Pace::Now => {
                    pacer.sent(now);
                    packets += 1;
                }
                Pace::At(at) => due = Some(at),
                Pace::Waiting => {}
            }
        }
        let bound = 2 * (Duration::from_millis(100).as_micros() / MOVE_WINDOW.as_micros()) as u32;
        assert!(packets <= bound + 1, "{packets} packets");
        assert!(packets >= bound / 2, "motion still flows: {packets}");
    }

    fn probe(connected: bool, remote_closed: bool, permitted: bool, address: bool) -> PeerProbe {
        PeerProbe {
            peer: "peer".into(),
            connected,
            remote_closed,
            permitted: if permitted {
                Ok(())
            } else {
                Err("denied".into())
            },
            address: address.then(|| "192.168.1.9:48372".into()),
        }
    }

    #[test]
    fn local_addresses_are_read_only_while_a_peer_waits_for_a_reconnect() {
        let mut supervisor = Supervisor {
            backoff: link::Backoff::default(),
            last_tick: Instant::now(),
            last_wall: SystemTime::now(),
            addresses: Arc::new(vec![std::net::Ipv4Addr::new(192, 168, 1, 2)]),
        };
        let reads = std::cell::Cell::new(0);
        let read = |last: u8| {
            let reads = &reads;
            move || {
                reads.set(reads.get() + 1);
                Arc::new(vec![std::net::Ipv4Addr::new(10, 0, 0, last)])
            }
        };
        let connected = [
            probe(true, false, true, true),
            probe(true, false, true, true),
        ];
        for _ in 0..100 {
            assert!(!supervisor.network_changed(&connected, read(1)));
        }
        assert_eq!(reads.get(), 0, "a connected Flow never reads the addresses");
        for idle in [
            probe(false, true, true, true),
            probe(false, false, false, true),
            probe(false, false, true, false),
        ] {
            assert!(!supervisor.network_changed(&[idle], read(1)));
        }
        assert_eq!(reads.get(), 0, "no reconnect would use the addresses");

        let waiting = [
            probe(true, false, true, true),
            probe(false, false, true, true),
        ];
        assert!(supervisor.network_changed(&waiting, read(5)));
        assert_eq!(reads.get(), 1);
        assert!(
            !supervisor.network_changed(&waiting, read(5)),
            "the same list again"
        );
        assert!(
            supervisor.network_changed(&waiting, read(6)),
            "the next tick sees a refreshed list"
        );
        assert_eq!(reads.get(), 3);
    }

    #[test]
    fn the_cursor_capture_check_runs_only_near_an_armed_edge() {
        let layout = Layout::single(screen());
        let mut logic = CaptureLogic::default();
        assert!(!logic.near_edge(&layout, (1919, 540)), "nothing is armed");
        logic.set_arm("peer", config(FlowEdge::Right, FlowMode::Edge, 0, true));
        assert!(!logic.near_edge(&layout, (960, 540)));
        assert!(!logic.near_edge(&layout, (0, 540)), "an unarmed edge");
        assert!(!logic.near_edge(&layout, (1919 - REARM_PX, 540)));
        assert!(logic.near_edge(&layout, (1919 - REARM_PX + 1, 540)));
        assert!(logic.near_edge(&layout, (1919, 540)));
        assert!(
            logic.near_edge(&layout, (1925, 540)),
            "pressing past the edge"
        );
        assert!(logic.near_edge(&layout, (500, -3)), "any off-layout report");
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[tokio::test]
    async fn motion_leaves_on_the_hook_wake_merges_behind_a_slow_link_and_keeps_the_heartbeat() {
        // MOVES and the heartbeat are process-wide; only this test drives them.
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let (outgoing, mut packets) = tokio::sync::mpsc::channel(1);
        let (cancel, _) = tokio::sync::watch::channel(false);
        let link = Arc::new(Session::new(outgoing, cancel, Uuid::new_v4()));
        let (tx, rx) = unbounded_channel();
        let id = Uuid::new_v4();
        let token = {
            let mut state = core.input.lock().unwrap();
            state.flow.controller = Some(Controller {
                id,
                tx: tx.clone(),
                hook: platform::HookThread,
            });
            state.sending_to = Some("peer".into());
            let token = state
                .flow
                .begin_switch("peer", FlowEdge::Right, Instant::now(), link.clone())
                .unwrap();
            assert!(state.flow.switch.apply(SwitchEvent::Started {
                peer: "peer".into(),
                ok: true
            }));
            token
        };
        MOVES.take();
        tokio::spawn(controller(core.clone(), id, rx));
        let hook = |dx, dy| {
            if MOVES.push(dx, dy) {
                tx.send(Captured::MovesPending).unwrap();
            }
        };
        fn motion(message: Wire, token: Uuid) -> Option<(i32, i32)> {
            match message {
                Wire::Flow {
                    session,
                    packet:
                        FlowPacket::Input {
                            event: InputEvent::MoveBy { dx, dy },
                            ..
                        },
                } if session == token => Some((dx, dy)),
                _ => None,
            }
        }
        async fn next(packets: &mut tokio::sync::mpsc::Receiver<crate::network::Outgoing>) -> Wire {
            tokio::time::timeout(Duration::from_secs(2), packets.recv())
                .await
                .expect("nothing was sent")
                .unwrap()
                .message
        }
        async fn next_motion(
            packets: &mut tokio::sync::mpsc::Receiver<crate::network::Outgoing>,
            token: Uuid,
        ) -> (i32, i32) {
            for _ in 0..4 {
                if let Some(delta) = motion(next(packets).await, token) {
                    return delta;
                }
            }
            panic!("motion was not sent");
        }
        let first = next(&mut packets).await;
        assert!(matches!(
            first,
            Wire::Flow {
                packet: FlowPacket::Keepalive,
                ..
            }
        ));
        // Let the startup health tick pass; the next one is 250 ms away.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Only yields: the next health tick is far away, so the wake sends this.
        hook(7, -3);
        let mut sent = None;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            if let Ok(out) = packets.try_recv() {
                sent = motion(out.message, token);
                if sent.is_some() {
                    break;
                }
            }
        }
        assert_eq!(sent, Some((7, -3)), "the wake alone sends motion");

        // Fill the link so the next send waits for capacity.
        link.tx
            .try_send(crate::network::Outgoing {
                message: Wire::ControlStop,
                result: None,
            })
            .unwrap();
        hook(1, 1);
        tokio::time::timeout(Duration::from_secs(2), async {
            while MOVES.pending() != (0, 0) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the controller took the first move");
        for _ in 0..50 {
            hook(1, 1);
        }
        assert!(matches!(next(&mut packets).await, Wire::ControlStop));
        assert_eq!(next_motion(&mut packets, token).await, (1, 1));
        assert_eq!(
            next_motion(&mut packets, token).await,
            (50, 50),
            "motion queued behind a waiting send leaves as one packet"
        );

        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(
            platform::heartbeat_age_ms() < 700,
            "an idle visit keeps its capture heartbeat"
        );
        assert_eq!(core.input.lock().unwrap().flow.forwarding(), Some("peer"));
    }
}
