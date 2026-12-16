use crate::model::Device;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// Age for a list made right after the signature changed (see `Entry`)
/// and the general inventory cache without a device-change signature.
const INVENTORY_TTL: Duration = Duration::from_secs(12);
/// Without a signature, the Devices page (which asks every 2 s to follow plug and unplug)
/// accepts a list only this old, so a new device shows up within a few seconds there too.
const DEVICES_PAGE_TTL: Duration = Duration::from_secs(4);
/// With an unchanged signature (Windows), the list is enumerated again only after this long.
/// It catches what the interface list cannot show, such as a Bluetooth LE keyboard
/// reconnecting on a devnode that stayed present, or a renamed device.
const SIGNATURE_TTL: Duration = Duration::from_secs(120);

struct Entry {
    at: Instant,
    /// Signature of the present HID interfaces, taken just before this list was enumerated.
    signature: Option<u64>,
    /// The same signature was seen by the previous enumeration. A list made right after a
    /// change is confirmed once more, in case a new device was not ready to answer yet.
    settled: bool,
    /// Order in which this enumeration started.
    seq: u64,
    devices: Vec<Device>,
}

impl Entry {
    /// `unsigned_ttl` is the longest age accepted when there is no signature.
    fn fresh(&self, now: Instant, signature: Option<u64>, unsigned_ttl: Duration) -> bool {
        let age = now.saturating_duration_since(self.at);
        match (signature, self.signature) {
            (Some(current), Some(stored)) if self.settled => {
                current == stored && age < SIGNATURE_TTL
            }
            (Some(current), Some(stored)) => current == stored && age < INVENTORY_TTL,
            _ => age < unsigned_ttl,
        }
    }
}

struct CacheState {
    entry: Option<Entry>,
    /// Number of enumerations started.
    started: u64,
}

struct InventoryCache {
    state: Mutex<CacheState>,
    /// Held while enumerating, so concurrent misses share one enumeration.
    flight: Mutex<()>,
}

impl InventoryCache {
    const fn new() -> Self {
        Self {
            state: Mutex::new(CacheState {
                entry: None,
                started: 0,
            }),
            flight: Mutex::new(()),
        }
    }
}

static INVENTORY_CACHE: InventoryCache = InventoryCache::new();

