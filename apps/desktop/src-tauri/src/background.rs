use crate::{remap::Activity, state::Core};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, Runtime,
};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;
use uuid::Uuid;

pub const AUTOSTART_ARG: &str = "--autostart";
const HINT_MARKER: &str = "tray-hint-shown";
const LAST_VERSION: &str = "last-version";
/// The tray stop runs the full emergency stop, which also turns remapping off.
const STOP_LABEL: &str = "Emergency stop (input and remapping)";
const RETURN_LABEL: &str = "Return control";
/// Longest peer or profile text in a tray line.
const NAME_CHARS: usize = 40;
const REFRESH: Duration = Duration::from_secs(1);

static QUITTING: AtomicBool = AtomicBool::new(false);

pub fn launched_by_autostart<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .skip(1)
        .any(|arg| arg.as_ref() == AUTOSTART_ARG)
}

/// Whether this is the first start of `version` here. The updater starts the
/// new version with the arguments of the old one, so `--autostart` alone would
/// hide the window of someone who just pressed Update.
pub fn first_start_of(version: &str, directory: &std::path::Path) -> bool {
    let marker = directory.join(LAST_VERSION);
    if std::fs::read_to_string(&marker).is_ok_and(|last| last == version) {
        return false;
    }
    let _ = std::fs::create_dir_all(directory);
    let _ = std::fs::write(marker, version);
    true
}

pub fn keep_running_on_close(start_on_login: bool, flow_active: bool, remap_running: bool) -> bool {
    !QUITTING.load(Ordering::Acquire) && (start_on_login || flow_active || remap_running)
}

/// Same answer as `!flow::status(core).peers.is_empty()`, without building the status.
fn flow_armed(core: &Core) -> bool {
    core.input
        .lock()
        .map(|s| !s.flow.peers.is_empty())
        .unwrap_or(false)
}

fn live_state(core: &Core) -> (bool, bool, bool) {
    let start_on_login = core
        .data
        .lock()
        .map(|d| d.settings.start_on_login)
        .unwrap_or(false);
    (start_on_login, flow_armed(core), crate::remap::running())
}

pub fn should_hide_on_close(core: &Core) -> bool {
    let (start_on_login, flow_active, remap_running) = live_state(core);
    keep_running_on_close(start_on_login, flow_active, remap_running)
}

pub fn show_main<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

pub fn autostart_enabled<R: Runtime>(app: &AppHandle<R>) -> Result<bool, String> {
    app.autolaunch()
        .is_enabled()
        .map_err(|e| format!("Cannot read start on login: {e}"))
}

/// Returns what the system has after a save that wants `wanted`.
pub fn save_autostart<R: Runtime>(
    app: &AppHandle<R>,
    stored: bool,
    wanted: bool,
) -> Result<bool, String> {
    settle_autostart(
        stored,
        wanted,
        || autostart_enabled(app),
        |enabled| {
            let launcher = app.autolaunch();
            let result = if enabled {
                launcher.enable()
            } else {
                launcher.disable()
            };
            result.map_err(|e| format!("Cannot change start on login: {e}"))
        },
    )
}
/// Someone may have turned the app off in the system's list of startup apps.
/// Only a change of the switch itself writes there, never another setting.
fn settle_autostart(
    stored: bool,
    wanted: bool,
    read: impl Fn() -> Result<bool, String>,
    change: impl FnOnce(bool) -> Result<(), String>,
) -> Result<bool, String> {
    if stored == wanted {
        return Ok(read().unwrap_or(stored));
    }
    if read().unwrap_or(!wanted) != wanted {
        change(wanted)?;
    }
    let enabled = read()?;
    if enabled == wanted {
        return Ok(enabled);
    }
    // Windows accepts the change without an error and keeps the old state.
    Err(if wanted {
        "The system keeps TrapLink from starting at login. Allow it in the system's startup apps, then try again."
    } else {
        "TrapLink still starts at login, because it was turned on while running as administrator. Quit TrapLink, open it once as administrator and turn this off there."
    }
    .into())
}

