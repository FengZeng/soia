use super::event_loop::mpv_event_loop;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::ffi::ensure_numeric_locale_for_mpv;
use super::ffi::{
    mpv_command, mpv_command_ret, mpv_create, mpv_create_client, mpv_destroy, mpv_format, mpv_free,
    mpv_free_node_contents, mpv_node,
    mpv_get_property_string, mpv_initialize, mpv_load_config_file, mpv_set_option, mpv_set_option_string,
    mpv_terminate_destroy, resolve_linked_library_path, soia_utils_create, soia_utils_destroy,
    soia_utils_render_context_update, soia_utils_render_target_resize,
    soia_utils_set_render_target_visible, soia_utils_uses_render_context, SoiaUtils,
};
use super::logging::MpvLogReader;
use super::stream_https::HttpsStreamRegistry;
use crate::check_update::SoiaAuthToken;
use log::{debug, info, warn};
use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::Duration;
use std::path::PathBuf;
use tauri::AppHandle;

#[cfg(target_os = "windows")]
const WALLPAPER_MODE_SETTING_LABEL: &str = "WALLPAPER_MODE";
#[cfg(target_os = "windows")]
const WALLPAPER_MODE_ENABLED_VALUE: &str = "Enable";

const MPV_INITIAL_OPTIONS: &[(&str, &str)] = &[
    // The selected file is already loaded. Its config=yes must not let
    // mpv_initialize load a second mpv.conf and reopen our log with "wb".
    ("config", "no"),
    ("log-file", ""),
    ("terminal", "no"),
    ("ytdl", "no"),
    // ("target-prim", "bt.709"),
    // ("target-trc", "srgb"),
    // ("target-colorspace-hint", "yes"),
    // ("target-colorspace-hint-mode", "target"),
    // ("tone-mapping", "bt.2390"),
    // ("gamut-mapping-mode", "perceptual"),
    // ("hdr-compute-peak", "yes"),
];

pub struct MpvHandle {
    ctx: AtomicPtr<c_void>,
    log_reader: Mutex<Option<MpvLogReader>>,
    diagnostics: Arc<OnceLock<Weak<crate::diagnostics::PlaybackDiagnostics>>>,
    is_playing: Arc<AtomicBool>,
    is_rendering: Arc<AtomicBool>,
    eof_reached: Arc<AtomicBool>,
    app_handle: AppHandle,
    event_loop_stop: Arc<AtomicBool>,
    event_loop_handle: Mutex<Option<JoinHandle<()>>>,
    render_loop_stop: Arc<AtomicBool>,
    render_loop_handle: Mutex<Option<JoinHandle<()>>>,
    soia_utils: AtomicPtr<SoiaUtils>,
    _https_stream_registry: Option<Box<HttpsStreamRegistry>>,
}

unsafe impl Send for MpvHandle {}
unsafe impl Sync for MpvHandle {}

fn release_mpv_context(ctx: &AtomicPtr<c_void>, terminate: bool) {
    let ctx = ctx.swap(std::ptr::null_mut(), Ordering::AcqRel);
    if ctx.is_null() {
        return;
    }
    debug!("Releasing player");
    unsafe {
        if terminate {
            mpv_terminate_destroy(ctx);
        } else {
            mpv_destroy(ctx);
        }
    }
}

fn set_initial_option(ctx: *mut c_void, name: &str, value: &str) {
    let (Ok(c_name), Ok(c_value)) = (CString::new(name), CString::new(value)) else {
        return;
    };
    let result = unsafe { mpv_set_option_string(ctx, c_name.as_ptr(), c_value.as_ptr()) };
    if result < 0 {
        let target = if name.starts_with("audio-") { "soia::audio" } else { module_path!() };
        warn!(target: target, "Failed to set {name} (mpv error {result})");
    }
}

fn set_mpv_initial_options(ctx: *mut c_void, audio_settings: &crate::audio_output::AudioSettings) {
    let audio_options = crate::audio_output::build_mpv_options(audio_settings);
    let audio_exclusive = if audio_options.audio_exclusive {
        "yes"
    } else {
        "no"
    };
    let mut options = MPV_INITIAL_OPTIONS.to_vec();
    options.extend([
        ("msg-level", crate::logging::mpv_msg_level()),
        ("audio-fallback-to-null", "yes"),
        ("audio-spdif", audio_options.audio_spdif.as_str()),
        ("audio-device", audio_options.audio_device.as_str()),
        ("audio-exclusive", audio_exclusive),
        ("audio-channels", audio_options.audio_channels),
    ]);
    for (name, value) in options {
        set_initial_option(ctx, name, value);
    }
}