#[derive(Clone)]
struct Collection {
    id: String,
    physical_id: String,
    name: String,
    vendor_id: u16,
    product_id: u16,
    transport: String,
    serial: Option<String>,
    manufacturer: Option<String>,
    usage_page: u16,
    usage: u16,
}
fn path_id(path: &[u8]) -> String {
    Sha256::digest(path)[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn hidpp_candidate(c: &Collection) -> bool {
    c.vendor_id == 0x046d
        && !(0xc500..=0xc5ff).contains(&c.product_id)
        && ((c.usage_page == 0xff00 && [1, 2].contains(&c.usage))
            || (c.usage_page == 0xff43 && c.usage == 0x0202))
}
fn input_kind(c: &Collection) -> Option<&'static str> {
    match (c.usage_page, c.usage) {
        (1, 2) => Some("mouse"),
        (1, 6) => Some("keyboard"),
        _ => None,
    }
}
fn grouped_inventory(collections: Vec<Collection>) -> Vec<Device> {
    let mut groups: BTreeMap<String, Vec<Collection>> = BTreeMap::new();
    for c in collections {
        groups
            .entry(format!(
                "{}:{:04x}:{:04x}",
                c.physical_id, c.vendor_id, c.product_id
            ))
            .or_default()
            .push(c);
    }
    let mut devices = vec![];
    for mut group in groups.into_values() {
        let kinds: BTreeSet<String> = group
            .iter()
            .filter_map(input_kind)
            .map(str::to_owned)
            .collect();
        if kinds.is_empty() {
            continue;
        }
        group.sort_by_key(|c| {
            (
                if hidpp_candidate(c) {
                    if c.usage == 1 {
                        1
                    } else {
                        0
                    }
                } else if input_kind(c).is_some() {
                    2
                } else {
                    3
                },
                c.id.clone(),
            )
        });
        let canonical = &group[0];
        let display = group
            .iter()
            .find(|c| input_kind(c).is_some())
            .unwrap_or(canonical);
        let mut capabilities = vec!["read-only-inventory".into()];
        capabilities.extend(kinds.iter().cloned());
        if group.iter().any(hidpp_candidate) {
            capabilities.push("hidpp-settings-candidate".into());
        }
        devices.push(Device {
            id: canonical.id.clone(),
            name: display.name.clone(),
            vendor_id: display.vendor_id,
            product_id: display.product_id,
            transport: display.transport.clone(),
            serial_number: display.serial.clone(),
            manufacturer: display.manufacturer.clone(),
            is_logitech: display.vendor_id == 0x046d,
            capabilities,
            input_kinds: kinds.into_iter().collect(),
        });
    }
    devices.sort_by(|a, b| {
        b.is_logitech
            .cmp(&a.is_logitech)
            .then(a.name.cmp(&b.name))
            .then(a.id.cmp(&b.id))
    });
    devices
}
pub fn inventory() -> Result<Vec<Device>, String> {
    crate::hid_thread::run(inventory_now)?
}

/// Device list for snapshots. Enumerating HID devices is slow (it opens every interface
/// and reads its strings) and shares the HID thread with HID++ requests, so the list is
/// reused while the set of present HID interfaces is unchanged. Windows notifies
/// us of changes. Elsewhere a short TTL applies.
/// `force` always enumerates (explicit refresh from the Devices page).
pub fn inventory_cached(force: bool) -> Result<Vec<Device>, String> {
    inventory_within(force, INVENTORY_TTL)
}
fn inventory_within(force: bool, unsigned_ttl: Duration) -> Result<Vec<Device>, String> {
    cached_within(
        &INVENTORY_CACHE,
        Instant::now(),
        force,
        crate::hid_thread::busy(),
        interface_signature,
        inventory,
        unsigned_ttl,
    )
}

/// General snapshots only include the last completed inventory. They never
/// start a scan or wait on the HID thread, even during the first enumeration.
pub fn last_inventory() -> Result<Vec<Device>, String> {
    let state = INVENTORY_CACHE
        .state
        .lock()
        .map_err(|_| "Device list lock is unavailable.")?;
    Ok(state
        .entry
        .as_ref()
        .map(|entry| entry.devices.clone())
        .unwrap_or_default())
}

/// Only views that show devices poll for plug and unplug.
#[tauri::command]
pub async fn get_devices(force: Option<bool>) -> Result<Vec<Device>, String> {
    tokio::task::spawn_blocking(move || inventory_within(force.unwrap_or(false), DEVICES_PAGE_TTL))
        .await
        .map_err(|_| "Device inventory task failed.".to_string())?
}

#[cfg(test)]
fn cached(
    cache: &InventoryCache,
    now: Instant,
    force: bool,
    hid_busy: bool,
    signature: impl Fn() -> Option<u64>,
    enumerate: impl FnOnce() -> Result<Vec<Device>, String>,
) -> Result<Vec<Device>, String> {
    cached_within(
        cache,
        now,
        force,
        hid_busy,
        signature,
        enumerate,
        INVENTORY_TTL,
    )
}

fn cached_within(
    cache: &InventoryCache,
    now: Instant,
    force: bool,
    hid_busy: bool,
    signature: impl Fn() -> Option<u64>,
    enumerate: impl FnOnce() -> Result<Vec<Device>, String>,
    unsigned_ttl: Duration,
) -> Result<Vec<Device>, String> {
    fn unavailable<T>(_: T) -> String {
        "Device list lock is unavailable.".into()
    }
    let arrival = {
        let state = cache.state.lock().map_err(unavailable)?;
        if !force {
            if let Some(entry) = &state.entry {
                // While another HID job is queued or running, the last list is better
                // than blocking the device list behind it.
                if hid_busy || entry.fresh(now, signature(), unsigned_ttl) {
                    return Ok(entry.devices.clone());
                }
            }
        }
        state.started
    };
    // Single flight: wait for an enumeration already running instead of queueing another.
    let _flight = cache.flight.lock().unwrap_or_else(PoisonError::into_inner);
    let current = signature();
    let seq = {
        let mut state = cache.state.lock().map_err(unavailable)?;
        if let Some(entry) = &state.entry {
            // A forced refresh only reuses an enumeration that started after it was asked for.
            let joined = if force {
                entry.seq > arrival
            } else {
                entry.fresh(now, current, unsigned_ttl)
            };
            if joined {
                return Ok(entry.devices.clone());
            }
        }
        state.started += 1;
        state.started
    };
    let devices = enumerate()?;
    let mut state = cache.state.lock().map_err(unavailable)?;
    let settled = current.is_some()
        && state
            .entry
            .as_ref()
            .is_some_and(|previous| previous.signature == current);
    state.entry = Some(Entry {
        at: now,
        signature: current,
        settled,
        seq,
        devices: devices.clone(),
    });
    Ok(devices)
}

fn inventory_now() -> Result<Vec<Device>, String> {
    let collections = crate::hid_thread::with_api(|api, fresh| {
        if !fresh {
            api.refresh_devices()?;
        }
        crate::hidpp::remember_targets(api.device_list());
        Ok::<_, hidapi::HidError>(api.device_list().map(collection).collect::<Vec<_>>())
    })
    .and_then(|collections| collections)
    .map_err(|e| format!("HID inventory unavailable: {e}"))?;
    let devices = grouped_inventory(collections);
    crate::hidpp::retain_readings(&devices);
    Ok(devices)
}

fn collection(info: &hidapi::DeviceInfo) -> Collection {
    let path = info.path().to_string_lossy();
    Collection {
        id: path_id(info.path().to_bytes()),
        physical_id: physical_identity(&path),
        name: info
            .product_string()
            .filter(|s| !s.is_empty())
            .unwrap_or("Connected input device")
            .into(),
        vendor_id: info.vendor_id(),
        product_id: info.product_id(),
        transport: format!("{:?}", info.bus_type()).to_lowercase(),
        serial: info
            .serial_number()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        manufacturer: info.manufacturer_string().map(str::to_owned),
        usage_page: info.usage_page(),
        usage: info.usage(),
    }
}

#[cfg(windows)]
const HID_INTERFACE: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);

