use crate::{
    auth::PendingLogin,
    identity::Identity,
    model::*,
    network::{Invite, Session},
    storage,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::Notify;

type AddressProbe = Arc<dyn Fn() -> Vec<Ipv4Addr> + Send + Sync>;

/// A list older than this is refreshed in the background on the next read. Flow's supervisor
/// reads on every health tick while a peer waits to reconnect, so a new network shows up
/// there about this long after it appears.
const ADDRESSES_REFRESH: Duration = Duration::from_millis(1500);

/// This computer's private IPv4 addresses. Listing adapters (GetAdaptersAddresses on Windows)
/// takes several milliseconds, sometimes tens, which is too slow for snapshots and Flow's
/// forwarding loop. Readers always get the cached list, and a stale one is refreshed on a
/// background thread; only the very first read probes inline. Callers that must not use a
/// stale list, such as a new invite, call `refresh`.
pub struct AddressCache {
    probe: AddressProbe,
    state: Arc<Mutex<AddressState>>,
}
/// When a probe started, on both clocks: on macOS `Instant` stops while the computer sleeps,
/// and the wall clock shows that time.
type ProbeTime = (Instant, SystemTime);
#[derive(Default)]
struct AddressState {
    list: Arc<Vec<Ipv4Addr>>,
    /// When the probe behind `list` started; `None` until the first probe.
    probed: Option<ProbeTime>,
    refreshing: bool,
}
impl AddressState {
    /// Keeps the newest probe, so a slow probe cannot replace a later one.
    fn store(&mut self, started: ProbeTime, list: Arc<Vec<Ipv4Addr>>) {
        if self.probed.is_none_or(|(at, _)| at <= started.0) {
            self.list = list;
            self.probed = Some(started);
        }
    }
}
fn probe_age((at, at_wall): ProbeTime, (now, wall): ProbeTime) -> Duration {
    // A wall clock that went back counts as stale.
    let slept = wall.duration_since(at_wall).unwrap_or(ADDRESSES_REFRESH);
    now.saturating_duration_since(at).max(slept)
}
fn unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
impl AddressCache {
    pub fn new(probe: AddressProbe) -> Self {
        Self {
            probe,
            state: Default::default(),
        }
    }
    pub fn get(&self) -> Arc<Vec<Ipv4Addr>> {
        self.get_at((Instant::now(), SystemTime::now()))
    }
    /// Probes now and blocks for it, for callers such as a new invite that must not use a
    /// stale list.
    pub fn refresh(&self) -> Arc<Vec<Ipv4Addr>> {
        self.probe_inline((Instant::now(), SystemTime::now()))
    }
    fn get_at(&self, now: ProbeTime) -> Arc<Vec<Ipv4Addr>> {
        let mut state = unpoisoned(&self.state);
        let Some(probed) = state.probed else {
            drop(state);
            return self.probe_inline(now);
        };
        if probe_age(probed, now) >= ADDRESSES_REFRESH && !state.refreshing {
            state.refreshing = self.refresh_in_background(now);
        }
        state.list.clone()
    }
    fn probe_inline(&self, started: ProbeTime) -> Arc<Vec<Ipv4Addr>> {
        let list = Arc::new((self.probe)());
        unpoisoned(&self.state).store(started, list.clone());
        list
    }
    /// Returns whether the refresh thread started.
    fn refresh_in_background(&self, started: ProbeTime) -> bool {
        let (probe, state) = (self.probe.clone(), self.state.clone());
        std::thread::Builder::new()
            .name("traplink-addresses".into())
            .spawn(move || {
                let list = Arc::new(probe());
                let mut state = unpoisoned(&state);
                state.store(started, list);
                state.refreshing = false;
            })
            .is_ok()
    }
}
/// The private IPv4 addresses in `addresses` without duplicates: 192.168/16 first, then
/// 172.16/12, then 10/8.
fn private_ipv4(addresses: impl IntoIterator<Item = IpAddr>) -> Vec<Ipv4Addr> {
    let mut addresses = addresses
        .into_iter()
        .filter_map(|ip| match ip {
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
fn probe_private_ipv4() -> Vec<Ipv4Addr> {
    private_ipv4(
        local_ip_address::list_afinet_netifas()
            .unwrap_or_default()
            .into_iter()
            .map(|(_, ip)| ip),
    )
}
fn with_port(addresses: &[Ipv4Addr], port: u16) -> Vec<String> {
    addresses.iter().map(|ip| format!("{ip}:{port}")).collect()
}

pub struct Core {
    pub directory: PathBuf,
    pub data: Mutex<Persisted>,
    pub identity: Option<Identity>,
    pub account: Mutex<Option<crate::identity::Credential>>,
    pub invite: Mutex<Option<Invite>>,
    pub sessions: Mutex<HashMap<String, Arc<Session>>>,
    pub transfers: Mutex<Vec<Transfer>>,
    /// Problems found at launch (identity or keychain) that last for the whole run.
    pub startup_warnings: Vec<String>,
    /// Runtime warnings; transient ones are cleared when resolved or dismissed.
    pub warnings: Mutex<Vec<String>>,
    /// The server revoked the sign-in. Kept apart from `warnings` so dismissing the banner
    /// does not hide the Account page's "Sign in again" notice.
    pub signed_out: AtomicBool,
    pub listening: AtomicBool,
    pub network_changed: Notify,
    pub pending_login: Mutex<Option<PendingLogin>>,
    pub auth_gate: tokio::sync::Mutex<()>,
    pub auth_epoch: AtomicU64,
    pub input: Mutex<crate::input::InputState>,
    pub clipboard: crate::clipboard::Clipboard,
    /// What each peer already holds, so Flow does not send the same clipboard again.
    pub clipboard_sync: crate::network::ClipboardLedger,
    /// Keeps the computer that has control up to date with this one's copy.
    pub clipboard_follow: crate::network::ClipboardFollow,
    pub consent: Mutex<crate::consent::ConsentState>,
    pub client: reqwest::Client,
    pub local_ipv4: AddressCache,
    pub backups: storage::BackupIndex,
}
impl Core {
    #[cfg(test)]
    pub fn for_test(directory: PathBuf, port: u16) -> Arc<Self> {
        let mut data = storage::load(
            &directory,
            directory.join("downloads").display().to_string(),
        )
        .unwrap();
        data.settings.port = port;
        data.settings.file_sharing_enabled = true;
        let key = snow::Builder::new(crate::identity::NOISE_RECONNECT.parse().unwrap())
            .generate_keypair()
            .unwrap();
        Arc::new(Self {
            directory,
            data: Mutex::new(data),
            identity: Some(Identity {
                private: key.private,
                public: key.public,
            }),
            account: Mutex::new(None),
            invite: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            transfers: Mutex::new(vec![]),
            startup_warnings: vec![],
            warnings: Mutex::new(vec![]),
            signed_out: AtomicBool::new(false),
            listening: AtomicBool::new(false),
            network_changed: Notify::new(),
            pending_login: Mutex::new(None),
            auth_gate: tokio::sync::Mutex::new(()),
            auth_epoch: AtomicU64::new(0),
            input: Mutex::new(Default::default()),
            clipboard: crate::clipboard::Clipboard::in_memory(),
            clipboard_sync: Default::default(),
            clipboard_follow: Default::default(),
            consent: Mutex::new(Default::default()),
            client: reqwest::Client::new(),
            local_ipv4: AddressCache::new(Arc::new(probe_private_ipv4)),
            backups: Default::default(),
        })
    }
    pub fn new(directory: PathBuf, downloads: String) -> Result<Arc<Self>, String> {
        let data = storage::load(&directory, downloads)?;
        let mut warnings = vec![];
        let identity = match crate::identity::identity(&data.device_id) {
            Ok(id) => Some(id),
            Err(error) => {
                warnings.push(error);
                None
            }
        };
        let account = match crate::identity::credential(&data.device_id) {
            Ok(account) => account,
            Err(error) => {
                warnings.push(error);
                None
            }
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Self {
            directory,
            data: Mutex::new(data),
            identity,
            account: Mutex::new(account),
            invite: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            transfers: Mutex::new(vec![]),
            startup_warnings: warnings,
            warnings: Mutex::new(vec![]),
            signed_out: AtomicBool::new(false),
            listening: AtomicBool::new(false),
            network_changed: Notify::new(),
            pending_login: Mutex::new(None),
            auth_gate: tokio::sync::Mutex::new(()),
            auth_epoch: AtomicU64::new(0),
            input: Mutex::new(Default::default()),
            clipboard: crate::clipboard::Clipboard::native(),
            clipboard_sync: Default::default(),
            clipboard_follow: Default::default(),
            consent: Mutex::new(Default::default()),
            client,
            local_ipv4: AddressCache::new(Arc::new(probe_private_ipv4)),
            backups: Default::default(),
        }))
    }
    pub fn warning(&self, message: String) {
        if let Ok(mut warnings) = self.warnings.lock() {
            if !warnings.contains(&message) {
                warnings.push(message);
            }
            if warnings.len() > 12 {
                warnings.remove(0);
            }
        }
    }
    /// Removes runtime warnings whose condition has been resolved.
    pub fn clear_warnings(&self, resolved: impl Fn(&str) -> bool) {
        if let Ok(mut warnings) = self.warnings.lock() {
            warnings.retain(|warning| !resolved(warning));
        }
    }
    /// Clears every runtime warning the user dismissed. Startup problems stay
    /// because they last until TrapLink restarts.
    pub fn dismiss_warnings(&self) {
        self.clear_warnings(|_| true);
    }
    /// Records that the server revoked the sign-in and shows the matching warning.
    pub fn mark_signed_out(&self) {
        self.signed_out.store(true, Ordering::Relaxed);
        self.warning(crate::auth::SIGNED_OUT_MESSAGE.into());
    }
    /// Clears the revoked sign-in state after a new sign-in or a sign-out.
    pub fn clear_signed_out(&self) {
        self.signed_out.store(false, Ordering::Relaxed);
        self.clear_warning(crate::auth::SIGNED_OUT_MESSAGE);
    }
    pub fn clear_warning(&self, message: &str) {
        if let Ok(mut warnings) = self.warnings.lock() {
            warnings.retain(|warning| warning != message);
        }
    }
    pub fn push_transfer(&self, transfer: Transfer) {
        if let Ok(mut transfers) = self.transfers.lock() {
            transfers.insert(0, transfer);
            transfers.truncate(100);
        }
    }
    pub fn transfer_status(&self, id: &str, status: &str) {
        if let Ok(mut transfers) = self.transfers.lock() {
            if let Some(t) = transfers.iter_mut().find(|t| t.id == id) {
                t.status = status.into();
            }
        }
    }
    /// Drops a copy that gave way to a newer one. Nothing failed, so the list
    /// has nothing to report.
    pub fn forget_transfer(&self, id: &str) {
        if let Ok(mut transfers) = self.transfers.lock() {
            transfers.retain(|t| t.id != id);
        }
    }
    /// This computer's LAN addresses with the current port, from the cache in `local_ipv4`.
    pub fn addresses(&self) -> Vec<String> {
        let port = self.data.lock().map(|d| d.settings.port).unwrap_or(48372);
        with_port(&self.local_ipv4.get(), port)
    }
    pub fn snapshot(&self) -> Result<Snapshot, String> {
        self.snapshot_with(false)
    }
    /// Builds a snapshot; `refresh_devices` bypasses the cached device list.
    pub fn snapshot_with(&self, refresh_devices: bool) -> Result<Snapshot, String> {
        let data = self
            .data
            .lock()
            .map_err(|_| "Settings lock is unavailable.")?
            .clone();
        let runtime = self
            .warnings
            .lock()
            .map_err(|_| "Warning lock is unavailable.")?
            .clone();
        let warnings_dismissible = !runtime.is_empty();
        let mut warnings = self.startup_warnings.clone();
        warnings.extend(
            runtime
                .into_iter()
                .filter(|w| !self.startup_warnings.contains(w)),
        );
        let inventory = if refresh_devices {
            crate::devices::inventory_cached(true)
        } else {
            crate::devices::last_inventory()
        };
        let devices = match inventory {
            Ok(devices) => devices,
            Err(error) => {
                warnings.push(error);
                vec![]
            }
        };
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| "Network lock is unavailable.")?;
        let peers = data
            .peers
            .iter()
            .map(|p| {
                let mut peer = p.peer.clone();
                peer.connected = sessions.contains_key(&peer.id);
                peer
            })
            .collect();
        drop(sessions);
        let pairing_code = self
            .invite
            .lock()
            .map_err(|_| "Pairing lock is unavailable.")?
            .as_ref()
            .filter(|i| i.expires > std::time::Instant::now())
            .map(|i| i.code.clone());
        let account = self
            .account
            .lock()
            .map_err(|_| "Account lock is unavailable.")?
            .as_ref()
            .map(|c| c.account.clone());
        let account_expired = account.is_none() && self.signed_out.load(Ordering::Relaxed);
        let local_addresses = with_port(&self.local_ipv4.get(), data.settings.port);
        let backups = self.backups.list(&self.directory);
        let transfers = self
            .transfers
            .lock()
            .map_err(|_| "Transfer lock is unavailable.")?
            .clone();
        Ok(Snapshot {
            device_id: data.device_id,
            device_name: data.settings.device_name.clone(),
            platform: platform(),
            version: env!("CARGO_PKG_VERSION").into(),
            settings: data.settings,
            devices,
            peers,
            profiles: data.profiles,
            backups,
            transfers,
            listening: self.listening.load(Ordering::Relaxed),
            local_addresses,
            pairing_code,
            account,
            account_expired,
            permissions: Permissions {
                accessibility: false,
                input_monitoring: false,
            },
            warnings,
            warnings_dismissible,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A probe that returns the current value of `list`, counts its calls and can be held
    /// until `gate` opens.
    struct FakeProbe {
        list: Mutex<Vec<Ipv4Addr>>,
        calls: AtomicUsize,
        gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    fn fake_probe(list: Vec<Ipv4Addr>) -> (Arc<FakeProbe>, AddressCache) {
        let fake = Arc::new(FakeProbe {
            list: Mutex::new(list),
            calls: AtomicUsize::new(0),
            gate: Mutex::new(None),
        });
        let probe = fake.clone();
        let cache = AddressCache::new(Arc::new(move || {
            if let Some(gate) = probe.gate.lock().unwrap().take() {
                let _ = gate.recv_timeout(Duration::from_secs(5));
            }
            probe.calls.fetch_add(1, Ordering::SeqCst);
            probe.list.lock().unwrap().clone()
        }));
        (fake, cache)
    }
    fn wait_for_refresh(cache: &AddressCache, fake: &FakeProbe, calls: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while (fake.calls.load(Ordering::SeqCst) < calls || cache.state.lock().unwrap().refreshing)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!cache.state.lock().unwrap().refreshing);
        assert_eq!(fake.calls.load(Ordering::SeqCst), calls);
    }
    const A: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);
    const B: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 7);
    fn clocks() -> ProbeTime {
        (Instant::now(), SystemTime::now())
    }
    fn after((at, wall): ProbeTime, elapsed: Duration) -> ProbeTime {
        (at + elapsed, wall + elapsed)
    }

    #[test]
    fn fresh_addresses_come_from_the_cache_without_a_probe() {
        let (fake, cache) = fake_probe(vec![A]);
        let start = clocks();
        let first = cache.get_at(start);
        assert_eq!(*first, vec![A]);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "the first read probes inline"
        );
        let again = cache.get_at(after(start, Duration::from_secs(1)));
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stale_addresses_are_returned_at_once_and_refreshed_in_the_background() {
        let (fake, cache) = fake_probe(vec![A]);
        let start = clocks();
        cache.get_at(start);
        *fake.list.lock().unwrap() = vec![B];
        // Hold the background probe to show the stale read does not wait for it.
        let (open, gate) = std::sync::mpsc::channel();
        *fake.gate.lock().unwrap() = Some(gate);
        let stale_at = after(start, Duration::from_secs(2));
        let timer = Instant::now();
        assert_eq!(*cache.get_at(stale_at), vec![A]);
        assert_eq!(*cache.get_at(stale_at), vec![A]);
        assert!(timer.elapsed() < Duration::from_secs(1));
        open.send(()).unwrap();
        wait_for_refresh(&cache, &fake, 2);
        assert_eq!(
            *cache.get_at(after(stale_at, Duration::from_millis(100))),
            vec![B]
        );
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "one refresh per stale period"
        );
    }

    #[test]
    fn a_warm_cache_never_probes_inline_even_after_a_long_idle() {
        let (fake, cache) = fake_probe(vec![A]);
        let start = clocks();
        cache.get_at(start);
        *fake.list.lock().unwrap() = vec![B];
        let (open, gate) = std::sync::mpsc::channel();
        *fake.gate.lock().unwrap() = Some(gate);
        let timer = Instant::now();
        let idle = after(start, Duration::from_secs(3600));
        assert_eq!(*cache.get_at(idle), vec![A], "the old list, at once");
        assert!(timer.elapsed() < Duration::from_secs(1));
        open.send(()).unwrap();
        wait_for_refresh(&cache, &fake, 2);
        assert_eq!(*cache.get_at(idle), vec![B]);
    }

    #[test]
    fn time_asleep_on_the_wall_clock_makes_the_list_stale() {
        let (fake, cache) = fake_probe(vec![A]);
        let (at, wall) = clocks();
        cache.get_at((at, wall));
        *fake.list.lock().unwrap() = vec![B];
        // A monotonic clock that stood still while the computer slept for an hour.
        let woke = (
            at + Duration::from_millis(10),
            wall + Duration::from_secs(3600),
        );
        assert_eq!(*cache.get_at(woke), vec![A]);
        wait_for_refresh(&cache, &fake, 2);
        assert_eq!(*cache.get_at(woke), vec![B]);
    }

    #[test]
    fn an_explicit_refresh_probes_even_when_the_cache_is_fresh() {
        let (fake, cache) = fake_probe(vec![A]);
        cache.get();
        *fake.list.lock().unwrap() = vec![B];
        assert_eq!(*cache.refresh(), vec![B]);
        assert_eq!(*cache.get(), vec![B]);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_slow_probe_cannot_replace_a_newer_one() {
        let start = clocks();
        let later = after(start, Duration::from_secs(1));
        let mut state = AddressState::default();
        state.store(later, Arc::new(vec![B]));
        state.store(start, Arc::new(vec![A]));
        assert_eq!(*state.list, vec![B]);
        assert_eq!(state.probed, Some(later));
    }

    #[test]
    fn only_private_ipv4_addresses_are_listed_in_lan_order() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let list = private_ipv4([
            ip("10.0.0.5"),
            ip("8.8.8.8"),
            ip("192.168.1.2"),
            ip("::1"),
            ip("fe80::1"),
            ip("172.16.0.3"),
            ip("192.168.1.2"),
            ip("127.0.0.1"),
            ip("169.254.1.1"),
        ]);
        assert_eq!(
            list,
            vec![
                Ipv4Addr::new(192, 168, 1, 2),
                Ipv4Addr::new(172, 16, 0, 3),
                Ipv4Addr::new(10, 0, 0, 5)
            ]
        );
        assert_eq!(with_port(&list[..1], 48372), vec!["192.168.1.2:48372"]);
    }

    #[test]
    fn snapshot_lists_backups_written_and_removed_since_the_last_one() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        assert!(core.snapshot().unwrap().backups.is_empty());
        let settings = core.data.lock().unwrap().settings.clone();
        let doc = storage::BackupDocument {
            format: "traplink-backup".into(),
            version: 1,
            backup: Backup {
                id: uuid::Uuid::new_v4().to_string(),
                name: "Desk".into(),
                created_at: now(),
                profile_count: 0,
            },
            settings,
            profiles: vec![],
        };
        let path = storage::backup_path(&core.directory, &doc.backup.id).unwrap();
        storage::write_document(&path, &doc).unwrap();
        let listed = core.snapshot().unwrap().backups;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Desk");
        std::fs::remove_file(&path).unwrap();
        assert!(core.snapshot().unwrap().backups.is_empty());
    }

    fn stats(label: &str, mut samples: Vec<Duration>) {
        samples.sort();
        let total: Duration = samples.iter().sum();
        let mean = total / samples.len() as u32;
        let p95 = samples[(samples.len() * 95).div_ceil(100) - 1];
        println!(
            "{label}: n={} mean={:.2} ms p95={:.2} ms max={:.2} ms",
            samples.len(),
            mean.as_secs_f64() * 1000.0,
            p95.as_secs_f64() * 1000.0,
            samples.last().unwrap().as_secs_f64() * 1000.0
        );
    }

    #[test]
    fn resolved_and_dismissed_warnings_are_removed() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        core.warning("Cannot listen on LAN port 1: in use".into());
        core.warning("Remapping could not be updated: x".into());
        core.clear_warnings(|w| w.starts_with("Cannot listen on LAN port"));
        assert_eq!(
            *core.warnings.lock().unwrap(),
            vec!["Remapping could not be updated: x".to_string()]
        );
        core.dismiss_warnings();
        assert!(core.warnings.lock().unwrap().is_empty());
    }

    #[test]
    fn dismissing_warnings_keeps_the_revoked_sign_in_notice() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        core.mark_signed_out();
        assert!(core.snapshot().unwrap().account_expired);
        core.dismiss_warnings();
        let snapshot = core.snapshot().unwrap();
        assert!(snapshot.account_expired);
        assert!(!snapshot
            .warnings
            .iter()
            .any(|w| w == crate::auth::SIGNED_OUT_MESSAGE));
        core.clear_signed_out();
        assert!(!core.snapshot().unwrap().account_expired);
    }

    #[tokio::test]
    async fn lan_port_warning_clears_once_the_listener_binds() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = blocker.local_addr().unwrap().port();
        let core = Core::for_test(directory.path().to_path_buf(), port);
        let listener = tokio::spawn(crate::network::listen(core.clone()));
        let lan_warning = |core: &Core| {
            core.warnings
                .lock()
                .unwrap()
                .iter()
                .any(|w| w.starts_with("Cannot listen on LAN port"))
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lan_warning(&core) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(lan_warning(&core));
        drop(blocker);
        core.network_changed.notify_one();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !core.listening.load(Ordering::Relaxed) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(core.listening.load(Ordering::Relaxed));
        assert!(!lan_warning(&core));
        listener.abort();
    }

    /// Compare the full snapshot paths on the same machine with warm network
    /// addresses. A forced enumeration represents the former cold HID miss.
    #[test]
    #[ignore]
    fn desktop_ready_benchmark() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        core.addresses();
        let mut blocking = Vec::new();
        let mut independent = Vec::new();
        for _ in 0..9 {
            let start = Instant::now();
            let fresh = core.snapshot_with(true).unwrap();
            blocking.push(start.elapsed());
            let start = Instant::now();
            let cached = core.snapshot().unwrap();
            independent.push(start.elapsed());
            assert_eq!(fresh.devices.len(), cached.devices.len());
            assert_eq!(fresh.warnings, cached.warnings);
        }
        stats("snapshot with HID miss", blocking);
        stats("snapshot independent of HID", independent);
    }

    /// Measures the snapshot path on this machine's real HID devices.
    /// Run with `cargo test --release snapshot_latency_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn snapshot_latency_benchmark() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        core.snapshot().unwrap();
        let runs = 40;
        let enumerate = (0..runs)
            .map(|_| {
                let start = Instant::now();
                crate::devices::inventory().unwrap();
                start.elapsed()
            })
            .collect();
        stats("full HID enumeration", enumerate);
        let probe = (0..runs)
            .map(|_| {
                let start = Instant::now();
                probe_private_ipv4();
                start.elapsed()
            })
            .collect();
        stats("network adapter probe", probe);
        let cached = (0..runs)
            .map(|_| {
                let start = Instant::now();
                core.addresses();
                start.elapsed()
            })
            .collect();
        stats("Core::addresses (cached)", cached);
        let snapshot = (0..runs)
            .map(|_| {
                let start = Instant::now();
                core.snapshot().unwrap();
                start.elapsed()
            })
            .collect();
        stats("Core::snapshot", snapshot);
        let busy = (0..5)
            .map(|_| {
                let (release, hold) = std::sync::mpsc::channel::<()>();
                let job = std::thread::spawn(move || {
                    crate::hid_thread::run(move || {
                        let _ = hold.recv_timeout(Duration::from_secs(5));
                    })
                });
                std::thread::sleep(Duration::from_millis(50));
                let releaser = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1000));
                    let _ = release.send(());
                });
                let start = Instant::now();
                core.snapshot().unwrap();
                let elapsed = start.elapsed();
                releaser.join().unwrap();
                job.join().unwrap().unwrap();
                elapsed
            })
            .collect();
        stats("Core::snapshot behind a 1 s HID job", busy);
    }
}
