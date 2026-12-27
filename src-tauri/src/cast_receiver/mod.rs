//! Local DLNA MediaRenderer. Only the receiver owns these sockets. Outbound
//! casting, the media gateway and Web Remote have separate lifetimes.
mod control;
mod description;
mod relay;
mod soap;
mod transport;
mod server;
mod ssdp;
#[cfg(desktop)]
mod desktop;
#[cfg(target_os = "android")]
mod android;

pub(crate) use control::{ended, navigate, ready, stopped_locally, take_over};
pub(crate) use relay::ReceiverNavigation;
use crate::store::ui_state_store::{self, UiState};
use crate::AppState;
use server::{Network, Server};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Listener, Manager};
use tokio::sync::Notify;
use uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct Receiver(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    settings_lock: Mutex<()>,
    refresh: Notify,
    #[cfg(target_os = "linux")]
    subscriptions: desktop::Subscriptions,
}

#[derive(Default)]
struct State {
    device: Option<Device>,
    settings_error: Option<String>,
    network_error: Option<String>,
    platform: PlatformState,
    playback_ready: bool,
    outbound: std::collections::HashSet<Uuid>,
    revision: u64,
    exiting: bool,
    servers: Vec<Server>,
    session: Option<transport::Session>,
    retired: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
struct PlatformState {
    visible: bool,
    hidden: bool,
    locked: bool,
    sleeping: bool,
    networks: Vec<Network>,
}

#[derive(Clone, PartialEq, Eq)]
struct Device {
    enabled: bool,
    name: String,
    udn: String,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 64
        && !name.chars().any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}'))
}