pub fn notify_hidden_once<R: Runtime>(app: &AppHandle<R>, core: &Core) {
    let marker = core.directory.join(HINT_MARKER);
    if marker.exists() {
        return;
    }
    let shown = app
        .notification()
        .builder()
        .title("TrapLink is still running")
        .body("It stays in the system tray to keep switching and remapping active. Choose Quit in the tray menu to exit.")
        .show();
    if shown.is_ok() {
        let _ = std::fs::write(marker, b"1");
    }
}

pub fn quit<R: Runtime>(app: &AppHandle<R>) {
    QUITTING.store(true, Ordering::Release);
    if let Some(core) = app.try_state::<Arc<Core>>() {
        crate::release_on_exit(&core);
    }
    app.exit(0);
}

/// The fields of `input::InputStatus` that the tray needs, read through the
/// JSON shape the app's control banner uses.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Control {
    sending_to: Option<String>,
    receiving_from: Option<String>,
    connecting_to: Option<String>,
    flow_session: Option<Uuid>,
}
impl Control {
    fn read(core: &Core) -> Self {
        serde_json::to_value(crate::input::status(&core.input))
            .ok()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }
    /// The peer the app's control banner names.
    fn peer(&self) -> Option<&str> {
        self.receiving_from
            .as_deref()
            .or(self.sending_to.as_deref())
            .or(self.connecting_to.as_deref())
    }
    /// The visit the app's Return control button ends: the peer and the
    /// session token that `network::release_flow_control` checks.
    fn returnable(&self) -> Option<(String, Uuid)> {
        if self.connecting_to.is_some() {
            return None;
        }
        Some((self.peer()?.to_owned(), self.flow_session?))
    }
}

fn peer_name(core: &Core, id: &str) -> String {
    core.data
        .lock()
        .ok()
        .and_then(|d| {
            d.peers
                .iter()
                .find(|p| p.peer.id == id)
                .map(|p| p.peer.name.clone())
        })
        .unwrap_or_else(|| "the paired computer".into())
}

/// Shortens a user-chosen name and keeps `&` literal in native menus.
fn menu_text(value: &str) -> String {
    let clean: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.trim();
    let mut short: String = clean.chars().take(NAME_CHARS).collect();
    if clean.chars().count() > NAME_CHARS {
        short.push('…');
    }
    short.replace('&', "&&")
}

fn flow_line(control: &Control, name: &str, armed: bool) -> String {
    let name = menu_text(name);
    if control.receiving_from.is_some() {
        format!("{name} is controlling this computer")
    } else if control.sending_to.is_some() {
        format!("Controlling {name}")
    } else if control.connecting_to.is_some() {
        format!("Switching to {name}…")
    } else {
        format!("Flow {}", if armed { "on" } else { "off" })
    }
}

fn return_label(control: &Control, name: &str) -> String {
    match control.returnable() {
        Some(_) if control.receiving_from.is_some() => {
            format!("{RETURN_LABEL} to {}", menu_text(name))
        }
        Some(_) => format!("{RETURN_LABEL} from {}", menu_text(name)),
        None => RETURN_LABEL.into(),
    }
}

/// The remap line for the app in use, and the profile generation it was made from.
type RemapLine = Option<(u64, String)>;

/// `last` keeps the line for the app in use. TrapLink's own windows, this
/// menu included, pause remapping, so the line keeps naming that app, as long
/// as the profiles did not change since (they are edited in TrapLink).
fn remap_line(activity: &Activity, last: &mut RemapLine) -> String {
    if !activity.running {
        *last = None;
        return "Remapping off".into();
    }
    if activity.paused {
        return last
            .as_ref()
            .filter(|(generation, _)| *generation == activity.generation)
            .map_or_else(|| "Remapping on".into(), |(_, line)| line.clone());
    }
    let app = activity.app.as_deref().map(menu_text);
    let profiles = menu_text(&activity.profiles.join(", "));
    let line = match (app, profiles.is_empty()) {
        (Some(app), false) => format!("Remapping: {app} · {profiles}"),
        (None, false) => format!("Remapping: {profiles}"),
        (Some(app), true) => format!("Remapping on · no profile for {app}"),
        (None, true) => "Remapping on".into(),
    };
    *last = Some((activity.generation, line.clone()));
    line
}