/// Register before the first enumeration. A change during enumeration makes
/// that result stale on the very next poll. The callback and cache both live
/// for the process lifetime. Never touch a device or take a lock in the callback.
#[cfg(target_os = "windows")]
fn interface_signature() -> Option<u64> {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    };
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    static WATCHING: OnceLock<bool> = OnceLock::new();
    static GENERATION: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" fn changed(
        _: HCMNOTIFICATION,
        _: *const std::ffi::c_void,
        _: CM_NOTIFY_ACTION,
        _: *const CM_NOTIFY_EVENT_DATA,
        _: u32,
    ) -> u32 {
        GENERATION.fetch_add(1, Ordering::Relaxed);
        0
    }
    if *WATCHING.get_or_init(|| {
        let mut filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEINTERFACE,
            ..Default::default()
        };
        filter.u.DeviceInterface.ClassGuid = HID_INTERFACE;
        let mut handle = std::ptr::null_mut();
        unsafe {
            CM_Register_Notification(&filter, std::ptr::null(), Some(changed), &mut handle)
                == CR_SUCCESS
        }
    }) {
        Some(GENERATION.load(Ordering::Relaxed))
    } else {
        polled_signature()
    }
}

/// Fallback if Configuration Manager cannot deliver notifications.
#[cfg(windows)]
fn polled_signature() -> Option<u64> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    // The list can grow between the size query and the read; retry a few times.
    for _ in 0..4 {
        let mut length = 0u32;
        let result = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut length,
                &HID_INTERFACE,
                std::ptr::null(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result != CR_SUCCESS || length == 0 {
            return None;
        }
        let mut list = vec![0u16; length as usize];
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                &HID_INTERFACE,
                std::ptr::null(),
                list.as_mut_ptr(),
                length,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        match result {
            CR_SUCCESS => return Some(list_signature(&list)),
            CR_BUFFER_SMALL => continue,
            _ => return None,
        }
    }
    None
}

/// No cheap change check here: the TTL decides when to enumerate again.
#[cfg(not(target_os = "windows"))]
fn interface_signature() -> Option<u64> {
    None
}