fn release_soia_utils(utils_ptr: *mut SoiaUtils) {
    if utils_ptr.is_null() {
        return;
    }
    unsafe {
        soia_utils_destroy(utils_ptr);
    }
}

fn shutdown_mpv_and_soia(ctx: &AtomicPtr<c_void>, utils: &AtomicPtr<SoiaUtils>, terminate: bool) {
    // Acquire ownership once to avoid load-then-destroy races with concurrent shutdown paths.
    let utils_ptr = utils.swap(std::ptr::null_mut(), Ordering::AcqRel);
    let uses_render_context = if utils_ptr.is_null() {
        false
    } else {
        unsafe { soia_utils_uses_render_context(utils_ptr) != 0 }
    };

    if uses_render_context {
        release_soia_utils(utils_ptr);
        release_mpv_context(ctx, terminate);
    } else {
        release_mpv_context(ctx, terminate);
        release_soia_utils(utils_ptr);
    }
}

fn log_runtime_library_diagnostics() {
    if !log::log_enabled!(log::Level::Debug) {
        return;
    }
    let mpv_path = resolve_linked_library_path(mpv_create as *const c_void)
        .unwrap_or_else(|| "<unresolved>".to_string());
    let soia_utils_path = resolve_linked_library_path(soia_utils_create as *const c_void)
        .unwrap_or_else(|| "<unresolved>".to_string());
    debug!("libmpv path={mpv_path}");
    debug!("libsoia_utils path={soia_utils_path}");
}

#[cfg(target_os = "windows")]
fn resolve_wallpaper_mode_enabled(app_handle: &AppHandle) -> bool {
    crate::store::ui_state_store::load_setting_value(app_handle, WALLPAPER_MODE_SETTING_LABEL)
        .ok()
        .flatten()
        .map(|value| value.eq_ignore_ascii_case(WALLPAPER_MODE_ENABLED_VALUE))
        .unwrap_or(false)
}

// Obtain the entry created by this command, even if playback fails before
// FILE_LOADED or the event queue still contains a previous entry's END_FILE.
unsafe fn loadfile_with_entry_id(ctx: *mut c_void, args: *const *const c_char) -> (c_int, Option<i64>) {
    let mut result: mpv_node = std::mem::zeroed();
    let code = mpv_command_ret(ctx, args, &mut result);
    if code < 0 {
        return (code, None);
    }
    let entry = super::event_loop::parse_node(&mut result)["playlist_entry_id"].as_i64();
    mpv_free_node_contents(&mut result);
    (code, entry)
}

impl MpvHandle {
    pub(crate) fn attach_diagnostics(&self, diagnostics: &Arc<crate::diagnostics::PlaybackDiagnostics>) {
        let _ = self.diagnostics.set(Arc::downgrade(diagnostics));
    }