impl Device {
    fn from_settings(state: &UiState, android: bool) -> Self {
        let id = state.cast_receiver_udn.as_deref()
            .and_then(|udn| udn.strip_prefix("uuid:"))
            .and_then(|id| Uuid::parse_str(id).ok()).unwrap_or_else(Uuid::new_v4);
        Self {
            enabled: state.cast_receiver_enabled.unwrap_or(android),
            name: state.cast_receiver_name.as_deref().map(str::trim)
                .filter(|name| valid_name(name)).unwrap_or("Soia").to_owned(),
            udn: format!("uuid:{id}"),
        }
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReceiverStatus {
    enabled: bool,
    device_name: String,
    running: bool,
    phase: &'static str,
    error: Option<String>,
}

impl State {
    fn blocked(&self) -> Option<&'static str> {
        if self.exiting { return Some("closed"); }
        let Some(device) = &self.device else { return Some("settingsError"); };
        if !device.enabled { return Some("disabled"); }
        if !self.outbound.is_empty() { return Some("sending"); }
        if !self.platform.visible || self.platform.hidden || self.platform.locked || self.platform.sleeping {
            return Some("background");
        }
        if self.platform.networks.is_empty() { return Some("noNetwork"); }
        if !self.playback_ready { return Some("starting"); }
        None
    }

    fn status(&self) -> ReceiverStatus {
        let running = !self.servers.is_empty();
        let phase = self.blocked().unwrap_or(if running {
            "listening"
        } else if self.network_error.is_some() {
            "error"
        } else {
            "starting"
        });
        ReceiverStatus {
            enabled: self.device.as_ref().is_some_and(|d| d.enabled),
            device_name: self.device.as_ref().map(|d| d.name.clone()).unwrap_or_default(),
            running,
            phase,
            error: self.settings_error.clone().or_else(|| self.network_error.clone()),
        }
    }

    fn apply_device(&mut self, device: Device) {
        if self.device.as_ref() == Some(&device) { return; }
        if self.device.as_ref().is_some_and(|d| d.udn == device.udn && d.enabled == device.enabled) {
            for server in &self.servers {
                server.rename(&device, self.session.is_some());
            }
        } else {
            self.stop();
        }
        self.device = Some(device);
    }

    fn retire_session(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        if let Some(mut session) = self.session.take().filter(|s| s.active()) {
            session.cancel_next("retired");
            self.retired = Some(session.key);
        }
    }

    fn stop(&mut self) {
        self.retire_session();
        self.servers.clear();
        self.network_error = None;
    }

    fn retire_unavailable(&mut self) {
        if self.blocked().is_some() {
            self.stop();
            return;
        }
        self.servers.retain(|server| !server.stopped() && self.platform.networks.contains(&server.network));
        if self.session.as_ref().is_some_and(|s| s.expired() || !self.servers.iter().any(|srv| srv.network == s.network)) {
            self.retire_session();
        }
    }

    fn reconcile(&mut self, handler: &control::Handler) {
        self.retire_unavailable();
        if self.blocked().is_some() { return; }
        let device = self.device.as_ref().expect("configured receiver");
        let mut error = None;
        for network in &self.platform.networks {
            if self.servers.iter().any(|server| server.network == *network) { continue; }
            match Server::start(*network, device, handler.clone()) {
                Ok(server) => self.servers.push(server),
                Err(e) => error = Some(e),
            }
        }
        if error != self.network_error {
            if let Some(message) = &error {
                log::warn!("DLNA receiver will retry: {message}");
            }
            self.network_error = error;
        }
    }
}

pub(crate) struct Outbound(Receiver, Uuid);

impl Drop for Outbound {
    fn drop(&mut self) {
        self.0.state().outbound.remove(&self.1);
        self.0.refresh();
    }
}

impl Receiver {
    // Android can resume the Activity before the webview is listening to
    // playback events. Register before mpv initialization so either can finish first.
    pub(crate) fn for_app(app: &AppHandle) -> Self {
        let receiver = Self::default();
        let ready = receiver.clone();
        app.once("soia-playback-listeners-ready", move |_| {
            ready.state().playback_ready = true;
            ready.refresh();
        });
        receiver
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn refresh(&self) {
        self.0.refresh.notify_one();
    }

    pub(crate) fn cancel_next(&self) {
        if let Some(session) = self.state().session.as_mut() {
            session.cancel_next("local_control");
        }
    }

    pub(crate) fn is_self(&self, udn: &str) -> bool {
        self.state().device.as_ref().is_some_and(|d| d.udn.eq_ignore_ascii_case(udn))
    }

    pub(crate) fn try_outbound(&self) -> Option<Outbound> {
        let mut state = self.state();
        // A controller owns the interval between SetAVTransportURI and Play too.
        if state.exiting || state.retired.is_some() || state.session.as_ref().is_some_and(transport::Session::reserved) {
            return None;
        }
        let id = Uuid::new_v4();
        state.outbound.insert(id);
        state.stop();
        self.refresh();
        Some(Outbound(self.clone(), id))
    }

    pub(crate) fn shutdown(&self) {
        let mut state = self.state();
        state.exiting = true;
        state.stop();
        self.refresh();
    }

    fn update_platform(&self, update: impl FnOnce(&mut PlatformState)) {
        let mut state = self.state();
        update(&mut state.platform);
        state.retire_unavailable();
        self.refresh();
    }

    fn configure(&self, app: &AppHandle, enabled: Option<bool>, name: Option<String>) -> Result<ReceiverStatus, String> {
        let _edit = self.0.settings_lock.lock().map_err(|e| e.to_string())?;
        let mut settings = ui_state_store::load_ui_state(app)?;
        if enabled.is_some() { settings.cast_receiver_enabled = enabled; }
        if let Some(value) = &name { settings.cast_receiver_name = Some(value.clone()); }
        let device = Device::from_settings(&settings, cfg!(target_os = "android"));
        let persist_id = device.enabled && settings.cast_receiver_udn.as_ref() != Some(&device.udn);
        if persist_id || enabled.is_some() || name.is_some() {
            ui_state_store::save_ui_state(app, UiState {
                active_panel: None,
                cast_receiver_enabled: enabled,
                cast_receiver_name: name,
                cast_receiver_udn: persist_id.then(|| device.udn.clone()),
                ..UiState::default()
            })?;
        }
        let mut state = self.state();
        state.apply_device(device);
        state.settings_error = None;
        self.refresh();
        Ok(state.status())
    }

    pub(crate) fn reload(&self, app: &AppHandle) {
        if let Err(error) = self.configure(app, None, None) {
            log::warn!("DLNA receiver settings unavailable: {error}");
            let mut state = self.state();
            state.stop();
            state.device = None;
            state.settings_error = Some("Could not load DLNA receiver settings".into());
            self.refresh();
        }
    }

    async fn run(&self, app: AppHandle) {
        let handler = control::handler(app.clone());
        let mut previous = None;
        loop {
            let monitor = {
                let s = self.state();
                !s.exiting && s.outbound.is_empty() && s.device.as_ref().is_some_and(|d| d.enabled)
                    && (cfg!(desktop) || (s.platform.visible && !s.platform.networks.is_empty()))
            };
            #[cfg(desktop)]
            if monitor {
                desktop::refresh(self, &app);
            }
            let status = {
                let mut state = self.state();
                // A concurrent change may have just enabled the receiver. Its
                // notification will trigger a fresh foreground/network check.
                if monitor { state.reconcile(&handler); }
                state.status()
            };
            #[cfg(target_os = "android")]
            android::sync_lock();
            if previous.as_ref() != Some(&status) {
                let _ = app.emit("cast-receiver-status", &status);
                previous = Some(status);
            }
            let needs_maintenance = {
                let s = self.state();
                s.retired.is_some() || s.session.as_ref().is_some_and(transport::Session::active)
            };
            if needs_maintenance { control::maintain(&app).await; }
            if self.state().exiting { break; }
            // Window and connectivity events wake us immediately. Also cover
            // platforms that don't report hide/minimize or an interface loss.
            tokio::select! {
                _ = self.0.refresh.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)), if monitor => {}
            }
        }
    }
}