/// The label and the value the item passes to the app's remapping switch.
fn remap_toggle(supported: bool, running: bool) -> (&'static str, Option<bool>) {
    if !supported {
        ("Remapping unavailable", None)
    } else if running {
        ("Pause remapping", Some(false))
    } else {
        ("Resume remapping", Some(true))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TrayView {
    flow: String,
    release_text: String,
    release: Option<(String, Uuid)>,
    remap: String,
    toggle_text: &'static str,
    toggle: Option<bool>,
}
fn build_view(
    control: &Control,
    name: &str,
    armed: bool,
    activity: &Activity,
    supported: bool,
    last_remap: &mut RemapLine,
) -> TrayView {
    let (toggle_text, toggle) = remap_toggle(supported, activity.running);
    TrayView {
        flow: flow_line(control, name, armed),
        release_text: return_label(control, name),
        release: control.returnable(),
        remap: remap_line(activity, last_remap),
        toggle_text,
        toggle,
    }
}
fn read_view(core: &Core, last_remap: &mut RemapLine) -> TrayView {
    let control = Control::read(core);
    let name = control
        .peer()
        .map(|id| peer_name(core, id))
        .unwrap_or_default();
    build_view(
        &control,
        &name,
        flow_armed(core),
        &crate::remap::activity(),
        crate::remap::supported(),
        last_remap,
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Tray<R: Runtime> {
    flow: MenuItem<R>,
    release: MenuItem<R>,
    remap: MenuItem<R>,
    toggle: MenuItem<R>,
    /// Held while reading, so the main thread shows reads in the order they
    /// were taken.
    reading: Mutex<Reading>,
    /// What the menu shows. Only the main thread changes it, together with
    /// the labels, so a click always acts on the label it was made on.
    shown: Mutex<TrayView>,
}
struct Reading {
    /// The last remap line for an app.
    remap: RemapLine,
    /// The last view sent to the main thread.
    posted: TrayView,
}
impl<R: Runtime> Tray<R> {
    /// Returns false once the app's event loop is gone.
    fn refresh(self: &Arc<Self>, app: &AppHandle<R>, core: &Core) -> bool {
        let mut reading = lock(&self.reading);
        let next = read_view(core, &mut reading.remap);
        // An unchanged view would only wake the main thread for nothing.
        if next == reading.posted {
            return true;
        }
        reading.posted = next.clone();
        let tray = self.clone();
        app.run_on_main_thread(move || tray.show(next)).is_ok()
    }
    fn show(&self, next: TrayView) {
        let mut shown = lock(&self.shown);
        if shown.flow != next.flow {
            let _ = self.flow.set_text(&next.flow);
        }
        if shown.release_text != next.release_text {
            let _ = self.release.set_text(&next.release_text);
        }
        if shown.release.is_some() != next.release.is_some() {
            let _ = self.release.set_enabled(next.release.is_some());
        }
        if shown.remap != next.remap {
            let _ = self.remap.set_text(&next.remap);
        }
        if shown.toggle_text != next.toggle_text {
            let _ = self.toggle.set_text(next.toggle_text);
        }
        if shown.toggle.is_some() != next.toggle.is_some() {
            let _ = self.toggle.set_enabled(next.toggle.is_some());
        }
        *shown = next;
    }
}

fn notify_failure<R: Runtime>(app: &AppHandle<R>, error: &str) {
    let _ = app
        .notification()
        .builder()
        .title("TrapLink")
        .body(error)
        .show();
}

/// Ends the visit the menu named, through the same call as the app's
/// Return control button. A stale token is rejected there.
fn return_control<R: Runtime>(
    app: &AppHandle<R>,
    tray: &Arc<Tray<R>>,
    core: &Arc<Core>,
    (peer, token): (String, Uuid),
) {
    let (app, tray, core) = (app.clone(), tray.clone(), core.clone());
    tauri::async_runtime::spawn(async move {
        if let Err(error) = crate::network::release_flow_control(&core, &peer, token).await {
            notify_failure(&app, &error);
        }
        tray.refresh(&app, &core);
    });
}

/// Same switch and saved setting as the toggle on the Profiles page.
fn switch_remapping<R: Runtime>(
    app: &AppHandle<R>,
    tray: &Arc<Tray<R>>,
    core: &Arc<Core>,
    enabled: bool,
) {
    let (app, tray, core) = (app.clone(), tray.clone(), core.clone());
    tauri::async_runtime::spawn(async move {
        if let Err(error) = crate::remap::set_enabled_async(core.clone(), enabled).await {
            notify_failure(&app, &error);
        }
        tray.refresh(&app, &core);
    });
}

pub fn install_tray<R: Runtime>(app: &AppHandle<R>, core: Arc<Core>) -> tauri::Result<()> {
    let mut last_remap = None;
    let view = read_view(&core, &mut last_remap);
    let open = MenuItem::with_id(app, "open", "Open TrapLink", true, None::<&str>)?;
    let flow = MenuItem::with_id(app, "flow-status", &view.flow, false, None::<&str>)?;
    let release = MenuItem::with_id(
        app,
        "return-control",
        &view.release_text,
        view.release.is_some(),
        None::<&str>,
    )?;
    let remap = MenuItem::with_id(app, "remap-status", &view.remap, false, None::<&str>)?;
    let toggle = MenuItem::with_id(
        app,
        "toggle-remap",
        view.toggle_text,
        view.toggle.is_some(),
        None::<&str>,
    )?;
    let stop = MenuItem::with_id(app, "stop-input", STOP_LABEL, true, None::<&str>)?;
    let exit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &open,
            &PredefinedMenuItem::separator(app)?,
            &flow,
            &release,
            &PredefinedMenuItem::separator(app)?,
            &remap,
            &toggle,
            &PredefinedMenuItem::separator(app)?,
            &stop,
            &PredefinedMenuItem::separator(app)?,
            &exit,
        ],
    )?;
    let tray = Arc::new(Tray {
        flow,
        release,
        remap,
        toggle,
        reading: Mutex::new(Reading {
            remap: last_remap,
            posted: view.clone(),
        }),
        shown: Mutex::new(view),
    });
    let menu_tray = tray.clone();
    let menu_core = core.clone();
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("TrapLink")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "return-control" => {
                let target = lock(&menu_tray.shown).release.clone();
                if let Some(target) = target {
                    return_control(app, &menu_tray, &menu_core, target);
                }
            }
            "toggle-remap" => {
                let enabled = lock(&menu_tray.shown).toggle;
                if let Some(enabled) = enabled {
                    switch_remapping(app, &menu_tray, &menu_core, enabled);
                }
            }
            "stop-input" => {
                if let Some(core) = app.try_state::<Arc<Core>>() {
                    crate::emergency_stop_core(&core);
                }
                let (app, tray, core) = (app.clone(), menu_tray.clone(), menu_core.clone());
                tauri::async_runtime::spawn(async move {
                    tray.refresh(&app, &core);
                });
            }
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(REFRESH);
        loop {
            interval.tick().await;
            if !tray.refresh(&app, &core) {
                break;
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FlowEdge, FlowMode};

    #[test]
    fn the_window_shows_once_after_an_update() {
        let folder = tempfile::tempdir().unwrap();
        let directory = folder.path().join("not-created-yet");
        assert!(first_start_of("0.1.15", &directory));
        assert!(!first_start_of("0.1.15", &directory));
        assert!(first_start_of("0.1.16", &directory));
        assert!(!first_start_of("0.1.16", &directory));
    }

    #[test]
    fn only_the_switch_itself_changes_the_startup_apps() {
        let run = |stored, wanted, system: Result<bool, String>, obeys: bool| {
            let system = std::cell::RefCell::new(system);
            let writes = std::cell::Cell::new(0);
            let result = settle_autostart(
                stored,
                wanted,
                || system.borrow().clone(),
                |enabled| {
                    writes.set(writes.get() + 1);
                    if obeys {
                        *system.borrow_mut() = Ok(enabled);
                    }
                    Ok(())
                },
            );
            (result, writes.get())
        };
        // Turned off in the Task Manager, then any other setting was saved.
        assert_eq!(run(true, true, Ok(false), true), (Ok(false), 0));
        assert_eq!(run(false, false, Ok(true), true), (Ok(true), 0));
        assert_eq!(run(true, true, Err("busy".into()), true), (Ok(true), 0));
        // The user moved the switch.
        assert_eq!(run(false, true, Ok(false), true), (Ok(true), 1));
        assert_eq!(run(true, false, Ok(true), true), (Ok(false), 1));
        assert_eq!(run(true, false, Ok(false), true), (Ok(false), 0));
        // Windows said yes and kept the entry an administrator made.
        let (error, writes) = run(true, false, Ok(true), false);
        assert!(error.unwrap_err().contains("administrator") && writes == 1);
        let (error, writes) = run(false, true, Ok(false), false);
        assert!(!error.unwrap_err().contains("administrator") && writes == 1);
    }

    #[test]
    fn autostart_flag_is_exact_and_ignores_the_executable_path() {
        assert!(launched_by_autostart(["traplink.exe", "--autostart"]));
        assert!(launched_by_autostart(["traplink", "--foo", "--autostart"]));
        assert!(!launched_by_autostart(["traplink.exe"]));
        assert!(!launched_by_autostart(["--autostart"]));
        assert!(!launched_by_autostart(["traplink", "--autostart=1"]));
        assert!(!launched_by_autostart(["traplink", "--AUTOSTART"]));
    }

    #[test]
    fn closing_quits_unless_something_must_keep_running() {
        assert!(!keep_running_on_close(false, false, false));
        assert!(keep_running_on_close(true, false, false));
        assert!(keep_running_on_close(false, true, false));
        assert!(keep_running_on_close(false, false, true));
    }

    #[test]
    fn tray_stop_label_names_everything_it_turns_off() {
        assert!(STOP_LABEL.contains("Emergency stop"));
        assert!(STOP_LABEL.contains("remapping"));
    }

    #[test]
    fn cheap_live_state_matches_the_full_statuses() {
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let full = |core: &Core| !crate::flow::status(core).peers.is_empty();
        assert!(!flow_armed(&core));
        assert_eq!(flow_armed(&core), full(&core));
        assert_eq!(crate::remap::running(), crate::remap::status(&core).running);
        let config =
            crate::flow::FlowConfig::new(FlowEdge::Right, FlowMode::Edge, 250, true, false)
                .unwrap();
        core.input
            .lock()
            .unwrap()
            .flow
            .peers
            .insert("peer-a".into(), config);
        assert!(flow_armed(&core));
        assert_eq!(flow_armed(&core), full(&core));
        assert!(should_hide_on_close(&core));
    }

    #[test]
    fn tray_reads_the_input_status_fields_the_app_uses() {
        let value = serde_json::to_value(crate::input::InputStatus::default()).unwrap();
        for key in ["sendingTo", "receivingFrom", "connectingTo", "flowSession"] {
            assert!(value.get(key).is_some(), "{key}");
        }
        let token = Uuid::new_v4();
        let control: Control = serde_json::from_value(serde_json::json!({
            "sendingTo": "peer-a",
            "receivingFrom": null,
            "connectingTo": null,
            "flowSession": token,
            "added": 1
        }))
        .unwrap();
        assert_eq!(control.returnable(), Some(("peer-a".into(), token)));
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        assert_eq!(Control::read(&core), Control::default());
    }

    fn control(
        sending: Option<&str>,
        receiving: Option<&str>,
        connecting: Option<&str>,
        session: Option<Uuid>,
    ) -> Control {
        Control {
            sending_to: sending.map(Into::into),
            receiving_from: receiving.map(Into::into),
            connecting_to: connecting.map(Into::into),
            flow_session: session,
        }
    }

    #[test]
    fn return_control_follows_the_app_banner() {
        let token = Uuid::new_v4();
        let visit = control(Some("a"), None, None, Some(token));
        assert_eq!(flow_line(&visit, "Desk", true), "Controlling Desk");
        assert_eq!(return_label(&visit, "Desk"), "Return control from Desk");
        assert_eq!(visit.returnable(), Some(("a".into(), token)));
        let visited = control(None, Some("b"), None, Some(token));
        assert_eq!(
            flow_line(&visited, "Laptop", true),
            "Laptop is controlling this computer"
        );
        assert_eq!(return_label(&visited, "Laptop"), "Return control to Laptop");
        assert_eq!(visited.returnable(), Some(("b".into(), token)));
        // Switching, or focused control without a Flow session, cannot be returned.
        let switching = control(None, None, Some("a"), Some(token));
        assert_eq!(flow_line(&switching, "Desk", true), "Switching to Desk…");
        assert_eq!(switching.returnable(), None);
        assert_eq!(return_label(&switching, "Desk"), RETURN_LABEL);
        let focused = control(Some("a"), None, None, None);
        assert_eq!(focused.returnable(), None);
        let idle = Control::default();
        assert_eq!(flow_line(&idle, "", true), "Flow on");
        assert_eq!(flow_line(&idle, "", false), "Flow off");
        assert_eq!(idle.returnable(), None);
    }

    #[test]
    fn menu_text_is_short_and_keeps_ampersands() {
        assert_eq!(menu_text("Tom & Jerry"), "Tom && Jerry");
        assert_eq!(menu_text(" Desk\nPC "), "Desk PC");
        let long = "x".repeat(NAME_CHARS + 5);
        assert_eq!(menu_text(&long).chars().count(), NAME_CHARS + 1);
        assert!(menu_text(&long).ends_with('…'));
    }

    fn activity(running: bool, paused: bool, app: Option<&str>, profiles: &[&str]) -> Activity {
        Activity {
            running,
            paused,
            app: app.map(Into::into),
            profiles: profiles.iter().map(|p| (*p).into()).collect(),
            generation: 1,
        }
    }

    #[test]
    fn remap_line_names_the_app_and_profiles_and_survives_the_menu() {
        let mut last = None;
        assert_eq!(
            remap_line(&activity(false, false, None, &[]), &mut last),
            "Remapping off"
        );
        assert_eq!(
            remap_line(&activity(true, true, None, &[]), &mut last),
            "Remapping on"
        );
        let chrome = activity(true, false, Some("chrome.exe"), &["All apps", "Browser"]);
        assert_eq!(
            remap_line(&chrome, &mut last),
            "Remapping: chrome.exe · All apps, Browser"
        );
        // Opening this menu focuses TrapLink, which pauses remapping.
        assert_eq!(
            remap_line(&activity(true, true, None, &[]), &mut last),
            "Remapping: chrome.exe · All apps, Browser"
        );
        assert_eq!(
            remap_line(&activity(true, false, Some("notepad.exe"), &[]), &mut last),
            "Remapping on · no profile for notepad.exe"
        );
        assert_eq!(
            remap_line(&activity(true, false, None, &["All apps"]), &mut last),
            "Remapping: All apps"
        );
        remap_line(&activity(false, false, None, &[]), &mut last);
        assert_eq!(last, None);
    }

    #[test]
    fn a_profile_change_in_traplink_drops_the_kept_line() {
        let mut last = None;
        let chrome = activity(true, false, Some("chrome.exe"), &["Browser"]);
        assert_eq!(
            remap_line(&chrome, &mut last),
            "Remapping: chrome.exe · Browser"
        );
        let mut paused = activity(true, true, None, &[]);
        assert_eq!(
            remap_line(&paused, &mut last),
            "Remapping: chrome.exe · Browser"
        );
        // "Browser" was renamed or deleted in TrapLink, which recompiles the profiles.
        paused.generation += 1;
        assert_eq!(remap_line(&paused, &mut last), "Remapping on");
    }

    #[test]
    fn remap_toggle_uses_the_app_switch_values() {
        assert_eq!(remap_toggle(true, true), ("Pause remapping", Some(false)));
        assert_eq!(remap_toggle(true, false), ("Resume remapping", Some(true)));
        assert_eq!(remap_toggle(false, false), ("Remapping unavailable", None));
    }

    #[test]
    fn tray_view_pairs_each_action_with_its_label() {
        let token = Uuid::new_v4();
        let mut last = None;
        let view = build_view(
            &control(Some("a"), None, None, Some(token)),
            "Desk",
            true,
            &activity(true, false, Some("game.exe"), &["Game"]),
            true,
            &mut last,
        );
        assert_eq!(view.release, Some(("a".into(), token)));
        assert_eq!(view.release_text, "Return control from Desk");
        assert_eq!(view.toggle, Some(false));
        assert_eq!(view.toggle_text, "Pause remapping");
        assert_eq!(view.remap, "Remapping: game.exe · Game");
        let idle = build_view(
            &Control::default(),
            "",
            false,
            &Activity::default(),
            true,
            &mut last,
        );
        assert_eq!(idle.release, None);
        assert_eq!(idle.toggle, Some(true));
        assert_eq!(idle.flow, "Flow off");
    }
}