    fn ctx_ptr(&self) -> *mut c_void {
        self.ctx.load(Ordering::Acquire)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn soia_utils_ptr(&self) -> *mut SoiaUtils {
        self.soia_utils.load(Ordering::Acquire)
    }

    pub(crate) fn new(
        window: *const c_void,
        display: Option<*const c_void>,
        app_handle: AppHandle,
        audio_settings: crate::audio_output::AudioSettings,
        mpv_config_path: Option<PathBuf>,
        _auth_token: Option<SoiaAuthToken>,
    ) -> Result<Self, String> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        ensure_numeric_locale_for_mpv();
        log_runtime_library_diagnostics();

        let ctx = unsafe { mpv_create() };
        if ctx.is_null() {
            return Err(
                "Failed to create MPV context. Verify runtime libs and ensure LC_NUMERIC is set to C."
                    .to_string(),
            );
        }

        let diagnostics = Arc::default();
        let mut log_reader = unsafe { MpvLogReader::subscribe(ctx, Arc::clone(&diagnostics)) };
        if let Some(config_path) = mpv_config_path.filter(|path| path.is_file()) {
            set_initial_option(ctx, "msg-level", crate::logging::mpv_msg_level());
            match CString::new(config_path.to_string_lossy().as_bytes()) {
                Ok(path) => {
                    let result = unsafe { mpv_load_config_file(ctx, path.as_ptr()) };
                    if result < 0 {
                        warn!("Failed to load {} (mpv error {result})", config_path.display());
                    } else {
                        info!("Loaded mpv config {}", config_path.display());
                    }
                }
                Err(_) => warn!("Ignoring mpv config path containing a null byte"),
            }
        }

        // These options are owned by Soia and intentionally override mpv.conf.
        set_mpv_initial_options(ctx, &audio_settings);

        let init_result = unsafe { mpv_initialize(ctx) };
        if init_result < 0 {
            drop(log_reader);
            unsafe { mpv_destroy(ctx) };
            return Err(format!(
                "Initialize MPV context failed (error code: {})",
                init_result
            ));
        }
        if let Some(reader) = log_reader.as_mut() {
            reader.start(crate::logging::mpv_message);
        }

        let mode: i32;
        cfg_if::cfg_if! {
            if #[cfg(target_os = "macos")] {
                let use_render_context = std::env::var("SOIA_MPV_RENDER_CONTEXT")
                    .ok()
                    .map(|value| {
                        let normalized = value.trim().to_ascii_lowercase();
                        normalized == "1" || normalized == "true" || normalized == "yes"
                    })
                    .unwrap_or(false);
                mode = if use_render_context { 2 } else { 0 };
            } else if #[cfg(target_os = "linux")] {
                let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
                mode = if session_type == "wayland" { 2 } else { 1 };
            } else if #[cfg(target_os = "windows")] {
                let use_render_context = std::env::var("SOIA_MPV_RENDER_CONTEXT")
                    .ok()
                    .map(|value| {
                        let normalized = value.trim().to_ascii_lowercase();
                        normalized == "1" || normalized == "true" || normalized == "yes"
                    })
                    .unwrap_or(false);
                mode = if resolve_wallpaper_mode_enabled(&app_handle) {
                    5
                } else if use_render_context {
                    2
                } else {
                    1
                };
            } else {
                mode = 0;
            }
        }

        let display_ptr = display.unwrap_or(std::ptr::null());
        #[cfg(target_os = "macos")]
        let auth_payload = _auth_token
            .as_ref()
            .map(|token| token.payload.clone())
            .or_else(|| std::env::var("SOIA_AUTH_PAYLOAD").ok())
            .and_then(|value| CString::new(value).ok());
        #[cfg(not(target_os = "macos"))]
        let auth_payload = CString::new("").ok();
        let auth_payload_ptr = auth_payload
            .as_ref()
            .map_or(std::ptr::null(), |value| value.as_ptr());
        #[cfg(target_os = "macos")]
        let auth_signature_hex = _auth_token
            .as_ref()
            .map(|token| token.signature_hex.clone())
            .or_else(|| std::env::var("SOIA_AUTH_SIGNATURE_HEX").ok())
            .and_then(|value| CString::new(value).ok());
        #[cfg(not(target_os = "macos"))]
        let auth_signature_hex = CString::new("").ok();
        let auth_signature_hex_ptr = auth_signature_hex
            .as_ref()
            .map_or(std::ptr::null(), |value| value.as_ptr());
        let soia_utils: *mut SoiaUtils = unsafe {
            soia_utils_create(
                ctx,
                window,
                display_ptr,
                mode,
                auth_payload_ptr,
                auth_signature_hex_ptr,
            )
        };
        if soia_utils.is_null() {
            drop(log_reader);
            unsafe { mpv_destroy(ctx) };
            return Err("Failed to create SoiaUtils instance".to_string());
        }

        if let Err(error) = crate::media_gateway::start_loopback_listener(app_handle.clone()) {
            warn!("Failed to start media gateway listener: {error}");
        }
        let mut https_stream_registry = Box::new(HttpsStreamRegistry::new(app_handle.clone()));
        if let Err(error) = https_stream_registry.register(soia_utils) {
            warn!("{error}");
        }

        let handle = MpvHandle {
            ctx: AtomicPtr::new(ctx),
            log_reader: Mutex::new(log_reader),
            diagnostics,
            is_playing: Arc::new(AtomicBool::new(false)),
            is_rendering: Arc::new(AtomicBool::new(false)),
            eof_reached: Arc::new(AtomicBool::new(false)),
            soia_utils: AtomicPtr::new(soia_utils),
            _https_stream_registry: Some(https_stream_registry),
            app_handle,
            event_loop_stop: Arc::new(AtomicBool::new(false)),
            event_loop_handle: Mutex::new(None),
            render_loop_stop: Arc::new(AtomicBool::new(false)),
            render_loop_handle: Mutex::new(None),
        };

        handle.start_render_loop();
        Ok(handle)
    }

    pub fn create_client(&self, name: &str) -> Result<*mut c_void, String> {
        let c_name = CString::new(name).expect("Option name contains null byte");
        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return Err("MPV context is not initialized".to_string());
        }
        let client_ctx = unsafe { mpv_create_client(ctx, c_name.as_ptr()) };
        if client_ctx.is_null() {
            Err("Failed to create MPV client handle".to_string())
        } else {
            Ok(client_ctx)
        }
    }

    pub fn should_ignore_resize(&self) -> bool {
        !self.is_rendering.load(Ordering::Acquire)
    }

    pub fn has_loaded_media(&self) -> bool {
        self.is_rendering.load(Ordering::Acquire)
    }

    pub fn render_target_resize(&mut self, width: u32, height: u32) {
        let utils = self.soia_utils.load(Ordering::Acquire);
        if !utils.is_null() {
            unsafe {
                soia_utils_render_target_resize(utils, width, height);
            }
        }
    }

    pub fn set_render_target_visible(&self, visible: bool) {
        let utils = self.soia_utils.load(Ordering::Acquire);
        if !utils.is_null() {
            unsafe {
                soia_utils_set_render_target_visible(utils, if visible { 1 } else { 0 });
            }
        }
    }

    pub fn command(&self, args: &[&str]) -> c_int {
        self.command_with_entry_id(args).0
    }

    pub(crate) fn command_with_entry_id(&self, args: &[&str]) -> (c_int, Option<i64>) {
        let c_strings: Vec<CString> = args
            .iter()
            .map(|&s| CString::new(s).expect("Argument contains null byte"))
            .collect();

        let mut raw_args: Vec<*const c_char> =
            c_strings.iter().map(|c_str| c_str.as_ptr()).collect();
        raw_args.push(std::ptr::null());

        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return (-1, None);
        }
        if args.first() == Some(&"seek") {
            if let Some(log) = self.diagnostics.get().and_then(Weak::upgrade) {
                log.before_seek(unsafe { super::telemetry::frame_drops(ctx) });
            }
        }
        if args.first() != Some(&"loadfile") {
            return (unsafe { mpv_command(ctx, raw_args.as_ptr()) }, None);
        }
        unsafe { loadfile_with_entry_id(ctx, raw_args.as_ptr()) }
    }

    pub fn set_option_int(&self, name: &str, value: i64) -> c_int {
        let c_name = CString::new(name).expect("Option name contains null byte");
        let mut val = value;
        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return -1;
        }
        unsafe {
            mpv_set_option(
                ctx,
                c_name.as_ptr(),
                mpv_format::MPV_FORMAT_INT64,
                &mut val as *mut i64 as *mut c_void,
            )
        }
    }

    pub fn set_option_double(&self, name: &str, value: f64) -> c_int {
        let c_name = CString::new(name).expect("Option name contains null byte");
        let mut val = value;
        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return -1;
        }
        unsafe {
            mpv_set_option(
                ctx,
                c_name.as_ptr(),
                mpv_format::MPV_FORMAT_DOUBLE,
                &mut val as *mut f64 as *mut c_void,
            )
        }
    }

    pub fn set_option_flag(&self, name: &str, value: bool) -> c_int {
        let c_name = CString::new(name).expect("Option name contains null byte");
        let mut val: c_int = if value { 1 } else { 0 };
        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return -1;
        }
        unsafe {
            mpv_set_option(
                ctx,
                c_name.as_ptr(),
                mpv_format::MPV_FORMAT_FLAG,
                &mut val as *mut c_int as *mut c_void,
            )
        }
    }

    pub fn set_option_string(&self, name: &str, value: &str) -> i32 {
        let c_name = CString::new(name).expect("CString::new failed");
        let c_value = CString::new(value).expect("CString::new failed");
        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return -1;
        }
        unsafe { mpv_set_option_string(ctx, c_name.as_ptr(), c_value.as_ptr()) as i32 }
    }

    pub fn get_property_string(&self, name: &str) -> Result<String, String> {
        let c_name = CString::new(name).map_err(|_| "Invalid property name".to_string())?;
        let ctx = self.ctx_ptr();
        if ctx.is_null() {
            return Err("MPV context is not initialized".to_string());
        }

        unsafe {
            let value_ptr = mpv_get_property_string(ctx, c_name.as_ptr());
            if value_ptr.is_null() {
                return Err(format!("Failed to get MPV property: {name}"));
            }
            let value = CStr::from_ptr(value_ptr).to_string_lossy().into_owned();
            mpv_free(value_ptr as *mut c_void);
            Ok(value)
        }
    }

    pub fn start_event_listener(&self) {
        self.stop_event_listener();
        self.event_loop_stop.store(false, Ordering::SeqCst);
        self.eof_reached.store(false, Ordering::SeqCst);
        let app_handle_clone = self.app_handle.clone();
        let stop_flag = self.event_loop_stop.clone();
        let is_playing = self.is_playing.clone();
        let is_rendering = self.is_rendering.clone();
        let eof_reached = self.eof_reached.clone();
        let handle = std::thread::spawn(move || {
            mpv_event_loop(
                app_handle_clone,
                stop_flag,
                is_playing,
                is_rendering,
                eof_reached,
            )
        });
        if let Ok(mut guard) = self.event_loop_handle.lock() {
            *guard = Some(handle);
        }
    }

    pub fn stop_event_listener(&self) {
        self.event_loop_stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.event_loop_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
        self.eof_reached.store(false, Ordering::SeqCst);
    }

    pub fn restart_event_listener(&self) {
        self.start_event_listener();
    }

    pub fn eof_reached(&self) -> bool {
        self.eof_reached.load(Ordering::Acquire)
    }

    fn start_render_loop(&self) {
        self.stop_render_loop();
        let utils = self.soia_utils.load(Ordering::Acquire);
        if utils.is_null() {
            return;
        }

        let enabled = unsafe { soia_utils_uses_render_context(utils) != 0 };
        if !enabled {
            return;
        }

        self.render_loop_stop.store(false, Ordering::SeqCst);
        let stop_flag = self.render_loop_stop.clone();
        let utils_addr = utils as usize;
        let handle = std::thread::spawn(move || {
            let utils_ptr = utils_addr as *mut SoiaUtils;
            while !stop_flag.load(Ordering::Relaxed) {
                unsafe {
                    soia_utils_render_context_update(utils_ptr);
                }
                std::thread::sleep(Duration::from_millis(8));
            }
        });
        if let Ok(mut guard) = self.render_loop_handle.lock() {
            *guard = Some(handle);
        }
    }

    fn stop_render_loop(&self) {
        self.render_loop_stop.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.render_loop_handle.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn terminate(&self) {
        self.shutdown(true);
    }

    fn shutdown(&self, terminate: bool) {
        self.stop_event_listener();
        self.stop_render_loop();
        let mut reader = self.log_reader.lock().unwrap_or_else(|error| error.into_inner());
        drop(reader.take());
        shutdown_mpv_and_soia(&self.ctx, &self.soia_utils, terminate);
    }
}