/// Order-independent hash of a NUL-separated (multi-sz) list of interface paths.
#[cfg(any(target_os = "windows", test))]
fn list_signature(list: &[u16]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut paths: Vec<&[u16]> = list
        .split(|unit| *unit == 0)
        .filter(|path| !path.is_empty())
        .collect();
    paths.sort_unstable();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    paths.hash(&mut hasher);
    hasher.finish()
}
fn physical_identity(path: &str) -> String {
    #[cfg(target_os = "windows")]
    if let Some(container) = windows_container(path) {
        return format!("container:{container}");
    }
    #[cfg(target_os = "macos")]
    if let Some(identity) = macos_physical_identity(path) {
        return identity;
    }
    unresolved_identity(path)
}

fn unresolved_identity(path: &str) -> String {
    format!("path:{path}")
}

#[cfg(target_os = "macos")]
fn macos_physical_identity(path: &str) -> Option<String> {
    use std::ffi::{c_char, c_void};
    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IORegistryEntryIDMatching(entry_id: u64) -> *mut c_void;
        fn IOServiceGetMatchingService(port: u32, matching: *mut c_void) -> u32;
        fn IORegistryEntryGetParentEntry(entry: u32, plane: *const c_char, parent: *mut u32)
            -> i32;
        fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> i32;
        fn IOObjectConformsTo(entry: u32, class: *const c_char) -> u32;
        fn IOObjectRelease(entry: u32) -> i32;
    }
    let id = path.strip_prefix("DevSrvsID:")?.parse::<u64>().ok()?;
    let matching = unsafe { IORegistryEntryIDMatching(id) };
    if matching.is_null() {
        return None;
    }
    let mut entry = unsafe { IOServiceGetMatchingService(0, matching) };
    if entry == 0 {
        return None;
    }
    for _ in 0..12 {
        let physical = unsafe {
            IOObjectConformsTo(entry, c"IOUSBHostDevice".as_ptr()) != 0
                || IOObjectConformsTo(entry, c"IOUSBDevice".as_ptr()) != 0
                || IOObjectConformsTo(entry, c"IOBluetoothHIDDriver".as_ptr()) != 0
        };
        if physical {
            let mut physical_id = 0;
            let result = unsafe { IORegistryEntryGetRegistryEntryID(entry, &mut physical_id) };
            unsafe { IOObjectRelease(entry) };
            return (result == 0).then(|| format!("ioreg:{physical_id}"));
        }
        let mut parent = 0;
        let result =
            unsafe { IORegistryEntryGetParentEntry(entry, c"IOService".as_ptr(), &mut parent) };
        unsafe { IOObjectRelease(entry) };
        if result != 0 || parent == 0 {
            return None;
        }
        entry = parent;
    }
    unsafe { IOObjectRelease(entry) };
    None
}
#[cfg(target_os = "windows")]
fn windows_container(path: &str) -> Option<String> {
    use windows_sys::Win32::Devices::{DeviceAndDriverInstallation::*, Properties::*};
    let path: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut instance = [0u16; 1024];
    let mut size = (instance.len() * 2) as u32;
    let mut kind = 0;
    let result = unsafe {
        CM_Get_Device_Interface_PropertyW(
            path.as_ptr(),
            &DEVPKEY_Device_InstanceId,
            &mut kind,
            instance.as_mut_ptr().cast(),
            &mut size,
            0,
        )
    };
    if result != CR_SUCCESS || kind != DEVPROP_TYPE_STRING {
        return None;
    }
    let mut node = 0;
    if unsafe { CM_Locate_DevNodeW(&mut node, instance.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) }
        != CR_SUCCESS
    {
        return None;
    }
    for _ in 0..4 {
        let mut bytes = [0u8; 16];
        let mut len = 16;
        let mut ty = 0;
        let result = unsafe {
            CM_Get_DevNode_PropertyW(
                node,
                &DEVPKEY_Device_ContainerId,
                &mut ty,
                bytes.as_mut_ptr(),
                &mut len,
                0,
            )
        };
        if result == CR_SUCCESS
            && ty == DEVPROP_TYPE_GUID
            && len == 16
            && bytes.iter().any(|b| *b != 0)
        {
            return Some(bytes.iter().map(|b| format!("{b:02x}")).collect());
        }
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            return None;
        }
        node = parent;
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;
    fn collection(physical: &str, id: &str, name: &str, usage_page: u16, usage: u16) -> Collection {
        Collection {
            id: id.into(),
            physical_id: physical.into(),
            name: name.into(),
            vendor_id: 0x046d,
            product_id: 0xb123,
            transport: "usb".into(),
            serial: None,
            manufacturer: None,
            usage_page,
            usage,
        }
    }
    #[test]
    fn input_only_and_vendor_canonical() {
        let devices = grouped_inventory(vec![
            collection("a", "keys", "Keyboard", 1, 6),
            collection("a", "vendor", "Keyboard", 0xff00, 2),
            collection("a", "media", "Keyboard", 0x0c, 1),
            collection("mic", "microphone", "Microphone", 0x0c, 1),
            collection("b", "mouse", "Mouse", 1, 2),
        ]);
        assert_eq!(devices.len(), 2);
        let keyboard = devices.iter().find(|d| d.name == "Keyboard").unwrap();
        assert_eq!(keyboard.id, "vendor");
        assert_eq!(keyboard.input_kinds, vec!["keyboard"]);
    }
    fn device(id: &str) -> Device {
        grouped_inventory(vec![collection(id, id, id, 1, 2)])
            .pop()
            .unwrap()
    }

    fn counted<'a>(
        calls: &'a std::sync::atomic::AtomicU32,
        id: &'static str,
    ) -> impl FnOnce() -> Result<Vec<Device>, String> + 'a {
        move || {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![device(id)])
        }
    }
    fn no_signature() -> Option<u64> {
        None
    }

    #[test]
    fn snapshot_inventory_is_cached_until_ttl_or_forced() {
        let cache = InventoryCache::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let count = || calls.load(std::sync::atomic::Ordering::SeqCst);
        let enumerate = |id| counted(&calls, id);
        let start = Instant::now();
        let first = cached(&cache, start, false, false, no_signature, enumerate("a")).unwrap();
        let second = cached(
            &cache,
            start + Duration::from_secs(5),
            false,
            false,
            no_signature,
            enumerate("b"),
        );
        assert_eq!(count(), 1);
        assert_eq!(first[0].id, second.unwrap()[0].id);
        let later = start + INVENTORY_TTL + Duration::from_secs(1);
        let refreshed = cached(&cache, later, false, false, no_signature, enumerate("c")).unwrap();
        assert_eq!((count(), refreshed[0].name.as_str()), (2, "c"));
        let forced = cached(&cache, later, true, false, no_signature, enumerate("d")).unwrap();
        assert_eq!((count(), forced[0].name.as_str()), (3, "d"));
        let busy = cached(
            &cache,
            later + INVENTORY_TTL * 3,
            false,
            true,
            no_signature,
            enumerate("e"),
        );
        assert_eq!((count(), busy.unwrap()[0].name.as_str()), (3, "d"));
    }

    #[test]
    fn the_devices_page_takes_a_shorter_age_without_a_signature() {
        let cache = InventoryCache::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let start = Instant::now();
        cached(
            &cache,
            start,
            false,
            false,
            no_signature,
            counted(&calls, "a"),
        )
        .unwrap();
        let page = |at, id| {
            cached_within(
                &cache,
                at,
                false,
                false,
                no_signature,
                counted(&calls, id),
                DEVICES_PAGE_TTL,
            )
            .unwrap()
        };
        assert_eq!(page(start + Duration::from_secs(2), "b")[0].name, "a");
        let plugged = start + DEVICES_PAGE_TTL + Duration::from_millis(1);
        assert_eq!(page(plugged, "c")[0].name, "c", "listed again for the page");
        // Snapshots keep their longer age and reuse the page's list.
        let snapshot = cached(
            &cache,
            plugged + Duration::from_secs(8),
            false,
            false,
            no_signature,
            counted(&calls, "d"),
        )
        .unwrap();
        assert_eq!(snapshot[0].name, "c");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn snapshot_inventory_errors_are_not_cached() {
        let cache = InventoryCache::new();
        let start = Instant::now();
        assert!(cached(&cache, start, false, false, || Some(1), || Err("x".into())).is_err());
        assert!(cache.state.lock().unwrap().entry.is_none());
        let devices = cached(
            &cache,
            start,
            false,
            true,
            || Some(1),
            || Ok(vec![device("a")]),
        )
        .unwrap();
        assert_eq!(devices.len(), 1);
    }

    /// Polls every 5 s (plus timer lateness) like the app's snapshot timer.
    fn polls(count: u32) -> impl Iterator<Item = Duration> {
        (0..count).map(|i| Duration::from_secs(5 * i as u64) + Duration::from_millis(i as u64))
    }

    #[test]
    fn ttl_without_signature_enumerates_at_most_every_third_poll() {
        let cache = InventoryCache::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let start = Instant::now();
        for offset in polls(20) {
            cached(
                &cache,
                start + offset,
                false,
                false,
                no_signature,
                counted(&calls, "a"),
            )
            .unwrap();
        }
        // Polls 0, 15, 30, ... 90 s: 7 of 20, instead of every other poll with a 10 s TTL.
        assert_eq!(calls.into_inner(), 7);
    }

    #[test]
    fn unchanged_signature_skips_enumeration_and_a_change_enumerates_once() {
        let cache = InventoryCache::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let start = Instant::now();
        for offset in polls(20) {
            cached(
                &cache,
                start + offset,
                false,
                false,
                || Some(7),
                counted(&calls, "a"),
            )
            .unwrap();
        }
        // The first list plus one confirmation once it is INVENTORY_TTL old.
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        // A device is plugged in: the next poll enumerates, and the new list is confirmed
        // once more after INVENTORY_TTL. Nothing else enumerates within SIGNATURE_TTL.
        let changed = start + Duration::from_secs(100);
        for offset in polls(20) {
            let devices = cached(
                &cache,
                changed + offset,
                false,
                false,
                || Some(8),
                counted(&calls, "b"),
            )
            .unwrap();
            assert_eq!(devices[0].id, "b");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
        // The backstop still enumerates a settled list eventually.
        let late = changed + SIGNATURE_TTL + Duration::from_secs(30);
        cached(&cache, late, false, false, || Some(8), counted(&calls, "c")).unwrap();
        assert_eq!(calls.into_inner(), 5);
    }

    #[test]
    fn concurrent_misses_share_one_enumeration() {
        let cache = InventoryCache::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let start = Instant::now();
        let (cache, calls) = (&cache, &calls);
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                cached(
                    cache,
                    start,
                    false,
                    false,
                    || Some(1),
                    move || {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        started.send(()).unwrap();
                        hold.recv().unwrap();
                        Ok(vec![device("prewarm")])
                    },
                )
            });
            wait_started.recv().unwrap();
            // A snapshot arrives with an empty cache while the prewarm is enumerating.
            let second = scope.spawn(move || {
                cached(
                    cache,
                    start,
                    false,
                    false,
                    || Some(1),
                    counted(calls, "second"),
                )
            });
            std::thread::sleep(Duration::from_millis(100));
            release.send(()).unwrap();
            assert_eq!(first.join().unwrap().unwrap()[0].id, "prewarm");
            assert_eq!(second.join().unwrap().unwrap()[0].id, "prewarm");
        });
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn forced_refresh_does_not_reuse_an_enumeration_that_started_earlier() {
        let cache = InventoryCache::new();
        let calls = std::sync::atomic::AtomicU32::new(0);
        let (started, wait_started) = std::sync::mpsc::channel();
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let start = Instant::now();
        let (cache, calls) = (&cache, &calls);
        std::thread::scope(|scope| {
            let poll = scope.spawn(move || {
                cached(
                    cache,
                    start,
                    false,
                    false,
                    || Some(1),
                    move || {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        started.send(()).unwrap();
                        hold.recv().unwrap();
                        Ok(vec![device("before-click")])
                    },
                )
            });
            wait_started.recv().unwrap();
            let forced = scope.spawn(move || {
                cached(
                    cache,
                    start,
                    true,
                    true,
                    || Some(1),
                    counted(calls, "after-click"),
                )
            });
            std::thread::sleep(Duration::from_millis(50));
            release.send(()).unwrap();
            poll.join().unwrap().unwrap();
            assert_eq!(forced.join().unwrap().unwrap()[0].id, "after-click");
        });
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn interface_list_signature_ignores_order_and_sees_changes() {
        let list = |paths: &[&str]| -> Vec<u16> {
            let mut units: Vec<u16> = paths
                .iter()
                .flat_map(|path| path.encode_utf16().chain(Some(0)))
                .collect();
            units.push(0);
            units
        };
        let a = list_signature(&list(&["\\\\?\\hid#a", "\\\\?\\hid#b"]));
        assert_eq!(a, list_signature(&list(&["\\\\?\\hid#b", "\\\\?\\hid#a"])));
        assert_ne!(a, list_signature(&list(&["\\\\?\\hid#a"])));
        assert_ne!(
            a,
            list_signature(&list(&["\\\\?\\hid#a", "\\\\?\\hid#b", "\\\\?\\hid#c"]))
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_interface_signature_is_stable_without_changes() {
        let first = interface_signature().expect("HID interface list");
        assert_eq!(interface_signature(), Some(first));
    }

    /// Measures the change check and a steady-state poll on this machine's real devices.
    /// Run with `cargo test --release inventory_poll_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn inventory_poll_benchmark() {
        #[cfg(windows)]
        {
            // Interleave identical warm inventory polls, changing only the
            // source of the signature. Include cloning the real device list.
            let old = InventoryCache::new();
            let new = InventoryCache::new();
            let poll = |cache: &InventoryCache, signature: fn() -> Option<u64>| {
                cached_within(
                    cache,
                    Instant::now(),
                    false,
                    crate::hid_thread::busy(),
                    signature,
                    inventory,
                    INVENTORY_TTL,
                )
                .unwrap()
            };
            poll(&old, polled_signature);
            poll(&new, interface_signature);
            let mut samples = [[Duration::ZERO; 21]; 2];
            for i in 0..21 {
                for j in [i % 2, 1 - i % 2] {
                    let start = Instant::now();
                    for _ in 0..50 {
                        std::hint::black_box(if j == 0 {
                            poll(&old, polled_signature)
                        } else {
                            poll(&new, interface_signature)
                        });
                    }
                    samples[j][i] = start.elapsed() / 50;
                }
            }
            for (label, mut times) in ["polling", "notifications"].into_iter().zip(samples) {
                times.sort_unstable();
                println!("{label}: {:?} per warm inventory (median)", times[10]);
            }
        }
        let start = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(interface_signature());
        }
        println!("interface signature: {:?} per call", start.elapsed() / 1000);
        let start = Instant::now();
        inventory().unwrap();
        println!("full enumeration: {:?}", start.elapsed());
        inventory_cached(true).unwrap();
        let start = Instant::now();
        for _ in 0..100 {
            inventory_cached(false).unwrap();
        }
        println!("steady-state poll: {:?} per call", start.elapsed() / 100);
    }

    #[test]
    fn raw_present_inventory_smoke() {
        let inventory = inventory().unwrap();
        assert!(inventory.iter().all(|d| !d.input_kinds.is_empty()));
        assert!(inventory.iter().all(|d| d
            .input_kinds
            .iter()
            .all(|k| k == "keyboard" || k == "mouse")));
        for device in inventory {
            println!(
                "{} | {:?} | {:04x}:{:04x}",
                device.name, device.input_kinds, device.vendor_id, device.product_id
            );
        }
    }
    #[test]
    fn identical_devices_remain_separate() {
        let devices = grouped_inventory(vec![
            collection("first-port", "one", "Same keyboard", 1, 6),
            collection("second-port", "two", "Same keyboard", 1, 6),
        ]);
        assert_eq!(devices.len(), 2);
        assert_ne!(devices[0].id, devices[1].id);
    }
    #[test]
    fn input_detection_ignores_product_and_manufacturer_names() {
        for (name, manufacturer) in [
            ("Fifine Keyboard", "Fifine"),
            ("Microphone", "Audio company"),
            ("Arctis Headset", "SteelSeries"),
            ("", ""),
        ] {
            let mut keyboard = collection("keyboard", "keys", name, 1, 6);
            keyboard.vendor_id = 0x3142;
            keyboard.manufacturer = Some(manufacturer.into());
            let mut mouse = collection("mouse", "pointer", name, 1, 2);
            mouse.vendor_id = 0x3142;
            mouse.manufacturer = Some(manufacturer.into());
            let mut media = collection("media", "media", "Keyboard Mouse", 0x0c, 1);
            media.manufacturer = Some("Fifine".into());
            let devices = grouped_inventory(vec![keyboard, mouse, media]);
            assert_eq!(devices.len(), 2);
            assert_eq!(
                devices.iter().find(|d| d.id == "keys").unwrap().input_kinds,
                vec!["keyboard"]
            );
            assert_eq!(
                devices
                    .iter()
                    .find(|d| d.id == "pointer")
                    .unwrap()
                    .input_kinds,
                vec!["mouse"]
            );
        }
    }
    #[test]
    fn one_physical_device_groups_interfaces_even_with_different_names() {
        let mut keyboard = collection("one-container", "keys", "Fifine Keyboard", 1, 6);
        keyboard.manufacturer = Some("Fifine".into());
        let mut mouse = collection("one-container", "pointer", "Generic HID interface", 1, 2);
        mouse.manufacturer = None;
        let devices = grouped_inventory(vec![keyboard, mouse]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].input_kinds, vec!["keyboard", "mouse"]);
    }
    #[test]
    fn shared_container_does_not_mix_vendor_controls_from_other_products() {
        let keyboard = collection("dock", "keyboard-a", "Keyboard", 1, 6);
        let vendor = collection("dock", "vendor-a", "Keyboard", 0xff00, 2);
        let mut other_product = collection("dock", "keyboard-b", "Keyboard", 1, 6);
        other_product.product_id += 1;
        let mut other_vendor = collection("dock", "keyboard-c", "Keyboard", 1, 6);
        other_vendor.vendor_id = 0x3142;
        let devices = grouped_inventory(vec![keyboard, vendor, other_product, other_vendor]);
        assert_eq!(devices.len(), 3);
        assert_eq!(
            devices
                .iter()
                .find(|d| d.product_id == 0xb123 && d.is_logitech)
                .unwrap()
                .id,
            "vendor-a"
        );
        assert_eq!(
            devices.iter().find(|d| d.product_id == 0xb124).unwrap().id,
            "keyboard-b"
        );
        assert_eq!(
            devices.iter().find(|d| d.vendor_id == 0x3142).unwrap().id,
            "keyboard-c"
        );
    }
    #[test]
    fn long_vendor_collection_is_preferred_to_short_for_fn_queries() {
        let devices = grouped_inventory(vec![
            collection("same", "keyboard", "Keyboard", 1, 6),
            collection("same", "a-short", "Keyboard", 0xff00, 1),
            collection("same", "z-long", "Keyboard", 0xff00, 2),
        ]);
        assert_eq!(devices[0].id, "z-long");
    }
    #[test]
    fn combo_is_one_group() {
        let devices = grouped_inventory(vec![
            collection("receiver", "keyboard", "Receiver", 1, 6),
            collection("receiver", "mouse", "Receiver", 1, 2),
        ]);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].input_kinds, vec!["keyboard", "mouse"]);
    }
    #[test]
    fn fallback_preserves_every_unresolved_device_path() {
        let paths = [
            r"\\?\hid#vid_1234&pid_5678#7&aaaa&0&0000#{guid}",
            r"\\?\hid#vid_1234&pid_5678#7&aaaa&0&0001#{guid}",
            r"\\?\hid#vid_1234&pid_5678&mi_01&col01#7&aaaa&0&0000#{guid}",
            r"\\?\hid#vid_1234&pid_5678&mi_02&col02#7&aaaa&0&0001#{guid}",
            "DevSrvsID:100",
            "DevSrvsID:101",
        ];
        let identities: BTreeSet<_> = paths.iter().map(|path| unresolved_identity(path)).collect();
        assert_eq!(identities.len(), paths.len());
        for path in paths {
            assert_eq!(unresolved_identity(path), format!("path:{path}"));
        }
    }
}