pub(crate) fn setup(app: &AppHandle) {
    let receiver = app.state::<AppState>().cast_receiver.clone();
    receiver.reload(app);
    #[cfg(desktop)]
    desktop::install(app, &receiver);
    #[cfg(target_os = "android")]
    android::install(&receiver);
    let app = app.clone();
    tauri::async_runtime::spawn(async move { receiver.run(app).await; });
}

#[tauri::command]
pub(crate) fn get_cast_receiver_status(app: AppHandle, state: tauri::State<'_, AppState>) -> ReceiverStatus {
    // Retry a failed startup read without guessing the user's saved preference.
    if state.cast_receiver.state().settings_error.is_some() {
        state.cast_receiver.reload(&app);
    }
    state.cast_receiver.state().status()
}

#[tauri::command]
pub(crate) fn set_cast_receiver_enabled(
    app: AppHandle, state: tauri::State<'_, AppState>, enabled: bool,
) -> Result<ReceiverStatus, String> {
    state.cast_receiver.configure(&app, Some(enabled), None)
}

#[tauri::command]
pub(crate) fn set_cast_receiver_name(
    app: AppHandle, state: tauri::State<'_, AppState>, name: String,
) -> Result<ReceiverStatus, String> {
    let name = name.trim();
    if !valid_name(name) { return Err("Expected a device name of 1–64 printable characters".into()); }
    state.cast_receiver.configure(&app, None, Some(name.to_owned()))
}

pub(crate) fn is_receiver_key(key: &str) -> bool {
    key.starts_with("soia-receiver://")
}

pub(crate) fn load_options(local_url: &str) -> Vec<String> {
    // Only the receiver's rewritten HLS manifest needs nested HTTP reads.
    let mut options = vec![
        "demuxer=lavf", "ytdl=no", "load-unsafe-playlists=no", "resume-playback=no",
        "save-position-on-quit=no", "loop-file=no", "keep-open=no", "sub-auto=no",
        "audio-file-auto=no", "http-header-fields=", "http-proxy=", "cookies=no",
    ];
    if local_url.ends_with(".m3u8") {
        options.extend(["demuxer-lavf-format=hls", "access-references=yes"]);
    } else {
        options.push("access-references=no");
    }
    options.into_iter().map(str::to_owned).collect()
}

#[cfg(test)]
pub(crate) use relay::fixture_relay;

#[cfg(test)]
mod tests;