impl Drop for MpvHandle {
    fn drop(&mut self) {
        self.shutdown(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpv::ffi::{mpv_event_id, mpv_wait_event, MpvEventEndFile, MpvEventStartFile};
    use std::time::Instant;

    struct HeadlessPlayer(*mut c_void);

    impl Drop for HeadlessPlayer {
        fn drop(&mut self) {
            unsafe { mpv_terminate_destroy(self.0) }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn explicit_config_cannot_reenable_automatic_mpv_conf_loading() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        ensure_numeric_locale_for_mpv();
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("soia.log");
        let selected = temp.path().join("selected.conf");
        std::fs::write(&log, "existing log\n").unwrap();
        std::fs::write(&selected, "config=yes\ntitle=selected\n").unwrap();
        std::fs::write(
            temp.path().join("mpv.conf"),
            format!("title=automatic\nlog-file='{}'\n", log.display()),
        ).unwrap();
        let selected = CString::new(selected.to_string_lossy().as_bytes()).unwrap();
        // Isolate mpv's automatic config search without changing MPV_HOME for other tests.
        let dir = CString::new(temp.path().to_string_lossy().as_bytes()).unwrap();
        unsafe {
            let ctx = mpv_create();
            assert!(!ctx.is_null());
            let _player = HeadlessPlayer(ctx);
            assert!(mpv_set_option_string(ctx, c"config-dir".as_ptr(), dir.as_ptr()) >= 0);
            assert!(mpv_load_config_file(ctx, selected.as_ptr()) >= 0);
            set_mpv_initial_options(ctx, &Default::default());
            set_initial_option(ctx, "vo", "null");
            set_initial_option(ctx, "ao", "null");
            assert!(mpv_initialize(ctx) >= 0);
            let title = mpv_get_property_string(ctx, c"options/title".as_ptr());
            assert!(!title.is_null());
            let title_value = CStr::from_ptr(title).to_owned();
            mpv_free(title.cast());
            assert_eq!(title_value.as_c_str(), c"selected");
        }
        assert_eq!(std::fs::read_to_string(log).unwrap(), "existing log\n");
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn mpv_logs_follow_runtime_level_without_native_file_output() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        ensure_numeric_locale_for_mpv();
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("soia.log");
        let config = temp.path().join("mpv.conf");
        std::fs::write(&config, format!("log-file='{}'\n", log.display())).unwrap();
        let config = CString::new(config.to_string_lossy().as_bytes()).unwrap();
        unsafe {
            let ctx = mpv_create();
            assert!(!ctx.is_null());
            let _player = HeadlessPlayer(ctx);
            let mut reader = MpvLogReader::subscribe(ctx, Arc::default()).unwrap();
            assert!(mpv_load_config_file(ctx, config.as_ptr()) >= 0);
            set_mpv_initial_options(ctx, &Default::default());
            for (name, value) in [("vo", "null"), ("ao", "null"), ("msg-level", "all=warn")] {
                set_initial_option(ctx, name, value);
            }
            assert!(mpv_initialize(ctx) >= 0);
            let (tx, rx) = std::sync::mpsc::channel();
            reader.start(move |level, prefix, text| {
                if level == "info" && !prefix.is_empty() && text.starts_with("soia-test-") {
                    let _ = tx.send(text.to_string());
                }
            });
            let print = |text: &CStr| {
                let args = [c"print-text".as_ptr(), text.as_ptr(), std::ptr::null()];
                assert!(mpv_command(ctx, args.as_ptr()) >= 0);
            };
            print(c"soia-test-hidden");
            set_initial_option(ctx, "msg-level", "all=info");
            print(c"soia-test-visible");
            assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "soia-test-visible");
            drop(reader);
            assert!(!log.exists());
        }
    }

    #[test]
    fn failed_loads_of_the_same_path_report_their_own_entry_ids() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        ensure_numeric_locale_for_mpv();
        unsafe {
            let ctx = mpv_create();
            assert!(!ctx.is_null());
            let _player = HeadlessPlayer(ctx);
            for (name, value) in [("config", "no"), ("vo", "null"), ("ao", "null"), ("idle", "yes"), ("terminal", "no")] {
                assert!(mpv_set_option_string(ctx, CString::new(name).unwrap().as_ptr(), CString::new(value).unwrap().as_ptr()) >= 0);
            }
            assert!(mpv_initialize(ctx) >= 0);
            let missing = CString::new(format!("soia-missing-{}.mp4", uuid::Uuid::new_v4())).unwrap();
            let args = [c"loadfile".as_ptr(), missing.as_ptr(), std::ptr::null()];
            let mut previous = None;
            for _ in 0..2 {
                let (result, id) = loadfile_with_entry_id(ctx, args.as_ptr());
                assert_eq!(result, 0);
                assert_ne!(id, previous);
                previous = id;
                let mut started = None;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    assert!(Instant::now() < deadline, "no END_FILE for {id:?}");
                    let Some(event) = mpv_wait_event(ctx, 0.05).as_ref() else { continue; };
                    match event.event_id {
                        mpv_event_id::MPV_EVENT_START_FILE => {
                            started = Some(event.data.cast::<MpvEventStartFile>().as_ref().unwrap().playlist_entry_id);
                        }
                        mpv_event_id::MPV_EVENT_END_FILE => {
                            let end = event.data.cast::<MpvEventEndFile>().as_ref().unwrap();
                            assert!(end.error < 0);
                            assert_eq!(started, id);
                            assert_eq!(Some(end.playlist_entry_id), id);
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}
