use super::ffi::{
    mpv_command, mpv_destroy, mpv_error_string, mpv_event_id, mpv_format, mpv_free, mpv_get_property_string,
    mpv_get_property, mpv_free_node_contents, mpv_hook_add, mpv_hook_continue, mpv_set_property_string, MpvEventHook,
    mpv_node, mpv_observe_property, mpv_wait_event, MpvEventEndFile, MpvEventProperty, MpvEventStartFile,
};
use super::hdr_output::HdrOutputController;
use super::logging::{failure_line, FileTiming, YoutubeBufferLog};
use super::series_match::SeriesMatcher;
use super::ytdlp::StreamRecovery;
use crate::commands::playback::{try_playback_fallback, PlaybackFailure};
use crate::core::state::{cast_recovery_error, CastMirror};
use crate::media_gateway::{PlaybackEntries, PlaybackEntryEnd};
use crate::AppState;
use log::{debug, error, info, trace, warn};
use serde::Serialize;
use std::ffi::{c_void, CStr, CString};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

const SEEK_DOWNLOAD_SPEED_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

fn audio_output_unavailable(current_ao: Option<&str>) -> bool {
    current_ao.is_none_or(|ao| {
        let ao = ao.trim();
        ao.is_empty() || ao == "null"
    })
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use keepawake::{Builder, KeepAwake};

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub struct WakeLockManager {
    lock: Option<KeepAwake>,
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl WakeLockManager {
    pub fn new() -> Self {
        Self { lock: None }
    }

    pub fn update(&mut self, should_keep_awake: bool) {
        if self.lock.is_some() == should_keep_awake {
            return;
        }
        if !should_keep_awake {
            self.lock = None;
            info!(target: "soia::power", "Wake lock disabled");
            return;
        }
        match Builder::default()
            .display(true)
            .idle(false)
            .create()
        {
            Ok(lock) => {
                self.lock = Some(lock);
                info!(target: "soia::power", "Wake lock enabled");
            }
            Err(e) => warn!(target: "soia::power", "Failed to acquire wake lock: {e}"),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl Drop for WakeLockManager {
    fn drop(&mut self) {
        self.update(false);
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub struct WakeLockManager;

#[cfg(any(target_os = "android", target_os = "ios"))]
impl WakeLockManager {
    pub fn new() -> Self {
        Self
    }

    pub fn update(&mut self, _should_keep_awake: bool) {
        #[cfg(target_os = "android")]
        crate::android_surface::set_playing(_should_keep_awake);
    }
}

#[cfg(target_os = "android")]
impl Drop for WakeLockManager {
    fn drop(&mut self) {
        self.update(false);
    }
}

#[cfg(any(target_os = "android", test))]
fn android_video_layout(params: &serde_json::Value) -> (i32, i32, i32) {
    // mpv's dw/dh include crop and pixel aspect ratio, before display rotation.
    let dimension = |name: &str| {
        params[name].as_i64().and_then(|v| i32::try_from(v).ok()).filter(|v| *v > 0)
    };
    // Before the first decoded frame mpv can return just the coded w/h.
    // Those must not be applied to the previous file's last frame.
    let (Some(width), Some(height)) = (dimension("dw"), dimension("dh")) else {
        return (0, 0, 0);
    };
    let rotation = match params["rotate"].as_i64().unwrap_or(0).rem_euclid(360) {
        degrees @ (90 | 180 | 270) => degrees as i32,
        _ => 0,
    };
    (width, height, rotation)
}

#[derive(Serialize, Clone)]
struct ProgressPayload {
    time_pos: f64,
    duration: f64,
    buffered_pos: f64,
    is_playing: bool,
    video_bitrate: f64,
    is_buffering: bool,
    download_speed_bps: f64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct EndFilePayload {
    reason: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackEventIdentity {
    generation: u64,
    playback_key: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileLoadedPayload {
    #[serde(flatten)]
    identity: PlaybackEventIdentity,
    #[serde(skip_serializing_if = "Option::is_none")]
    hls: Option<HlsTimeline>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receiver_live: Option<bool>,
}

impl FileLoadedPayload {
    fn new(identity: PlaybackEventIdentity, hls: Option<HlsTimeline>, receiver_live: Option<&AtomicBool>) -> Self {
        Self { identity, hls, receiver_live: receiver_live.map(|live| live.load(Ordering::Relaxed)) }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HlsTimeline {
    is_live: bool,
    seekable: bool,
}

impl HlsTimeline {
    fn new(is_live: bool, seekable: Option<bool>, partially_seekable: Option<bool>) -> Self {
        // A cache-only seek range cannot back the full duration slider.
        Self { is_live, seekable: seekable == Some(true) && partially_seekable == Some(false) }
    }
}

fn notify_current_playback(
    coordinator: &crate::core::playback_loading::PlaybackLoadCoordinator,
    playback: Option<&(u64, String)>,
    notify: impl FnOnce(Option<PlaybackEventIdentity>),
) {
    if let Some((generation, key)) = playback {
        coordinator.execute_if_mpv_current(*generation, || {
            notify(Some(PlaybackEventIdentity {
                generation: *generation,
                playback_key: key.clone(),
            }));
        });
    } else {
        // Keep the original null payload for mpv playback without a Core load token.
        notify(None);
    }
}

pub(crate) fn notify_deferred_seek(app: &AppHandle, generation: u64, key: &str) {
    let state = app.state::<AppState>();
    state.playback_load_coordinator.execute_if_mpv_current(generation, || {
        emit_event(app, "mpv-playback-restart", PlaybackEventIdentity { generation, playback_key: key.to_owned() });
    });
}

#[derive(Serialize, Clone)]
struct MediaTrack {
    id: i64,
    track_type: String,
    title: String,
    lang: String,
    selected: bool,
    codec: Option<String>,
    codec_desc: Option<String>,
    decoder_desc: Option<String>,
    demux_w: Option<i64>,
    demux_h: Option<i64>,
    demux_fps: Option<f64>,
    demux_bitrate: Option<i64>,
    demux_samplerate: Option<i64>,
    demux_channels: Option<String>,
    demux_channel_count: Option<i64>,
    fps: Option<f64>,
    w: Option<i64>,
    h: Option<i64>,
    is_default: Option<bool>,
    forced: Option<bool>,
    external: Option<bool>,
    external_filename: Option<String>,
}

impl From<&MediaTrack> for crate::protocol::MediaTrackDto {
    fn from(track: &MediaTrack) -> Self {
        Self {
            id: track.id,
            track_type: track.track_type.clone(),
            title: track.title.clone(),
            lang: track.lang.clone(),
            selected: track.selected,
            codec: track.codec.clone(),
            codec_desc: track.codec_desc.clone(),
            decoder_desc: track.decoder_desc.clone(),
            demux_w: track.demux_w,
            demux_h: track.demux_h,
            demux_fps: track.demux_fps,
            demux_bitrate: track.demux_bitrate,
            demux_samplerate: track.demux_samplerate,
            demux_channels: track.demux_channels.clone(),
            demux_channel_count: track.demux_channel_count,
            fps: track.fps,
            w: track.w,
            h: track.h,
            is_default: track.is_default,
            forced: track.forced,
            external: track.external,
            external_filename: track.external_filename.clone(),
        }
    }
}

/// Classifies decoded video using mpv's canonical transfer names.
///
/// mpv defines these strings in `pl_csp_trc_names` (`video/csputils.c`),
/// where `pq` and `hlg` map to libplacebo's `PL_COLOR_TRC_PQ` and
/// `PL_COLOR_TRC_HLG`. They are the two HDR transfer functions defined by
/// ITU-R BT.2100. libmpv exposes `video-params/gamma` as a string and has no
/// equivalent HDR boolean, so transfer is more reliable than optional peak or
/// mastering metadata.
fn is_hdr_transfer(transfer: &str) -> bool {
    matches!(
        transfer.trim().to_ascii_lowercase().as_str(),
        "pq" | "hlg"
    )
}

fn emit_event<T: Serialize + Clone>(app_handle: &AppHandle, name: &str, payload: T) -> bool {
    if let Err(e) = app_handle.emit(name, payload) {
        error!("Failed to emit {name}: {e:?}");
        false
    } else {
        true
    }
}

#[cfg(not(target_os = "macos"))]
fn update_hdr_content_state(
    _app_handle: &AppHandle,
    _hdr_output: &mut HdrOutputController,
    _is_hdr_content: bool,
) {
}

#[cfg(target_os = "macos")]
fn update_hdr_content_state(
    app_handle: &AppHandle,
    hdr_output: &mut HdrOutputController,
    is_hdr_content: bool,
) {
    if hdr_output.is_enabled() == is_hdr_content {
        return;
    }

    let state: tauri::State<'_, AppState> = app_handle.state();
    let result = crate::with_mpv(&state, |mpv_guard| {
        let output_updated = hdr_output.update(mpv_guard, is_hdr_content);
        state
            .shader_pipeline
            .set_hdr_content(app_handle, mpv_guard, is_hdr_content)
            .map(|_| output_updated)
    });
    match result {
        Ok(_output_updated) => {
            #[cfg(target_os = "macos")]
            if _output_updated {
                if let Some(window) = app_handle.get_webview_window("main") {
                    if let Ok(mpv_guard) = state.mpv_player.lock() {
                        crate::platform::set_mpv_hdr_output(
                            &window,
                            mpv_guard.soia_utils_ptr() as usize,
                            is_hdr_content,
                        );
                    }
                }
            }
        }
        Err(error) => error!("Failed to update HDR brightness routing: {error}"),
    }
}

fn emit_progress(
    app_handle: &AppHandle,
    time_pos: f64,
    duration: f64,
    buffered_pos: f64,
    is_playing: bool,
    video_bitrate: f64,
    is_buffering: bool,
    download_speed_bps: f64,
) {
    emit_event(
        app_handle,
        "mpv-progress-update",
        ProgressPayload {
            time_pos,
            duration,
            buffered_pos,
            is_playing,
            video_bitrate,
            is_buffering,
            download_speed_bps,
        },
    );
}

fn update_snapshot(
    app_handle: &AppHandle,
    update: impl FnOnce(&mut crate::core::state::PlaybackSnapshot),
) -> bool {
    let state: tauri::State<'_, AppState> = app_handle.state();
    if matches!(
        crate::core::playback_service::PlaybackService::current_output_target(&state),
        crate::core::playback_service::PlaybackOutputTarget::Cast { .. }
    ) {
        return false;
    }
    let snapshot = state.playback_state.update(update);
    emit_event(app_handle, "playback-snapshot", snapshot);
    true
}

fn publish_playback_snapshot(
    app_handle: &AppHandle,
    position: f64,
    duration: f64,
    buffered_position: f64,
    is_playing: bool,
    is_buffering: bool,
    include_download_speed: bool,
    title: Option<Option<String>>,
) {
    let mut retired = false;
    if !update_snapshot(app_handle, |snapshot| {
        retired = snapshot.refreshing_youtube();
        if retired { return; }
        snapshot.position = sanitize_non_negative_f64(position);
        snapshot.duration = sanitize_non_negative_f64(duration);
        snapshot.buffered_position = sanitize_non_negative_f64(buffered_position);
        snapshot.is_playing = is_playing;
        snapshot.is_buffering = is_buffering;
        snapshot.download_speed_bps = if include_download_speed {
            crate::media_gateway::download_speed_bps()
        } else {
            0.0
        };
        if let Some(title) = title {
            snapshot.title = title;
        }
    }) || retired {
        return;
    }
    let state: tauri::State<'_, AppState> = app_handle.state();
    if let Ok(mut now_playing) = state.now_playing.lock() {
        now_playing.position = sanitize_non_negative_f64(position);
        now_playing.is_playing = is_playing;
    };
    crate::platform::apply_now_playing_status_async(app_handle);
}

fn end_file_reason_label(reason: c_int) -> &'static str {
    match reason {
        0 => "eof",
        2 => "stop",
        3 => "quit",
        4 => "error",
        5 => "redirect",
        _ => "unknown",
    }
}

fn failed_playback_for_end_file<'a>(
    reason: c_int,
    starting_playback: Option<&'a (u64, String)>,
    loaded_playback: Option<&'a (u64, String)>,
    redirected_playback: Option<&'a (u64, String)>,
) -> Option<&'a (u64, String)> {
    if reason == 4 {
        starting_playback.or(loaded_playback).or(redirected_playback)
    } else {
        None
    }
}

fn defer_denied_eof(app: &AppHandle, playback: Option<&(u64, String)>) {
    let Some((generation, _)) = playback else { return; };
    let state = app.state::<AppState>();
    state.playback_load_coordinator.execute_if_current(*generation, || {
        // At keep-open EOF mpv may accept "pause=no" without changing pause.
        // Route the next Play directly to recovery without waiting for mpv.
        let snapshot = state.playback_state.update(|snapshot| snapshot.set_youtube_refresh(Some(*generation)));
        emit_event(app, "playback-snapshot", snapshot);
    });
}

fn clear_source_load_error_for_playback(
    snapshot: &mut crate::core::state::PlaybackSnapshot,
    playback_key: &str,
) {
    if snapshot.source_loading
        || snapshot.source_load_error.is_none()
        || snapshot.source_loading_key.as_deref() != Some(playback_key)
    {
        return;
    }
    snapshot.source_load_error = None;
    snapshot.source_loading_key = None;
}

fn playback_error_message(error: c_int, playback_key: &str, resolution_error: Option<&str>) -> String {
    if let Some(message) = crate::playback_source::load::source_failure_hint(playback_key) {
        return message;
    }
    if matches!(error, -13 | -17) {
        if let Some(message) = resolution_error {
            return message.to_string();
        }
    }
    if error >= 0 {
        return "Failed to open media.".to_string();
    }
    let description = unsafe {
        let value = mpv_error_string(error);
        if value.is_null() {
            None
        } else {
            Some(CStr::from_ptr(value).to_string_lossy().into_owned())
        }
    };
    match description.filter(|value| !value.trim().is_empty()) {
        Some(description) => format!("Failed to open media: {description}"),
        None => "Failed to open media.".to_string(),
    }
}

const CACHE_METRIC_ABSOLUTE_TOLERANCE_SECS: f64 = 5.0;

fn sanitize_non_negative_f64(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn is_cache_metric_absolute(time_pos: f64, cache_time_metric: f64) -> bool {
    let safe_time_pos = sanitize_non_negative_f64(time_pos);
    let safe_cache_metric = sanitize_non_negative_f64(cache_time_metric);
    safe_cache_metric + CACHE_METRIC_ABSOLUTE_TOLERANCE_SECS >= safe_time_pos
}

fn parse_seekable_ranges(cache_state: &serde_json::Value) -> Vec<(f64, f64)> {
    let mut ranges = Vec::new();
    let Some(raw_ranges) = cache_state
        .get("seekable-ranges")
        .and_then(|value| value.as_array())
    else {
        return ranges;
    };

    for range in raw_ranges {
        let Some(start) = range.get("start").and_then(|value| value.as_f64()) else {
            continue;
        };
        let Some(end) = range.get("end").and_then(|value| value.as_f64()) else {
            continue;
        };
        let safe_start = sanitize_non_negative_f64(start);
        let safe_end = sanitize_non_negative_f64(end);
        if safe_start <= safe_end {
            ranges.push((safe_start, safe_end));
        } else {
            ranges.push((safe_end, safe_start));
        }
    }

    ranges
}

fn is_time_in_ranges(time_pos: f64, ranges: &[(f64, f64)]) -> bool {
    let safe_time_pos = sanitize_non_negative_f64(time_pos);
    ranges
        .iter()
        .any(|(start, end)| safe_time_pos >= *start && safe_time_pos <= *end)
}

fn compute_buffered_pos(time_pos: f64, duration: f64, cache_time_metric: f64) -> f64 {
    let safe_time_pos = sanitize_non_negative_f64(time_pos);
    let safe_cache_metric = sanitize_non_negative_f64(cache_time_metric);
    // Some MPV builds/sources report this metric as absolute cache-end timestamp,
    // others as "seconds ahead". Handle both forms with tolerance to avoid seek jitter.
    let treat_as_absolute = is_cache_metric_absolute(safe_time_pos, safe_cache_metric);
    let mut buffered_pos = if treat_as_absolute {
        safe_cache_metric
    } else {
        safe_time_pos + safe_cache_metric
    };
    if duration.is_finite() && duration > 0.0 {
        buffered_pos = buffered_pos.min(duration);
    }
    buffered_pos.max(safe_time_pos)
}

fn emit_end_file_and_progress(
    app_handle: &AppHandle,
    reason: c_int,
    loaded_playback: Option<&(u64, String)>,
    last_time_pos: &mut f64,
    last_duration: f64,
    last_buffered_pos: &mut f64,
    last_video_bitrate: &mut f64,
) {
    if let Err(error) = crate::flush_pending_play_history_entry(app_handle) {
        warn!("Failed to save play history at file end: {error}");
    }
    let reason_label = end_file_reason_label(reason);
    let ended_time_pos = if reason == 0 {
        if last_duration.is_finite() && last_duration > 0.0 {
            // MPV may not emit the final `time-pos` at EOF; force UI to full duration.
            last_duration
        } else {
            *last_time_pos
        }
    } else {
        0.0
    };
    match reason {
        0 => info!("Playback finished"),
        2 => info!("Playback stopped"),
        3 => debug!("Player quit"),
        4 => {} // The failure was reported with the mpv error code in END_FILE.
        5 => debug!("Playback redirected"),
        _ => info!("Playback ended reason={reason}"),
    }
    emit_event(
        app_handle,
        "mpv-end-file",
        EndFilePayload {
            reason: reason_label.to_string(),
        },
    );
    *last_time_pos = ended_time_pos;
    *last_buffered_pos = ended_time_pos;
    *last_video_bitrate = 0.0;
    trace!("Playback position={ended_time_pos:.3}s");
    emit_progress(
        app_handle,
        ended_time_pos,
        last_duration,
        ended_time_pos,
        false,
        0.0,
        false,
        0.0,
    );
    publish_playback_snapshot(
        app_handle,
        ended_time_pos,
        last_duration,
        ended_time_pos,
        false,
        false,
        false,
        None,
    );

    // Trigger Core auto-play-next on natural EOF
    if reason == 0 {
        let handle = app_handle.clone();
        // This key was bound when mpv emitted FILE_LOADED, so a delayed EOF
        // cannot accidentally target a newer Core playback request.
        let ended_playback = loaded_playback.cloned();
        if let Some((ended_generation, ended_key)) = ended_playback {
            tauri::async_runtime::spawn(async move {
                crate::commands::navigation::handle_end_of_file(
                    &handle,
                    ended_generation,
                    &ended_key,
                )
                .await;
            });
        }
    }
}

fn set_render_target_visible(app_handle: &AppHandle, visible: bool) {
    let app_state: tauri::State<'_, AppState> = app_handle.state::<AppState>();
    match app_state.mpv_player.lock() {
        Ok(mpv_guard) => mpv_guard.set_render_target_visible(visible),
        Err(err) => warn!("Failed to lock player for render target visibility: {err}"),
    };
}

fn emit_resize_if_changed(
    app_handle: &AppHandle,
    width: i64,
    height: i64,
    last_emit_width: &mut i64,
    last_emit_height: &mut i64,
) {
    if crate::platform::is_native_pip_enabled(app_handle) {
        return;
    }
    #[cfg(target_os = "linux")]
    if width > 0 && height > 0 && (width != *last_emit_width || height != *last_emit_height) {
        *last_emit_width = width;
        *last_emit_height = height;
    }

    #[cfg(not(target_os = "linux"))]
    if width > 0 && height > 0 && (width != *last_emit_width || height != *last_emit_height) {
        if emit_event(app_handle, "resize_window", (width, height)) {
            *last_emit_width = width;
            *last_emit_height = height;
        }
    }
}

fn observe_property(client: *mut c_void, id: u64, name: &str, format: mpv_format) {
    let c_name = CString::new(name).expect("Property name contains null byte");
    let result = unsafe { mpv_observe_property(client, id, c_name.as_ptr(), format) };
    if result < 0 {
        let target = if name.starts_with("audio-") || name == "current-ao" { "soia::audio" } else { module_path!() };
        warn!(target: target, "Failed to observe {name} (mpv error {result})");
    }
}

unsafe fn read_string_property(client: *mut c_void, name: &str) -> Option<String> {
    let name = CString::new(name).ok()?;
    let value_ptr = mpv_get_property_string(client, name.as_ptr());
    if value_ptr.is_null() {
        return None;
    }
    let value = CStr::from_ptr(value_ptr).to_string_lossy().into_owned();
    mpv_free(value_ptr as *mut c_void);
    Some(value)
}

unsafe fn read_eof_reached(client: *mut c_void) -> Option<bool> {
    read_flag(client, c"eof-reached")
}

unsafe fn read_flag(client: *mut c_void, name: &CStr) -> Option<bool> {
    let mut flag: c_int = 0;
    let result = mpv_get_property(
        client, name.as_ptr(), mpv_format::MPV_FORMAT_FLAG,
        (&mut flag as *mut c_int).cast(),
    );
    (result >= 0).then_some(flag != 0)
}

fn can_resume(seekable: Option<bool>, partially_seekable: Option<bool>) -> bool {
    // A cache built during this playback cannot contain a previous session's position.
    seekable != Some(false) && partially_seekable != Some(true)
}

// The demuxer is available at on_preloaded. FILE_LOADED would race mpv's initial seek.
unsafe fn apply_deferred_start(client: *mut c_void, generation: u64, position: f64) {
    if !can_resume(read_flag(client, c"seekable"), read_flag(client, c"partially-seekable")) {
        debug!("Skipping automatic resume generation={generation} reason=not_seekable");
        return;
    }
    let Ok(value) = CString::new(position.to_string()) else { return };
    let result = mpv_set_property_string(client, c"file-local-options/start".as_ptr(), value.as_ptr());
    if result < 0 {
        warn!("Failed to apply automatic resume generation={generation} error={result}");
    }
}

unsafe fn run_client_command(client: *mut c_void, args: &[&str]) -> c_int {
    let strings = args
        .iter()
        .filter_map(|value| CString::new(*value).ok())
        .collect::<Vec<_>>();
    if strings.len() != args.len() {
        return -1;
    }
    let mut raw = strings
        .iter()
        .map(|value| value.as_ptr())
        .collect::<Vec<_>>();
    raw.push(std::ptr::null());
    mpv_command(client, raw.as_ptr())
}

type AudioRouteSignature = (String, String, String);

fn audio_route_signature(
    audio_spdif: &str,
    device: &str,
    exclusive: bool,
) -> AudioRouteSignature {
    (
        audio_spdif.to_string(),
        device.to_string(),
        if exclusive { "yes" } else { "no" }.to_string(),
    )
}

unsafe fn apply_audio_route(
    client: *mut c_void,
    signature: &AudioRouteSignature,
    context: &str,
) {
    for args in [
        ["set", "audio-spdif", signature.0.as_str()],
        ["set", "audio-device", signature.1.as_str()],
        ["set", "audio-exclusive", signature.2.as_str()],
    ] {
        let result = run_client_command(client, &args);
        if result < 0 {
            warn!(
                target: "soia::audio",
                "Failed to set {} during {context} (mpv error {result})", args[1]
            );
        }
    }
}

pub(super) unsafe fn set_track_id(client: *mut c_void, kind: crate::store::track_preferences::TrackKind, id: i64) -> bool {
    let value = if id == 0 { "no".to_string() } else { id.to_string() };
    let result = run_client_command(client, &["set", kind.property(), &value]);
    if result < 0 {
        warn!("Failed to restore {}={value} (mpv error {result})", kind.property());
    }
    result >= 0
}

unsafe fn apply_carried_track_ids(app: &AppHandle, client: *mut c_void, playback: &Option<(u64, String)>, sid: i64, aid: i64) {
    let Some((generation, _)) = playback else { return };
    app.state::<AppState>().track_selection.carry(*generation, sid, aid, |kind, id| {
        set_track_id(client, kind, id);
    });
}

pub(super) unsafe fn read_tracks_for_restore(client: *mut c_void) -> Vec<crate::protocol::MediaTrackDto> {
    let mut node: mpv_node = std::mem::zeroed();
    let name = CString::new("track-list").unwrap();
    if mpv_get_property(client, name.as_ptr(), mpv_format::MPV_FORMAT_NODE, &mut node as *mut _ as *mut c_void) < 0 {
        return Vec::new();
    }
    let value = parse_node(&mut node);
    mpv_free_node_contents(&mut node);
    value.as_array().into_iter().flatten().map(|item| crate::protocol::MediaTrackDto {
        id: item["id"].as_i64().unwrap_or(0),
        track_type: item["type"].as_str().unwrap_or("").to_string(),
        external: item["external"].as_bool(),
        external_filename: item["external-filename"].as_str().map(str::to_string),
        ..Default::default()
    }).collect()
}

pub(super) unsafe fn restore_track_preferences(app: &AppHandle, client: *mut c_void, generation: u64, tracks: &[crate::protocol::MediaTrackDto]) {
    app.state::<AppState>().track_selection.restore(generation, tracks, |kind, id| {
        set_track_id(client, kind, id)
    });
}

#[cfg(target_os = "linux")]
fn sync_render_target_after_file_loaded(app_handle: &AppHandle) {
    let Some(window) = app_handle.get_webview_window("main") else {
        warn!("Main window unavailable for render target sync");
        return;
    };
    if let Err(error) = crate::app_bootstrap::sync_mpv_render_target_to_window(&window) {
        warn!("Failed to sync render target after file load: {error}");
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn emit_pip_state_on_pause_change(
    app_handle: &AppHandle,
    is_paused: bool,
    width: i64,
    height: i64,
    last_pip_paused: &mut bool,
) {
    if is_paused == *last_pip_paused {
        return;
    }
    crate::platform::update_native_pip_state(app_handle, is_paused, width, height);
    *last_pip_paused = is_paused;
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn emit_pip_state_on_video_size_change(
    app_handle: &AppHandle,
    is_paused: bool,
    width: i64,
    height: i64,
    last_pip_aspect_width: &mut i64,
    last_pip_aspect_height: &mut i64,
    last_pip_paused: &mut bool,
) {
    if width <= 1 || height <= 1 {
        return;
    }
    if width == *last_pip_aspect_width && height == *last_pip_aspect_height {
        return;
    }
    crate::platform::update_native_pip_state(app_handle, is_paused, width, height);
    *last_pip_aspect_width = width;
    *last_pip_aspect_height = height;
    *last_pip_paused = is_paused;
}

pub(super) unsafe fn parse_node(node: *mut mpv_node) -> serde_json::Value {
    let node = &*node;
    match node.format {
        mpv_format::MPV_FORMAT_NONE => serde_json::Value::Null,
        mpv_format::MPV_FORMAT_STRING => {
            let c_str = CStr::from_ptr(node.u.string);
            serde_json::Value::String(c_str.to_string_lossy().into_owned())
        }
        mpv_format::MPV_FORMAT_FLAG => serde_json::Value::Bool(node.u.flag != 0),
        mpv_format::MPV_FORMAT_INT64 => serde_json::Value::Number(node.u.int64.into()),
        mpv_format::MPV_FORMAT_DOUBLE => serde_json::json!(node.u.double),
        mpv_format::MPV_FORMAT_NODE_ARRAY | mpv_format::MPV_FORMAT_NODE_MAP => {
            let list = &*node.u.list;
            if node.format == mpv_format::MPV_FORMAT_NODE_ARRAY {
                let mut arr = Vec::new();
                for i in 0..list.num {
                    arr.push(parse_node(list.values.offset(i as isize)));
                }
                serde_json::Value::Array(arr)
            } else {
                let mut map = serde_json::Map::new();
                for i in 0..list.num {
                    let key = CStr::from_ptr(*list.keys.offset(i as isize));
                    let value = parse_node(list.values.offset(i as isize));
                    map.insert(key.to_string_lossy().into_owned(), value);
                }
                serde_json::Value::Object(map)
            }
        }
        _ => serde_json::Value::Null,
    }
}

pub(super) fn mpv_event_loop(
    app_handle: AppHandle,
    stop_flag: Arc<AtomicBool>,
    is_playing: Arc<AtomicBool>,
    is_rendering: Arc<AtomicBool>,
    eof_reached: Arc<AtomicBool>,
) {
    eof_reached.store(false, Ordering::SeqCst);
    let event_client: *mut c_void;
    {
        let app_state: tauri::State<'_, AppState> = app_handle.state::<AppState>();
        let mpv_player_guard = match app_state.mpv_player.lock() {
            Ok(guard) => guard,
            Err(err) => {
                error!("Failed to lock player: {err}");
                return;
            }
        };
        event_client = match mpv_player_guard.create_client("event_loop_client") {
            Ok(ptr) => ptr,
            Err(e) => {
                error!("Failed to create event client: {e}");
                return;
            }
        };
    }

    let diagnostics = app_handle.state::<AppState>().diagnostics.clone();
    let mut sample_schedule = crate::diagnostics::SampleSchedule::default();
    let mut playback_speed: Option<f64> = None;
    let mut render_probe = super::telemetry::RenderProbe::default();
    let mut unload_drops = None;
    let mut hr_seek = None;
    let mut diagnostic_seek = false;
    let mut seek_deadline: Option<Instant> = None;
    let mut wake_lock_manager = WakeLockManager::new();

    const TIME_POS_ID: u64 = 1;
    const DURATION_ID: u64 = 2;
    const PAUSE_ID: u64 = 3;
    const WIDTH_ID: u64 = 4;
    const HEIGHT_ID: u64 = 5;
    const TRACK_ID: u64 = 6;
    const VIDEO_BITRATE_ID: u64 = 7;
    const MEDIA_TITLE_ID: u64 = 8;
    const EOF_REACHED_ID: u64 = 9;
    const DEMUXER_CACHE_TIME_ID: u64 = 10;
    const DEMUXER_CACHE_STATE_ID: u64 = 11;
    const PAUSED_FOR_CACHE_ID: u64 = 12;
    const HWDEC_CURRENT_ID: u64 = 13;
    const VOLUME_ID: u64 = 14;
    const MUTE_ID: u64 = 15;
    const PLAYLIST_POSITION_ID: u64 = 16;
    const PLAYLIST_COUNT_ID: u64 = 17;
    const SPEED_ID: u64 = 18;
    const VIDEO_TRANSFER_ID: u64 = 19;
    const AUDIO_DEVICE_LIST_ID: u64 = 20;
    const CURRENT_AO_ID: u64 = 21;
    const AUDIO_OUT_PARAMS_ID: u64 = 22;
    const AUDIO_CODEC_NAME_ID: u64 = 23;
    const AUDIO_DECODER_ID: u64 = 24;
    const HR_SEEK_ID: u64 = 26;
    #[cfg(target_os = "android")]
    const VIDEO_PARAMS_ID: u64 = 25;

    let mut last_time_pos: f64 = 0.0;
    let mut has_observed_time_pos = false;
    let mut last_duration: f64 = 0.0;
    let mut last_is_paused: bool = false;
    let mut last_video_bitrate: f64 = 0.0;
    let mut last_demuxer_cache_time: f64 = 0.0;
    let mut last_buffered_pos: f64 = 0.0;
    let mut last_is_buffering: bool = false;
    let mut last_download_speed_bps: f64 = 0.0;
    let mut seek_speed_refresh_active = false;
    let mut next_seek_speed_refresh_at: Option<Instant> = None;
    let mut notify_start: bool = false;
    let mut file_timing = FileTiming::default();
    let mut monitor_log_file = true;
    let mut width: i64 = 0;
    let mut height: i64 = 0;
    let mut last_emit_width: i64 = 0;
    let mut last_emit_height: i64 = 0;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut last_pip_aspect_width: i64 = 0;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut last_pip_aspect_height: i64 = 0;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut last_pip_paused: bool = false;
    let mut last_media_title: Option<String> = None;
    let mut last_hwdec_current: Option<String> = None;
    let mut hdr_output = HdrOutputController::default();
    let mut end_file_emitted_for_current_item: bool = false;
    let mut ignore_next_cache_update_after_seek: bool = false;
    let mut freeze_buffered_pos_until_cache_refresh: bool = false;
    let mut pending_seek_cache_range_check: bool = false;
    let mut seek_from_time_pos: f64 = 0.0;
    let mut seek_from_buffered_pos: f64 = 0.0;
    let mut last_seekable_ranges: Vec<(f64, f64)> = Vec::new();
    let mut current_audio_ao: Option<String> = None;
    let mut pending_audio_reload_at: Option<Instant> = None;
    let mut last_audio_route_signature: Option<AudioRouteSignature> = None;
    let media_title_name = CString::new("media-title").expect("Property name contains null byte");
    let hwdec_current_name =
        CString::new("hwdec-current").expect("Property name contains null byte");
    let video_transfer_name =
        CString::new("video-params/gamma").expect("Property name contains null byte");

    let mut series_matcher = SeriesMatcher::new();
    let mut last_selected_sid: i64 = 0;
    let mut last_selected_aid: i64 = 0;
    let mut carried_sid: i64 = 0;
    let mut carried_aid: i64 = 0;
    let mut is_current_file_loaded: bool = false;
    let mut playback_entries = PlaybackEntries::default();
    let mut starting_playback: Option<(u64, String)> = None;
    let mut deferred_start = None;
    let mut local_hls_live = None;
    let mut receiver_live = None;
    let mut stream_recovery = StreamRecovery::Inactive;
    let mut youtube_buffer = YoutubeBufferLog::default();
    let mut denied_at_end = None;
    let mut youtube_seek = None;
    let mut loaded_playback: Option<(u64, String)> = None;
    let mut redirected_playback: Option<(u64, String)> = None;
    let mut external_tracks = super::external_tracks::ExternalTrackLoader::default();

    unsafe {
        const RESUME_HOOK: u64 = 1;
        const UNLOAD_HOOK: u64 = 2;
        if mpv_hook_add(event_client, UNLOAD_HOOK, c"on_unload".as_ptr(), 50) < 0 {
            warn!("Final frame counter unavailable for non-keep-open playback");
        }
        if mpv_hook_add(event_client, RESUME_HOOK, c"on_preloaded".as_ptr(), 50) < 0 {
            warn!("Automatic resume unavailable for live and playlist sources");
        }
        observe_property(
            event_client,
            TIME_POS_ID,
            "time-pos",
            mpv_format::MPV_FORMAT_DOUBLE,
        );
        observe_property(
            event_client,
            DURATION_ID,
            "duration",
            mpv_format::MPV_FORMAT_DOUBLE,
        );
        observe_property(event_client, PAUSE_ID, "pause", mpv_format::MPV_FORMAT_FLAG);
        #[cfg(target_os = "android")]
        observe_property(event_client, VIDEO_PARAMS_ID, "video-params", mpv_format::MPV_FORMAT_NODE);
        observe_property(
            event_client,
            WIDTH_ID,
            "width",
            mpv_format::MPV_FORMAT_INT64,
        );
        observe_property(
            event_client,
            HEIGHT_ID,
            "height",
            mpv_format::MPV_FORMAT_INT64,
        );
        observe_property(
            event_client,
            TRACK_ID,
            "track-list",
            mpv_format::MPV_FORMAT_NODE,
        );
        observe_property(
            event_client,
            VIDEO_BITRATE_ID,
            "video-bitrate",
            mpv_format::MPV_FORMAT_DOUBLE,
        );
        observe_property(
            event_client,
            MEDIA_TITLE_ID,
            "media-title",
            mpv_format::MPV_FORMAT_STRING,
        );
        observe_property(
            event_client,
            EOF_REACHED_ID,
            "eof-reached",
            mpv_format::MPV_FORMAT_FLAG,
        );
        observe_property(
            event_client,
            DEMUXER_CACHE_TIME_ID,
            "demuxer-cache-time",
            mpv_format::MPV_FORMAT_DOUBLE,
        );
        observe_property(
            event_client,
            DEMUXER_CACHE_STATE_ID,
            "demuxer-cache-state",
            mpv_format::MPV_FORMAT_NODE,
        );
        observe_property(
            event_client,
            PAUSED_FOR_CACHE_ID,
            "paused-for-cache",
            mpv_format::MPV_FORMAT_FLAG,
        );
        observe_property(
            event_client,
            HWDEC_CURRENT_ID,
            "hwdec-current",
            mpv_format::MPV_FORMAT_STRING,
        );
        observe_property(event_client, VOLUME_ID, "volume", mpv_format::MPV_FORMAT_DOUBLE);
        observe_property(event_client, MUTE_ID, "mute", mpv_format::MPV_FORMAT_FLAG);
        observe_property(event_client, PLAYLIST_POSITION_ID, "playlist-pos", mpv_format::MPV_FORMAT_INT64);
        observe_property(event_client, PLAYLIST_COUNT_ID, "playlist-count", mpv_format::MPV_FORMAT_INT64);
        observe_property(event_client, SPEED_ID, "speed", mpv_format::MPV_FORMAT_DOUBLE);
        observe_property(event_client, HR_SEEK_ID, "hr-seek", mpv_format::MPV_FORMAT_STRING);
        observe_property(
            event_client,
            VIDEO_TRANSFER_ID,
            "video-params/gamma",
            mpv_format::MPV_FORMAT_STRING,
        );
        observe_property(
            event_client,
            AUDIO_DEVICE_LIST_ID,
            "audio-device-list",
            mpv_format::MPV_FORMAT_NODE,
        );
        observe_property(
            event_client,
            CURRENT_AO_ID,
            "current-ao",
            mpv_format::MPV_FORMAT_STRING,
        );
        observe_property(
            event_client,
            AUDIO_OUT_PARAMS_ID,
            "audio-out-params",
            mpv_format::MPV_FORMAT_NODE,
        );
        observe_property(
            event_client,
            AUDIO_CODEC_NAME_ID,
            "audio-codec-name",
            mpv_format::MPV_FORMAT_STRING,
        );
        observe_property(
            event_client,
            AUDIO_DECODER_ID,
            "audio-decoder",
            mpv_format::MPV_FORMAT_STRING,
        );

        debug!("Observing player properties");

        loop {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            external_tracks.pump(&app_handle, event_client, &loaded_playback);
            let event = mpv_wait_event(event_client, 0.1);
            let event_at = Instant::now();
            if let Some(reply) = event.as_ref() {
                if matches!(reply.event_id, mpv_event_id::MPV_EVENT_GET_PROPERTY_REPLY) {
                    let property = if reply.error < 0 { None } else { reply.data.cast::<MpvEventProperty>().as_ref() };
                    render_probe.reply(&diagnostics, reply.reply_usrdata, property);
                    continue;
                }
                if matches!(reply.event_id, mpv_event_id::MPV_EVENT_HOOK) && reply.reply_usrdata == UNLOAD_HOOK {
                    if let Some(hook) = reply.data.cast::<MpvEventHook>().as_ref() {
                        // END_FILE is too late. Release mpv before any metrics,
                        // logging or UI work, including on error and replacement.
                        if is_current_file_loaded && !end_file_emitted_for_current_item {
                            unload_drops = super::telemetry::frame_drops(event_client);
                        }
                        if mpv_hook_continue(event_client, hook.id) < 0 {
                            warn!("Failed to continue mpv unload hook");
                        }
                    }
                    continue;
                }
            }
            if monitor_log_file {
                monitor_log_file = crate::logging::check_file_writer(&app_handle);
            }
            if pending_audio_reload_at.is_some_and(|deadline| event_at >= deadline) {
                pending_audio_reload_at = None;
                if audio_output_unavailable(current_audio_ao.as_deref()) {
                    let settings = app_handle.state::<AppState>().audio_output.settings();
                    let options = crate::audio_output::build_mpv_options(&settings);
                    let signature = audio_route_signature(
                        &options.audio_spdif,
                        &options.audio_device,
                        options.audio_exclusive,
                    );
                    apply_audio_route(event_client, &signature, "device recovery");
                    let result = run_client_command(event_client, &["ao-reload"]);
                    if result < 0 {
                        warn!(target: "soia::audio", "Failed to reload output (mpv error {result})");
                    } else {
                        info!(target: "soia::audio", "Retrying output after device list change");
                    }
                }
            }
            if event.is_null() {
                continue;
            }

            // A denied range can leave minutes of playable audio without a
            // file error. Check before a queued EOF can advance the playlist.
            // Consume a pending pause change before deciding whether to resume.
            let pause_change = matches!((*event).event_id, mpv_event_id::MPV_EVENT_PROPERTY_CHANGE)
                && (*event).reply_usrdata == PAUSE_ID;
            if let Some((generation, key)) = loaded_playback.as_ref().filter(|_| {
                is_current_file_loaded && !notify_start && !end_file_emitted_for_current_item
            }).or(denied_at_end.as_ref()) {
                let was_waiting = stream_recovery.waiting();
                stream_recovery.check(has_observed_time_pos.then_some(last_time_pos), |status, position| {
                    if pause_change { return None; }
                    let state = app_handle.state::<AppState>();
                    // Controls and cast handoff may themselves be waiting for an
                    // mpv event. Keep the denial armed until admission is free.
                    let _admission = state.playback_command_lock.try_lock().ok()?;
                    let output = crate::core::playback_service::PlaybackService::current_output_target(&state);
                    let controls = state.playback_state.youtube_controls(*generation);
                    super::ytdlp::resume_local(output, controls, position, |position| {
                        try_playback_fallback(&app_handle, &state, *generation, key,
                            PlaybackFailure::Denied { position, status })
                    })
                });
                if !was_waiting && stream_recovery.waiting() {
                    defer_denied_eof(&app_handle, loaded_playback.as_ref());
                }
                if !stream_recovery.waiting() { denied_at_end = None; }
            }

            let trace_youtube = matches!(stream_recovery, StreamRecovery::Watching(_)) && YoutubeBufferLog::enabled();
            if trace_youtube && !last_is_paused && !eof_reached.load(Ordering::Relaxed) {
                if let Some((generation, _)) = &loaded_playback {
                    youtube_buffer.sample(event_at, *generation, last_time_pos, last_is_buffering, &playback_entries);
                }
            }

            let boundary = matches!((*event).event_id, mpv_event_id::MPV_EVENT_START_FILE | mpv_event_id::MPV_EVENT_SEEK
                | mpv_event_id::MPV_EVENT_PLAYBACK_RESTART | mpv_event_id::MPV_EVENT_END_FILE);
            if boundary { render_probe.flush(&diagnostics); }
            if diagnostic_seek && seek_deadline.is_some_and(|deadline| event_at >= deadline) {
                seek_deadline = None;
                if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                    diagnostics.seek_waiting(*generation, event_at);
                }
            }
            let mut sample = |generation, trigger, position, entries: &PlaybackEntries, speed| {
                let buffered = if freeze_buffered_pos_until_cache_refresh { None } else {
                    last_seekable_ranges.iter().find(|&&(start, end)| start <= position && position <= end)
                        .map(|&(_, end)| end).or_else(|| (last_buffered_pos > 0.0).then_some(last_buffered_pos))
                };
                let (bytes_per_sec, rates) = entries.sampled_rates();
                let mut data = crate::diagnostics::Sample {
                    position, buffered, bytes_per_sec, rates, cache: youtube_buffer.buffered_seconds(), speed,
                    ..Default::default()
                };
                if matches!(trigger, "end" | "seek_start") {
                    render_probe.flush(&diagnostics);
                    if trigger == "end" {
                        data.drops = if matches!((*event).event_id, mpv_event_id::MPV_EVENT_END_FILE) {
                            unload_drops
                        } else {
                            super::telemetry::frame_drops(event_client)
                        };
                    }
                    diagnostics.sample(generation, trigger, data);
                } else {
                    render_probe.request(event_client, &diagnostics, generation, trigger, data);
                }
            };
            if !boundary && is_current_file_loaded && !notify_start && !end_file_emitted_for_current_item {
                if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                    let desync = diagnostics.take_desync_sample(*generation);
                    if sample_schedule.due(event_at, last_is_paused, last_is_buffering) || desync {
                        let trigger = if desync { "av_desync" } else { "periodic" };
                        sample(*generation, trigger, last_time_pos, &playback_entries, playback_speed);
                    }
                }
            }

            if seek_speed_refresh_active {
                let now = Instant::now();
                if next_seek_speed_refresh_at.is_some_and(|refresh_at| now >= refresh_at) {
                    let download_speed_bps = crate::media_gateway::download_speed_bps();
                    if download_speed_bps != last_download_speed_bps {
                        last_download_speed_bps = download_speed_bps;
                        update_snapshot(&app_handle, |snapshot| {
                            snapshot.download_speed_bps = download_speed_bps;
                        });
                    }
                    next_seek_speed_refresh_at = Some(now + SEEK_DOWNLOAD_SPEED_REFRESH_INTERVAL);
                }
            }

            match (*event).event_id {
                mpv_event_id::MPV_EVENT_HOOK => {
                    if let Some(hook) = (*event).data.cast::<MpvEventHook>().as_ref() {
                        let hook_id = hook.id;
                        if (*event).reply_usrdata == RESUME_HOOK {
                            if let (Some((generation, _)), Some(position)) = (starting_playback.as_ref(), deferred_start.take()) {
                                apply_deferred_start(event_client, *generation, position);
                            }
                        }
                        // Every hook must be released, including loads without a resume position.
                        if mpv_hook_continue(event_client, hook_id) < 0 {
                            warn!("Failed to continue mpv preload hook");
                        }
                    }
                }
                mpv_event_id::MPV_EVENT_COMMAND_REPLY => {
                    external_tracks.complete(&app_handle, event_client, (*event).reply_usrdata, (*event).error, &loaded_playback);
                }
                mpv_event_id::MPV_EVENT_START_FILE => {
                    file_timing = FileTiming::opening(event_at);
                    unload_drops = None;
                    diagnostic_seek = false;
                    external_tracks.cancel_all(event_client);
                    debug!("Opening file");
                    set_render_target_visible(&app_handle, true);
                    let entry_id = (*event).data.cast::<MpvEventStartFile>().as_ref()
                        .map(|start| start.playlist_entry_id);
                    playback_entries.start(entry_id);
                    denied_at_end = None;
                    youtube_seek = None;
                    notify_start = false;
                    end_file_emitted_for_current_item = false;
                    eof_reached.store(false, Ordering::SeqCst);
                    freeze_buffered_pos_until_cache_refresh = false;
                    pending_seek_cache_range_check = false;
                    last_seekable_ranges.clear();
                    last_time_pos = 0.0;
                    has_observed_time_pos = false;
                    last_duration = 0.0;
                    last_buffered_pos = 0.0;
                    last_is_buffering = false;
                    last_download_speed_bps = 0.0;
                    seek_speed_refresh_active = false;
                    next_seek_speed_refresh_at = None;
                    carried_sid = last_selected_sid;
                    carried_aid = last_selected_aid;
                    is_current_file_loaded = false;
                    is_playing.store(false, Ordering::Relaxed);
                    let audio_settings = app_handle.state::<AppState>().audio_output.settings();
                    let audio_options = crate::audio_output::build_mpv_options(&audio_settings);
                    let signature = audio_route_signature(
                        &audio_options.audio_spdif,
                        &audio_options.audio_device,
                        audio_options.audio_exclusive,
                    );
                    apply_audio_route(event_client, &signature, "file-start route");
                    last_audio_route_signature = Some(signature);
                    let mut pending_load = {
                        let state: tauri::State<'_, AppState> = app_handle.state();
                        state
                            .pending_playback_loads
                            .lock()
                            .ok()
                            .and_then(|mut pending| crate::core::playback_loading::take_pending_load(&mut pending, entry_id))
                    };
                    deferred_start = pending_load.as_ref().and_then(|load| load.deferred_start);
                    local_hls_live = pending_load.as_ref().and_then(|load| load.local_hls_live);
                    receiver_live = pending_load.as_mut().and_then(|load| load.receiver_live.take());
                    stream_recovery = pending_load.as_mut().and_then(|load| load.youtube_attempt.take())
                        .map_or(StreamRecovery::Inactive, StreamRecovery::Watching);
                    youtube_buffer = YoutubeBufferLog::default();
                    starting_playback = pending_load.map(|load| (load.generation, load.key));
                    if starting_playback.is_some() {
                        redirected_playback = None;
                    }
                    if let Some((generation, _)) = starting_playback.as_ref().or(redirected_playback.as_ref()) {
                        diagnostics.opening(*generation, entry_id);
                    }
                    sample_schedule = crate::diagnostics::SampleSchedule::default();
                    last_media_title = None;
                    update_hdr_content_state(&app_handle, &mut hdr_output, false);
                    publish_playback_snapshot(
                        &app_handle,
                        last_time_pos,
                        last_duration,
                        last_buffered_pos,
                        false,
                        last_is_buffering,
                        true,
                        None,
                    );
                    series_matcher.on_file_started();
                    if last_hwdec_current.take().is_some() {
                        emit_event(&app_handle, "mpv-hwdec-current", "");
                    }
                }
                mpv_event_id::MPV_EVENT_FILE_LOADED => {
                    let elapsed = file_timing.loaded(event_at);
                    let playback = starting_playback.as_ref().or(redirected_playback.as_ref());
                    if let Some((generation, _)) = playback {
                        diagnostics.loaded(*generation, elapsed);
                    }
                    if let (Some(elapsed_ms), Some((generation, _))) = (elapsed, playback) {
                        info!("File loaded generation={generation} elapsed_ms={elapsed_ms}");
                    } else {
                        info!("File loaded");
                    }
                    is_rendering.store(true, Ordering::Relaxed);
                    #[cfg(target_os = "linux")]
                    sync_render_target_after_file_loaded(&app_handle);
                    notify_start = true;
                    width = 0;
                    height = 0;
                    last_emit_width = 0;
                    last_emit_height = 0;
                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                    {
                        last_pip_aspect_width = 0;
                        last_pip_aspect_height = 0;
                    }
                    last_video_bitrate = 0.0;
                    last_demuxer_cache_time = 0.0;
                    last_buffered_pos = 0.0;
                    end_file_emitted_for_current_item = false;
                    ignore_next_cache_update_after_seek = false;
                    freeze_buffered_pos_until_cache_refresh = false;
                    pending_seek_cache_range_check = false;
                    last_seekable_ranges.clear();
                    last_is_buffering = false;
                    last_download_speed_bps = 0.0;
                    eof_reached.store(false, Ordering::SeqCst);
                    is_current_file_loaded = true;
                    loaded_playback = starting_playback.take();
                    if let Some((generation, key)) = loaded_playback.as_ref().filter(|(_, key)| crate::cast_receiver::is_receiver_key(key)) {
                        let seekable = read_flag(event_client, c"seekable") == Some(true)
                            && read_flag(event_client, c"partially-seekable") != Some(true);
                        crate::cast_receiver::ready(app_handle.clone(), *generation, key.clone(), seekable);
                    }
                    if let Some((generation, key)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                        let state: tauri::State<'_, AppState> = app_handle.state();
                        state.playback_load_coordinator.clear_resolution_error(*generation);
                        let _ = state.playback_load_coordinator.execute_if_current(*generation, || {
                            if state.playback_state.current().source_load_error.is_none() {
                                return;
                            }
                            let snapshot = state.playback_state.update(|snapshot| {
                                clear_source_load_error_for_playback(snapshot, key);
                            });
                            emit_event(&app_handle, "playback-snapshot", snapshot);
                        });
                    }
                    if let Some((generation, key)) = loaded_playback.as_ref() {
                        let tracks = read_tracks_for_restore(event_client);
                        let sources = app_handle.state::<AppState>().track_selection.saved_external_tracks(*generation, &tracks);
                        crate::core::external_tracks::restore_saved(&app_handle, *generation, key, sources);
                        restore_track_preferences(&app_handle, event_client, *generation, &tracks);
                    }
                    if let Some(title) = last_media_title.as_deref() {
                        if series_matcher.on_media_title_change(title) {
                            apply_carried_track_ids(
                                &app_handle,
                                event_client,
                                &loaded_playback,
                                carried_sid,
                                carried_aid,
                            );
                        }
                    }
                }
                mpv_event_id::MPV_EVENT_PLAYBACK_RESTART => {
                    let replaying = end_file_emitted_for_current_item && diagnostic_seek;
                    let ready_ms = file_timing.ready(event_at);
                    seek_speed_refresh_active = false;
                    next_seek_speed_refresh_at = None;
                    if !stream_recovery.blocks_eof() {
                        if let Some(eof) = playback_entries.restart(event_at, || read_eof_reached(event_client)) {
                            eof_reached.store(eof, Ordering::SeqCst);
                            if !eof {
                                end_file_emitted_for_current_item = false;
                            }
                        }
                    }
                    // mpv can restart without a new pause notification when the value is unchanged.
                    let file_is_playing = is_current_file_loaded
                        && !last_is_paused
                        && !eof_reached.load(Ordering::Relaxed);
                    is_playing.store(file_is_playing, Ordering::Relaxed);
                    let notify_file_loaded = notify_start;
                    notify_start = false;
                    let hls = if notify_file_loaded {
                        playback_entries.hls_live_status().or(local_hls_live).map(|live| HlsTimeline::new(
                            live,
                            read_flag(event_client, c"seekable"),
                            read_flag(event_client, c"partially-seekable"),
                        ))
                    } else {
                        None
                    };
                    if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                        if notify_file_loaded {
                            let dimension = |property: &str, observed: i64| {
                                if observed > 0 { return observed; }
                                read_string_property(event_client, property).and_then(|v| v.parse().ok()).unwrap_or_default()
                            };
                            diagnostics.video(*generation, crate::diagnostics::VideoInfo {
                                codec: read_string_property(event_client, "video-format").as_deref(),
                                audio_codec: read_string_property(event_client, "audio-codec-name").as_deref(),
                                hwdec: read_string_property(event_client, "hwdec-current").as_deref(),
                                vo: read_string_property(event_client, "current-vo").as_deref(),
                                ao: read_string_property(event_client, "current-ao").as_deref(),
                                width: dimension("video-params/w", width), height: dimension("video-params/h", height),
                                hdr: read_string_property(event_client, "video-params/gamma").as_deref().map(is_hdr_transfer),
                            });
                        }
                        if diagnostic_seek {
                            diagnostic_seek = false;
                            let position = read_string_property(event_client, "time-pos")
                                .and_then(|p| p.parse::<f64>().ok()).filter(|p| p.is_finite() && *p >= 0.0);
                            if replaying { sample_schedule.ready(event_at, last_is_buffering); }
                            let paused = read_flag(event_client, c"pause").unwrap_or(last_is_paused);
                            diagnostics.restarted(*generation, position, paused, event_at);
                            sample(*generation, "seek_end", position.unwrap_or(last_time_pos), &playback_entries, playback_speed);
                        }
                    }
                    let ready = ready_ms.map(|elapsed_ms| {
                        let paused = read_flag(event_client, c"pause").unwrap_or(last_is_paused);
                        (elapsed_ms, paused)
                    });
                    let state: tauri::State<'_, AppState> = app_handle.state();
                    if let Some((generation, target)) = youtube_seek.take() {
                        state.playback_state.finish_youtube_seek(generation, target);
                    }
                    if notify_file_loaded {
                        if let Some((generation, key)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                            state.playback_state.observe_cast_mirror(*generation, key, false);
                        }
                    }
                    notify_current_playback(
                        &state.playback_load_coordinator,
                        loaded_playback.as_ref().or(redirected_playback.as_ref()),
                        |identity| {
                            if notify_file_loaded {
                                if let Some((elapsed_ms, paused)) = ready {
                                    if let Some(id) = identity.as_ref() {
                                        diagnostics.ready(id.generation, elapsed_ms, paused);
                                        sample_schedule.ready(event_at, last_is_buffering);
                                        sample(id.generation, "ready", last_time_pos, &playback_entries, playback_speed);
                                        info!(
                                            "Playback ready generation={} elapsed_ms={elapsed_ms} paused={paused}",
                                            id.generation
                                        );
                                    } else {
                                        info!("Playback ready elapsed_ms={elapsed_ms} paused={paused}");
                                    }
                                }
                                let payload = identity.clone().map(|identity| {
                                    FileLoadedPayload::new(identity, hls, receiver_live.as_deref())
                                });
                                emit_event(&app_handle, "file_loaded", payload);
                            }
                            emit_event(&app_handle, "mpv-playback-restart", identity);
                        },
                    );
                    emit_progress(
                        &app_handle,
                        last_time_pos,
                        last_duration,
                        last_buffered_pos,
                        file_is_playing,
                        last_video_bitrate,
                        last_is_buffering,
                        last_download_speed_bps,
                    );
                    publish_playback_snapshot(
                        &app_handle,
                        last_time_pos,
                        last_duration,
                        last_buffered_pos,
                        file_is_playing,
                        last_is_buffering,
                        true,
                        None,
                    );
                    wake_lock_manager.update(file_is_playing);
                }
                mpv_event_id::MPV_EVENT_SEEK => {
                    if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                        diagnostic_seek = true;
                        seek_deadline = Some(event_at + crate::diagnostics::SEEK_TIMEOUT);
                        diagnostics.seek(*generation, last_time_pos, &last_seekable_ranges, hr_seek.as_deref(), event_at);
                        sample(*generation, "seek_start", last_time_pos, &playback_entries, playback_speed);
                    }
                    playback_entries.seek();
                    youtube_buffer = YoutubeBufferLog::default();
                    // Pair this restart with the request visible at SEEK. An
                    // unrelated or delayed restart must not clear a newer seek.
                    youtube_seek = loaded_playback.as_ref().and_then(|(generation, _)| {
                        let controls = app_handle.state::<AppState>().playback_state.youtube_controls(*generation)?;
                        Some((*generation, controls.seek_target?))
                    });
                    last_download_speed_bps = 0.0;
                    seek_speed_refresh_active = true;
                    next_seek_speed_refresh_at =
                        Some(Instant::now() + SEEK_DOWNLOAD_SPEED_REFRESH_INTERVAL);
                    update_snapshot(&app_handle, |snapshot| {
                        snapshot.download_speed_bps = 0.0;
                    });
                    // demuxer-cache-time can briefly reflect the pre-seek segment.
                    // Reset it so buffered progress won't jump to a wrong position.
                    seek_from_time_pos = sanitize_non_negative_f64(last_time_pos);
                    seek_from_buffered_pos =
                        sanitize_non_negative_f64(last_buffered_pos).max(seek_from_time_pos);
                    last_demuxer_cache_time = 0.0;
                    ignore_next_cache_update_after_seek = true;
                    freeze_buffered_pos_until_cache_refresh = true;
                    pending_seek_cache_range_check = true;
                }
                mpv_event_id::MPV_EVENT_SHUTDOWN => {
                    crate::media_gateway::stop_playback_sources();
                    if let Err(error) = crate::flush_pending_play_history_entry(&app_handle) {
                        warn!("Failed to save play history on shutdown: {error}");
                    }
                    wake_lock_manager.update(false);
                    break;
                }
                mpv_event_id::MPV_EVENT_PROPERTY_CHANGE => {
                    let prop_event = (*event).data as *mut MpvEventProperty;

                    if !prop_event.is_null() {
                        let value_ptr = (*prop_event).data;
                        let mut should_emit_progress = true;
                        let mut snapshot_title = None;

                        match (*event).reply_usrdata {
                            #[cfg(target_os = "android")]
                            VIDEO_PARAMS_ID => {
                                should_emit_progress = false;
                                let layout = if (*prop_event).format == mpv_format::MPV_FORMAT_NODE
                                    && !value_ptr.is_null()
                                {
                                    android_video_layout(&parse_node(value_ptr.cast()))
                                } else {
                                    (0, 0, 0)
                                };
                                crate::android_surface::set_video_layout(layout);
                            }
                            TIME_POS_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_DOUBLE
                                    && !value_ptr.is_null()
                                {
                                    let position = *(value_ptr as *mut f64);
                                    if denied_at_end.is_some() || !stream_recovery.accept_position(position, last_duration) { continue; }
                                    last_time_pos = position;
                                    has_observed_time_pos = last_time_pos.is_finite() && last_time_pos >= 0.0;
                                    if freeze_buffered_pos_until_cache_refresh {
                                        let safe_time_pos =
                                            sanitize_non_negative_f64(last_time_pos);
                                        if pending_seek_cache_range_check {
                                            let has_seekable_ranges =
                                                !last_seekable_ranges.is_empty();
                                            let seek_inside_old_buffer_range =
                                                if has_seekable_ranges {
                                                    is_time_in_ranges(
                                                        safe_time_pos,
                                                        &last_seekable_ranges,
                                                    )
                                                } else {
                                                    safe_time_pos >= seek_from_time_pos
                                                        && safe_time_pos <= seek_from_buffered_pos
                                                };
                                            if seek_inside_old_buffer_range {
                                                // Keep buffered marker stable if seek stays inside
                                                // the already buffered segment.
                                                last_buffered_pos =
                                                    last_buffered_pos.max(safe_time_pos);
                                            } else {
                                                // Seek moved outside previous buffered segment.
                                                // Show 0-ahead cache immediately.
                                                last_buffered_pos = safe_time_pos;
                                            }
                                            #[cfg(debug_assertions)]
                                            trace!(
                                                "cache-seek-range-check: seek_time={:.3}, old_range=[{:.3},{:.3}], has_seekable_ranges={}, in_old_range={}",
                                                safe_time_pos,
                                                seek_from_time_pos,
                                                seek_from_buffered_pos,
                                                has_seekable_ranges,
                                                seek_inside_old_buffer_range
                                            );
                                            pending_seek_cache_range_check = false;
                                        } else {
                                            // Keep buffered marker stable right after seek to avoid
                                            // visual jump-then-bounce while cache metric settles.
                                            last_buffered_pos =
                                                last_buffered_pos.max(safe_time_pos);
                                        }
                                    } else {
                                        last_buffered_pos = compute_buffered_pos(
                                            last_time_pos,
                                            last_duration,
                                            last_demuxer_cache_time,
                                        );
                                    }
                                }
                            }
                            DURATION_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_DOUBLE
                                    && !value_ptr.is_null()
                                {
                                    last_duration = *(value_ptr as *mut f64);
                                    if !freeze_buffered_pos_until_cache_refresh {
                                        last_buffered_pos = compute_buffered_pos(
                                            last_time_pos,
                                            last_duration,
                                            last_demuxer_cache_time,
                                        );
                                    }
                                }
                            }
                            PAUSE_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_FLAG
                                    && !value_ptr.is_null()
                                {
                                    let is_paused_int = *(value_ptr as *mut c_int);
                                    let was_paused = last_is_paused;
                                    last_is_paused = is_paused_int != 0;
                                    if last_is_paused != was_paused {
                                        if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                                            diagnostics.pause(*generation, last_is_paused, last_time_pos);
                                        }
                                    }
                                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                                    {
                                        emit_pip_state_on_pause_change(
                                            &app_handle,
                                            last_is_paused,
                                            width,
                                            height,
                                            &mut last_pip_paused,
                                        );
                                    }
                                    if last_is_paused && !was_paused {
                                        if let Err(error) =
                                            crate::flush_pending_play_history_entry(&app_handle)
                                        {
                                            warn!("Failed to save play history on pause: {error}");
                                        }
                                    }
                                    wake_lock_manager.update(
                                        is_current_file_loaded
                                            && !last_is_paused
                                            && !eof_reached.load(Ordering::Relaxed),
                                    );
                                }
                            }
                            VIDEO_BITRATE_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_DOUBLE
                                    && !value_ptr.is_null()
                                {
                                    let bitrate = *(value_ptr as *mut f64);
                                    last_video_bitrate = if bitrate.is_finite() && bitrate > 0.0 {
                                        bitrate
                                    } else {
                                        0.0
                                    };
                                }
                            }
                            MEDIA_TITLE_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_NONE {
                                    if last_media_title.is_some() {
                                        last_media_title = None;
                                        emit_event(&app_handle, "mpv-media-title", "");
                                        snapshot_title = Some(None);
                                    }
                                } else {
                                    let title_ptr = mpv_get_property_string(
                                        event_client,
                                        media_title_name.as_ptr(),
                                    );
                                    if title_ptr.is_null() {
                                        #[cfg(debug_assertions)]
                                        debug!("Media title unavailable");
                                    } else {
                                        let c_str = CStr::from_ptr(title_ptr);
                                        let title = c_str.to_string_lossy().into_owned();
                                        if last_media_title.as_deref() != Some(title.as_str()) {
                                            last_media_title = Some(title.clone());

                                            if is_current_file_loaded
                                                && series_matcher.on_media_title_change(&title)
                                            {
                                                apply_carried_track_ids(
                                                    &app_handle,
                                                    event_client,
                                                    &loaded_playback,
                                                    carried_sid,
                                                    carried_aid,
                                                );
                                            }

                                            emit_event(
                                                &app_handle,
                                                "mpv-media-title",
                                                title.clone(),
                                            );
                                            snapshot_title = Some(Some(title));
                                        }
                                        mpv_free(title_ptr as *mut c_void);
                                    }
                                }
                            }
                            HWDEC_CURRENT_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_NONE {
                                    if last_hwdec_current.is_some() {
                                        last_hwdec_current = None;
                                        emit_event(&app_handle, "mpv-hwdec-current", "");
                                    }
                                } else {
                                    let hwdec_ptr = mpv_get_property_string(
                                        event_client,
                                        hwdec_current_name.as_ptr(),
                                    );
                                    if hwdec_ptr.is_null() {
                                        #[cfg(debug_assertions)]
                                        debug!("Hardware decoder unavailable");
                                    } else {
                                        let c_str = CStr::from_ptr(hwdec_ptr);
                                        let hwdec = c_str.to_string_lossy().trim().to_string();
                                        if last_hwdec_current.as_deref() != Some(hwdec.as_str()) {
                                            last_hwdec_current = Some(hwdec.clone());
                                            if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                                                diagnostics.decoder(*generation, &hwdec);
                                            }
                                            emit_event(
                                                &app_handle,
                                                "mpv-hwdec-current",
                                                hwdec.clone(),
                                            );
                                        }
                                        mpv_free(hwdec_ptr as *mut c_void);
                                    }
                                }
                            }
                            EOF_REACHED_ID => {
                                // Do not arm seek-to-zero on Play, release the gateway
                                // tracks or advance the playlist for a denied seek.
                                if (*prop_event).format == mpv_format::MPV_FORMAT_FLAG
                                    && !value_ptr.is_null()
                                {
                                    let mut eof_reached_value = *(value_ptr as *mut c_int) != 0;
                                    if stream_recovery.blocks_eof() {
                                        if eof_reached_value && stream_recovery.waiting() {
                                            defer_denied_eof(&app_handle, loaded_playback.as_ref());
                                        }
                                        continue;
                                    }
                                    if is_current_file_loaded {
                                        eof_reached_value = playback_entries.observe_eof(
                                            eof_reached_value, || read_eof_reached(event_client),
                                        );
                                    }
                                    if eof_reached_value {
                                        file_timing.reached_eof();
                                        eof_reached.store(true, Ordering::SeqCst);
                                        is_playing.store(false, Ordering::Relaxed);
                                        last_is_buffering = false;
                                        last_download_speed_bps = 0.0;
                                        // Receiver loads use keep-open=no. Only END_FILE has
                                        // the actual stop/error reason and playlist entry ID.
                                        if !end_file_emitted_for_current_item && receiver_live.is_none() {
                                            #[cfg(debug_assertions)]
                                            debug!("Synthesizing end event from eof-reached");
                                            if let Some((generation, _)) = &loaded_playback {
                                                sample(*generation, "end", last_time_pos, &playback_entries, playback_speed);
                                                // Preserve the observed position before the UI snaps to full duration.
                                                diagnostics.media_end(*generation, crate::diagnostics::MediaEnd {
                                                    position: last_time_pos, synthetic: true, ..Default::default()
                                                });
                                            }
                                            emit_end_file_and_progress(
                                                &app_handle,
                                                0,
                                                loaded_playback.as_ref(),
                                                &mut last_time_pos,
                                                last_duration,
                                                &mut last_buffered_pos,
                                                &mut last_video_bitrate,
                                            );
                                            end_file_emitted_for_current_item = true;
                                            should_emit_progress = false;
                                        }
                                        wake_lock_manager.update(false);
                                    } else {
                                        eof_reached.store(false, Ordering::SeqCst);
                                        end_file_emitted_for_current_item = false;
                                    }
                                }
                            }
                            DEMUXER_CACHE_TIME_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_DOUBLE
                                    && !value_ptr.is_null()
                                {
                                    let cache_time = *(value_ptr as *mut f64);
                                    let normalized_cache_time = if cache_time.is_finite() {
                                        cache_time.max(0.0)
                                    } else {
                                        0.0
                                    };

                                    if ignore_next_cache_update_after_seek {
                                        ignore_next_cache_update_after_seek = false;
                                        #[cfg(debug_assertions)]
                                        trace!(
                                            "cache-skip-after-seek: time_pos={:.3}, cache_metric={:.3}",
                                            last_time_pos,
                                            normalized_cache_time
                                        );
                                    } else {
                                        last_demuxer_cache_time = normalized_cache_time;
                                        last_buffered_pos = compute_buffered_pos(
                                            last_time_pos,
                                            last_duration,
                                            last_demuxer_cache_time,
                                        );
                                        freeze_buffered_pos_until_cache_refresh = false;
                                        pending_seek_cache_range_check = false;
                                        #[cfg(debug_assertions)]
                                        let mode = if is_cache_metric_absolute(
                                            last_time_pos,
                                            last_demuxer_cache_time,
                                        ) {
                                            "absolute"
                                        } else {
                                            "ahead"
                                        };
                                        #[cfg(debug_assertions)]
                                        trace!(
                                            "cache-update: mode={}, time_pos={:.3}, cache_metric={:.3}, buffered_pos={:.3}",
                                            mode,
                                            last_time_pos,
                                            last_demuxer_cache_time,
                                            last_buffered_pos
                                        );
                                    }
                                }
                            }
                            DEMUXER_CACHE_STATE_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_NODE
                                    && !value_ptr.is_null()
                                {
                                    let node = value_ptr as *mut mpv_node;
                                    let json_cache_state = parse_node(node);
                                    if matches!(stream_recovery, StreamRecovery::Watching(_)) {
                                        youtube_buffer.update(&json_cache_state);
                                    }
                                    last_seekable_ranges = parse_seekable_ranges(&json_cache_state);
                                    last_download_speed_bps =
                                        crate::media_gateway::download_speed_bps();
                                    #[cfg(debug_assertions)]
                                    trace!(
                                        "cache-state-ranges-updated: count={}",
                                        last_seekable_ranges.len()
                                    );
                                }
                            }
                            PAUSED_FOR_CACHE_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_FLAG
                                    && !value_ptr.is_null()
                                {
                                    let buffering = *(value_ptr as *mut c_int) != 0;
                                    if buffering != last_is_buffering {
                                        sample_schedule.schedule(event_at, buffering);
                                        if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                                            diagnostics.buffering(*generation, buffering, last_time_pos, last_buffered_pos, last_download_speed_bps);
                                            let trigger = if buffering { "buffering_start" } else { "buffering_end" };
                                            sample(*generation, trigger, last_time_pos, &playback_entries, playback_speed);
                                        }
                                    }
                                    last_is_buffering = buffering;
                                }
                            }
                            VOLUME_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_DOUBLE && !value_ptr.is_null() {
                                    let volume = *(value_ptr as *mut f64);
                                    update_snapshot(&app_handle, |snapshot| snapshot.volume = volume.clamp(0.0, 130.0));
                                }
                            }
                            MUTE_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_FLAG && !value_ptr.is_null() {
                                    update_snapshot(&app_handle, |snapshot| snapshot.muted = *(value_ptr as *mut c_int) != 0);
                                }
                            }
                            PLAYLIST_POSITION_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_INT64 && !value_ptr.is_null() {
                                    update_snapshot(&app_handle, |snapshot| snapshot.playlist_position = *(value_ptr as *mut i64));
                                }
                            }
                            PLAYLIST_COUNT_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_INT64 && !value_ptr.is_null() {
                                    update_snapshot(&app_handle, |snapshot| snapshot.playlist_count = *(value_ptr as *mut i64));
                                }
                            }
                            HR_SEEK_ID => {
                                should_emit_progress = false;
                                hr_seek = if (*prop_event).format == mpv_format::MPV_FORMAT_STRING && !value_ptr.is_null() {
                                    let ptr = *value_ptr.cast::<*const std::os::raw::c_char>();
                                    if ptr.is_null() { None } else { CStr::from_ptr(ptr).to_str().ok().map(str::to_owned) }
                                } else { None };
                            }
                            SPEED_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_DOUBLE && !value_ptr.is_null() {
                                    let speed = *(value_ptr as *mut f64);
                                    if speed.is_finite() && speed > 0.0 {
                                        let changed = playback_speed.replace(speed) != Some(speed);
                                        if changed && is_current_file_loaded && !notify_start && !end_file_emitted_for_current_item {
                                            if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                                                sample(*generation, "speed_changed", last_time_pos, &playback_entries, playback_speed);
                                            }
                                        }
                                        update_snapshot(&app_handle, |snapshot| snapshot.speed = speed);
                                        let state = app_handle.state::<AppState>();
                                        let status = state.audio_output.update_speed(speed);
                                        crate::audio_output::emit_status(&app_handle, status);
                                    }
                                }
                            }
                            VIDEO_TRANSFER_ID => {
                                if !is_current_file_loaded {
                                    continue;
                                }
                                if (*prop_event).format == mpv_format::MPV_FORMAT_NONE {
                                    update_hdr_content_state(
                                        &app_handle,
                                        &mut hdr_output,
                                        false,
                                    );
                                } else {
                                    let transfer_ptr = mpv_get_property_string(
                                        event_client,
                                        video_transfer_name.as_ptr(),
                                    );
                                    if !transfer_ptr.is_null() {
                                        let transfer = CStr::from_ptr(transfer_ptr)
                                            .to_string_lossy()
                                            .into_owned();
                                        update_hdr_content_state(
                                            &app_handle,
                                            &mut hdr_output,
                                            is_hdr_transfer(&transfer),
                                        );
                                        mpv_free(transfer_ptr as *mut c_void);
                                    }
                                }
                            }
                            AUDIO_DEVICE_LIST_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_NODE
                                    && !value_ptr.is_null()
                                {
                                    let devices_json = parse_node(value_ptr as *mut mpv_node);
                                    let state = app_handle.state::<AppState>();
                                    let (changed, devices) =
                                        state.audio_output.update_devices(&devices_json);
                                    if changed {
                                        pending_audio_reload_at =
                                            Some(Instant::now() + Duration::from_millis(500));
                                        crate::audio_output::emit_devices(&app_handle, devices);
                                        crate::audio_output::emit_status(
                                            &app_handle,
                                            state.audio_output.status(),
                                        );
                                    }
                                }
                            }
                            CURRENT_AO_ID => {
                                current_audio_ao =
                                    if (*prop_event).format == mpv_format::MPV_FORMAT_NONE {
                                        None
                                    } else {
                                        read_string_property(event_client, "current-ao")
                                    };
                                let state = app_handle.state::<AppState>();
                                let status = state
                                    .audio_output
                                    .update_current_ao(current_audio_ao.clone());
                                crate::audio_output::emit_status(&app_handle, status);
                            }
                            AUDIO_OUT_PARAMS_ID => {
                                let state = app_handle.state::<AppState>();
                                let status = if (*prop_event).format == mpv_format::MPV_FORMAT_NODE
                                    && !value_ptr.is_null()
                                {
                                    let params = parse_node(value_ptr as *mut mpv_node);
                                    state.audio_output.update_output_params(&params)
                                } else {
                                    state.audio_output.clear_output()
                                };
                                crate::audio_output::emit_status(&app_handle, status);
                            }
                            AUDIO_CODEC_NAME_ID => {
                                let codec = if (*prop_event).format == mpv_format::MPV_FORMAT_NONE {
                                    None
                                } else {
                                    read_string_property(event_client, "audio-codec-name")
                                };
                                let state = app_handle.state::<AppState>();
                                let status = state.audio_output.update_input_codec(codec);
                                crate::audio_output::emit_status(&app_handle, status);
                            }
                            AUDIO_DECODER_ID => {
                                let decoder = if (*prop_event).format == mpv_format::MPV_FORMAT_NONE
                                {
                                    None
                                } else {
                                    read_string_property(event_client, "audio-decoder")
                                };
                                let state = app_handle.state::<AppState>();
                                let status = state.audio_output.update_decoder(decoder);
                                crate::audio_output::emit_status(&app_handle, status);
                            }
                            WIDTH_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_INT64
                                    && !value_ptr.is_null()
                                {
                                    width = *(value_ptr as *mut i64);
                                }
                                emit_resize_if_changed(
                                    &app_handle,
                                    width,
                                    height,
                                    &mut last_emit_width,
                                    &mut last_emit_height,
                                );
                                #[cfg(any(target_os = "macos", target_os = "windows"))]
                                {
                                    emit_pip_state_on_video_size_change(
                                        &app_handle,
                                        last_is_paused,
                                        width,
                                        height,
                                        &mut last_pip_aspect_width,
                                        &mut last_pip_aspect_height,
                                        &mut last_pip_paused,
                                    );
                                }
                            }
                            HEIGHT_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_INT64
                                    && !value_ptr.is_null()
                                {
                                    height = *(value_ptr as *mut i64);
                                }

                                emit_resize_if_changed(
                                    &app_handle,
                                    width,
                                    height,
                                    &mut last_emit_width,
                                    &mut last_emit_height,
                                );
                                #[cfg(any(target_os = "macos", target_os = "windows"))]
                                {
                                    emit_pip_state_on_video_size_change(
                                        &app_handle,
                                        last_is_paused,
                                        width,
                                        height,
                                        &mut last_pip_aspect_width,
                                        &mut last_pip_aspect_height,
                                        &mut last_pip_paused,
                                    );
                                }
                            }
                            TRACK_ID => {
                                if (*prop_event).format == mpv_format::MPV_FORMAT_NODE
                                    && !value_ptr.is_null()
                                {
                                    let node = value_ptr as *mut mpv_node;
                                    let json_track_list = parse_node(node);
                                    let mut tracks = Vec::new();
                                    if let Some(list) = json_track_list.as_array() {
                                        for item in list {
                                            let as_string = |key: &str| {
                                                item.get(key)
                                                    .and_then(|value| value.as_str())
                                                    .map(ToString::to_string)
                                            };
                                            let as_i64 = |key: &str| {
                                                item.get(key).and_then(|value| value.as_i64())
                                            };
                                            let as_f64 = |key: &str| {
                                                item.get(key).and_then(|value| value.as_f64())
                                            };
                                            let as_bool = |key: &str| {
                                                item.get(key).and_then(|value| value.as_bool())
                                            };
                                            tracks.push(MediaTrack {
                                                id: item["id"].as_i64().unwrap_or(0),
                                                track_type: item["type"]
                                                    .as_str()
                                                    .unwrap_or("")
                                                    .to_string(),
                                                title: item["title"]
                                                    .as_str()
                                                    .or(item["lang"].as_str())
                                                    .unwrap_or("Unknown")
                                                    .to_string(),
                                                lang: item["lang"]
                                                    .as_str()
                                                    .unwrap_or("")
                                                    .to_string(),
                                                selected: item["selected"]
                                                    .as_bool()
                                                    .unwrap_or(false),
                                                codec: as_string("codec"),
                                                codec_desc: as_string("codec-desc"),
                                                decoder_desc: as_string("decoder-desc"),
                                                demux_w: as_i64("demux-w"),
                                                demux_h: as_i64("demux-h"),
                                                demux_fps: as_f64("demux-fps"),
                                                demux_bitrate: as_i64("demux-bitrate"),
                                                demux_samplerate: as_i64("demux-samplerate"),
                                                demux_channels: as_string("demux-channels"),
                                                demux_channel_count: as_i64("demux-channel-count"),
                                                fps: as_f64("fps"),
                                                w: as_i64("w"),
                                                h: as_i64("h"),
                                                is_default: as_bool("default"),
                                                forced: as_bool("forced"),
                                                external: as_bool("external"),
                                                external_filename: as_string("external-filename"),
                                            });
                                        }
                                        // Track selected sid/aid for carry-over even when the
                                        // list is empty, so replacement media cannot retain a
                                        // stale selection.
                                        last_selected_sid = tracks.iter()
                                            .find(|t| t.track_type == "sub" && t.selected)
                                            .map(|t| t.id)
                                            .unwrap_or(0);
                                        last_selected_aid = tracks.iter()
                                            .find(|t| t.track_type == "audio" && t.selected)
                                            .map(|t| t.id)
                                            .unwrap_or(0);
                                        trace!(
                                            "Tracks updated count={} aid={last_selected_aid} sid={last_selected_sid}",
                                            tracks.len()
                                        );
                                        let snapshot_tracks: Vec<_> = tracks
                                            .iter()
                                            .map(crate::protocol::MediaTrackDto::from)
                                            .collect();
                                        if is_current_file_loaded {
                                            if let Some((generation, _)) = loaded_playback.as_ref() {
                                                restore_track_preferences(&app_handle, event_client, *generation, &snapshot_tracks);
                                            }
                                        }
                                        update_snapshot(&app_handle, |snapshot| {
                                            snapshot.tracks = snapshot_tracks;
                                        });
                                        if let Some(selected_audio) = list.iter().find(|item| {
                                            item.get("type").and_then(|value| value.as_str())
                                                == Some("audio")
                                                && item
                                                    .get("selected")
                                                    .and_then(|value| value.as_bool())
                                                    .unwrap_or(false)
                                        }) {
                                            let string_value = |key: &str| {
                                                selected_audio
                                                    .get(key)
                                                    .and_then(|value| value.as_str())
                                                    .map(ToString::to_string)
                                            };
                                            let codec = string_value("codec");
                                            let state = app_handle.state::<AppState>();
                                            state.audio_output.update_selected_track(
                                                codec.clone(),
                                                string_value("codec-profile")
                                                    .or_else(|| string_value("codec-desc")),
                                                string_value("demux-channels"),
                                            );

                                            let settings = state.audio_output.settings();
                                            let use_passthrough =
                                                codec.as_deref().is_some_and(|codec| {
                                                    crate::audio_output::codec_is_enabled(
                                                        &settings, codec,
                                                    )
                                                });
                                            let options =
                                                crate::audio_output::build_mpv_options(&settings);
                                            let device = options.audio_device.as_str();
                                            let audio_spdif = if use_passthrough {
                                                options.audio_spdif
                                            } else {
                                                String::new()
                                            };
                                            let signature = audio_route_signature(
                                                &audio_spdif,
                                                device,
                                                options.audio_exclusive && use_passthrough,
                                            );
                                            if last_audio_route_signature.as_ref()
                                                != Some(&signature)
                                            {
                                                apply_audio_route(
                                                    event_client,
                                                    &signature,
                                                    "track route",
                                                );
                                                last_audio_route_signature = Some(signature);
                                            }
                                            let status = state
                                                .audio_output
                                                .update_selected_device(device.to_string());
                                            crate::audio_output::emit_status(&app_handle, status);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }

                        if should_emit_progress {
                            if matches!((*event).reply_usrdata, TIME_POS_ID | DURATION_ID) {
                                if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                                    diagnostics.progress(*generation, last_time_pos, last_duration);
                                }
                            }
                            let file_is_playing = is_current_file_loaded
                                && !last_is_paused
                                && !eof_reached.load(Ordering::Relaxed);
                            is_playing.store(file_is_playing, Ordering::Relaxed);
                            emit_progress(
                                &app_handle,
                                last_time_pos,
                                last_duration,
                                last_buffered_pos,
                                file_is_playing,
                                last_video_bitrate,
                                last_is_buffering,
                                last_download_speed_bps,
                            );
                            publish_playback_snapshot(
                                &app_handle,
                                last_time_pos,
                                last_duration,
                                last_buffered_pos,
                                file_is_playing,
                                last_is_buffering,
                                true,
                                snapshot_title,
                            );
                        }
                    }
                }
                mpv_event_id::MPV_EVENT_END_FILE => {
                    if let Some(end) = (*event).data.cast::<MpvEventEndFile>().as_ref() {
                        if !playback_entries.matches_entry(end.playlist_entry_id) { continue; }
                    }
                    if !end_file_emitted_for_current_item {
                        if let Some((generation, _)) = loaded_playback.as_ref().or(redirected_playback.as_ref()) {
                            sample(*generation, "end", last_time_pos, &playback_entries, playback_speed);
                        }
                    }
                    let elapsed_ms = file_timing.end(event_at);
                    external_tracks.cancel_all(event_client);
                    is_current_file_loaded = false;
                    is_playing.store(false, Ordering::Relaxed);
                    set_render_target_visible(&app_handle, false);
                    last_is_buffering = false;
                    last_download_speed_bps = 0.0;
                    seek_speed_refresh_active = false;
                    next_seek_speed_refresh_at = None;
                    update_hdr_content_state(&app_handle, &mut hdr_output, false);
                    let (reason, playback_error, inserted) = if !(*event).data.is_null() {
                        let end_file = &*((*event).data as *const MpvEventEndFile);
                        let end = match end_file.reason {
                            2 | 3 => PlaybackEntryEnd::Stopped,
                            5 => PlaybackEntryEnd::Redirect(end_file.playlist_insert_num_entries),
                            _ => PlaybackEntryEnd::Finished,
                        };
                        playback_entries.end(end_file.playlist_entry_id, end);
                        (end_file.reason, end_file.error, end_file.playlist_insert_num_entries)
                    } else {
                        (-1, 0, 0)
                    };
                    let inbound = starting_playback.as_ref().or(loaded_playback.as_ref())
                        .filter(|(_, key)| crate::cast_receiver::is_receiver_key(key));
                    if let Some((generation, key)) = inbound {
                        crate::cast_receiver::ended(app_handle.clone(), *generation, key.clone(), reason, last_duration);
                    }
                    let failed_playback = failed_playback_for_end_file(
                        reason,
                        starting_playback.as_ref(),
                        loaded_playback.as_ref(),
                        redirected_playback.as_ref(),
                    );
                    // Some inputs send END_FILE instead of staying open at EOF.
                    // Retain the denied entry only until Play, Stop or replacement.
                    if stream_recovery.waiting() && matches!(reason, 0 | 4) {
                        defer_denied_eof(&app_handle, loaded_playback.as_ref());
                        denied_at_end = loaded_playback.clone();
                    }
                    let retrying_download = stream_recovery.recovering() || denied_at_end.is_some() || failed_playback.is_some_and(|identity| {
                        let state: tauri::State<'_, AppState> = app_handle.state();
                        let failure = if !notify_start && loaded_playback.as_ref() == Some(identity) {
                            PlaybackFailure::Ended {
                                position: has_observed_time_pos.then_some(last_time_pos), auto_play: !last_is_paused,
                            }
                        } else { PlaybackFailure::Open };
                        try_playback_fallback(&app_handle, &state, identity.0, &identity.1, failure)
                    });
                    if reason == 4 {
                        let generation = failed_playback.map(|(generation, _)| *generation);
                        warn!("{}", failure_line(generation, elapsed_ms, playback_error, retrying_download));
                    }
                    let mut mirror_only = false;
                    if let Some((generation, key)) = failed_playback.filter(|_| !retrying_download) {
                        let state: tauri::State<'_, AppState> = app_handle.state();
                        // Read before taking the coordinator's current-generation guard.
                        let resolution_error = state.playback_load_coordinator.resolution_error(*generation);
                        // A successful receiver LOAD owns playback. mpv may still
                        // fail to open the paused local copy asynchronously.
                        let mirror = state.playback_state.observe_cast_mirror(*generation, key, true);
                        mirror_only = matches!(mirror, CastMirror::Opening | CastMirror::Active | CastMirror::Failed);
                        if mirror != CastMirror::Inactive {
                            info!("Local cast mirror failed generation={generation} previous={mirror:?}");
                        }
                        if matches!(mirror, CastMirror::Inactive | CastMirror::Returning { .. }) {
                            let _ = state.playback_load_coordinator.execute_if_mpv_current(*generation, || {
                                let message = match mirror {
                                    CastMirror::Returning { interrupted } => cast_recovery_error(interrupted).to_owned(),
                                    _ => playback_error_message(playback_error, key, resolution_error.as_deref()),
                                };
                                crate::commands::playback::publish_source_load_state(
                                    &app_handle, &state, false, Some(key.clone()), Some(message),
                                );
                            });
                        }
                    }
                    if let Some((generation, _)) = starting_playback.as_ref()
                        .or(loaded_playback.as_ref()).or(redirected_playback.as_ref())
                    {
                        diagnostics.media_end(*generation, crate::diagnostics::MediaEnd {
                            reason, error: playback_error, error_name: super::logging::error_name(playback_error),
                            position: last_time_pos, synthetic: false, retrying: retrying_download, mirror: mirror_only, inserted,
                        });
                    }
                    eof_reached.store(reason == 0 && !retrying_download, Ordering::SeqCst);
                    if reason == 0 && end_file_emitted_for_current_item {
                        debug!("Skipped duplicate end event");
                    } else if !retrying_download && inbound.is_none() {
                        emit_end_file_and_progress(
                            &app_handle,
                            reason,
                            loaded_playback.as_ref(),
                            &mut last_time_pos,
                            last_duration,
                            &mut last_buffered_pos,
                            &mut last_video_bitrate,
                        );
                    }
                    if reason == 5 {
                        // A native playlist was recognized; its item failures are not extractor failures.
                        if let Some((generation, _)) = starting_playback.as_ref()
                            .or(loaded_playback.as_ref()).or(redirected_playback.as_ref())
                        {
                            app_handle.state::<AppState>().playback_load_coordinator.clear_resolution_error(*generation);
                        }
                        // Keep the original request only for errors from redirected playlist items.
                        // Giving those items loaded_playback would also change Core EOF navigation.
                        redirected_playback = starting_playback.clone()
                            .or_else(|| loaded_playback.clone())
                            .or(redirected_playback);
                    }
                    starting_playback = None;
                    loaded_playback = None;
                    if denied_at_end.is_none() { stream_recovery = StreamRecovery::Inactive; }
                    end_file_emitted_for_current_item = reason == 0 && !retrying_download;
                    is_rendering.store(false, Ordering::Relaxed);
                    wake_lock_manager.update(false);
                }
                mpv_event_id::MPV_EVENT_IDLE => {
                    file_timing = FileTiming::default();
                    playback_entries.idle();
                    external_tracks.cancel_all(event_client);
                    seek_speed_refresh_active = false;
                    next_seek_speed_refresh_at = None;
                    starting_playback = None;
                    loaded_playback = None;
                    if denied_at_end.is_none() { stream_recovery = StreamRecovery::Inactive; }
                    redirected_playback = None;
                    is_current_file_loaded = false;
                    if let Err(error) = crate::flush_pending_play_history_entry(&app_handle) {
                        warn!("Failed to save play history on idle: {error}");
                    }
                    is_playing.store(false, Ordering::Relaxed);
                    is_rendering.store(false, Ordering::Relaxed);
                    set_render_target_visible(&app_handle, false);
                    wake_lock_manager.update(false);
                    update_snapshot(&app_handle, |snapshot| {
                        snapshot.tracks.clear();
                    });
                    publish_playback_snapshot(
                        &app_handle,
                        0.0,
                        0.0,
                        0.0,
                        false,
                        false,
                        false,
                        Some(None),
                    );
                }
                _ => {}
            }
            if !stream_recovery.blocks_eof() && playback_entries.recheck_replay(Instant::now(), || read_eof_reached(event_client)) {
                // A seek past the same end must not synthesize a second EOF.
                eof_reached.store(true, Ordering::SeqCst);
                end_file_emitted_for_current_item = true;
                is_playing.store(false, Ordering::Relaxed);
                last_download_speed_bps = 0.0;
                wake_lock_manager.update(false);
            }
        }
    }

    unsafe {
        external_tracks.cancel_all(event_client);
        for request in app_handle.state::<AppState>().track_selection.take_external_requests() {
            request.finish(Ok(false));
        }
        mpv_destroy(event_client);
    }
    eof_reached.store(false, Ordering::SeqCst);
    debug!("Event loop stopped");
}

#[cfg(test)]
mod tests {
    use super::{audio_output_unavailable, clear_source_load_error_for_playback, failed_playback_for_end_file, is_hdr_transfer, notify_current_playback, playback_error_message};
    use crate::core::playback_loading::PlaybackLoadCoordinator;
    use crate::core::state::PlaybackSnapshot;

    #[test]
    fn android_layout_uses_display_pixels_before_applying_rotation() {
        let mut params = serde_json::json!({"w": 720, "h": 576, "dw": 1024, "dh": 576});
        assert_eq!(super::android_video_layout(&params), (1024, 576, 0));
        for (rotation, expected) in [(90, 90), (180, 180), (270, 270), (-90, 270), (45, 0)] {
            params["rotate"] = rotation.into();
            assert_eq!(super::android_video_layout(&params), (1024, 576, expected));
        }
        assert_eq!(super::android_video_layout(&serde_json::json!({"w": 640, "h": 360})), (0, 0, 0));
        assert_eq!(super::android_video_layout(&serde_json::json!({"dw": -1, "dh": 0})), (0, 0, 0));
    }

    #[test]
    fn cast_receiver_live_status_is_sampled_when_the_file_loads() {
        use super::{AtomicBool, FileLoadedPayload, Ordering, PlaybackEventIdentity};
        let live = AtomicBool::new(false);
        let identity = PlaybackEventIdentity { generation: 7, playback_key: "soia-receiver://item".into() };
        let payload = |flag| serde_json::to_value(FileLoadedPayload::new(identity.clone(), None, flag)).unwrap();
        assert!(payload(None).get("receiverLive").is_none());
        assert_eq!(payload(Some(&live))["receiverLive"], false);
        live.store(true, Ordering::Relaxed);
        assert_eq!(payload(Some(&live)), serde_json::json!({
            "generation": 7, "playbackKey": "soia-receiver://item", "receiverLive": true
        }));
    }

    #[test]
    fn hls_seek_requires_full_demuxer_support_and_preserves_live_status() {
        for live in [false, true] {
            for (seekable, partial, expected) in [
                (Some(true), Some(false), true),
                (Some(true), Some(true), false),
                (Some(false), Some(false), false),
                (None, Some(false), false),
                (Some(true), None, false),
            ] {
                let hls = super::HlsTimeline::new(live, seekable, partial);
                assert_eq!(hls.is_live, live);
                assert_eq!(hls.seekable, expected);
            }
        }
    }

    #[test]
    fn cancel_automatic_resume_only_for_unseekable_or_cache_only_sources() {
        assert!(!super::can_resume(Some(false), Some(false)));
        assert!(!super::can_resume(Some(true), Some(true)));
        assert!(super::can_resume(Some(true), Some(false)));
        assert!(super::can_resume(Some(true), None));
        assert!(super::can_resume(None, None));
    }

    #[test]
    fn restart_notifications_do_not_survive_stop_or_a_same_source_reload() {
        let coordinator = PlaybackLoadCoordinator::new();
        let old = (coordinator.begin_target("same.mp4".to_string()), "same.mp4".to_string());
        coordinator.cancel();
        notify_current_playback(&coordinator, Some(&old), |_| {
            panic!("a stopped file must not report loaded or restart");
        });
        let current = (coordinator.begin_target("same.mp4".to_string()), "same.mp4".to_string());
        notify_current_playback(&coordinator, Some(&old), |_| {
            panic!("an old completion must not clear a newer load of the same file");
        });
        let mut events = Vec::new();
        notify_current_playback(&coordinator, Some(&current), |identity| {
            events.push(serde_json::to_value(identity).unwrap());
        });
        assert_eq!(events, vec![serde_json::json!({
            "generation": current.0, "playbackKey": "same.mp4",
        })]);
    }

    #[test]
    fn cast_mirror_restart_survives_uncommitted_navigation_but_not_a_replacement() {
        let coordinator = PlaybackLoadCoordinator::new();
        let key = "part-4".to_string();
        let original = (coordinator.begin_target(key.clone()), key.clone());
        let revision = coordinator.cancellation_revision();
        let rejected = coordinator.begin_request_if_not_cancelled(
            revision, "unavailable".into(), None, true,
        ).unwrap();
        coordinator.update_target(rejected, key.clone());
        assert!(coordinator.execute_if_current(original.0, || ()).is_none());
        let mut notified = Vec::new();
        notify_current_playback(&coordinator, Some(&original), |id| notified.push(id.unwrap().generation));
        assert_eq!(notified, [original.0]);

        // Neither a second navigation nor a disconnect veto has replaced the file.
        let (next, _) = coordinator.begin_navigation_if_not_cancelled(revision, true).unwrap();
        assert!(coordinator.commit_if_current::<()>(next, None, || None).is_none());
        notify_current_playback(&coordinator, Some(&original), |id| notified.push(id.unwrap().generation));
        assert_eq!(notified, [original.0, original.0]);

        // Even a same-key LOAD owns a new callback identity once committed.
        let (replacement, _) = coordinator.begin_navigation_from_eof(next, &key, true).unwrap();
        coordinator.commit_if_current(replacement, None, || Some(Ok(()))).unwrap().unwrap();
        notify_current_playback(&coordinator, Some(&original), |_| panic!("stale mirror"));
        let active = (replacement, key);
        notify_current_playback(&coordinator, Some(&active), |id| notified.push(id.unwrap().generation));
        assert_eq!(notified.last(), Some(&replacement));
        coordinator.begin_navigation_if_not_cancelled(revision, true).unwrap();
        coordinator.cancel();
        notify_current_playback(&coordinator, Some(&active), |_| panic!("stopped mirror"));
    }

    #[test]
    fn redirected_and_legacy_restarts_keep_their_notification_identity() {
        let coordinator = PlaybackLoadCoordinator::new();
        let redirected = (coordinator.begin_target("playlist.m3u".to_string()), "playlist.m3u".to_string());
        let loaded: Option<(u64, String)> = None;
        let mut events = Vec::new();
        notify_current_playback(&coordinator, loaded.as_ref().or(Some(&redirected)), |identity| {
            events.push(serde_json::to_value(identity).unwrap());
        });
        assert_eq!(events[0], serde_json::json!({
            "generation": redirected.0, "playbackKey": "playlist.m3u",
        }));
        assert!(loaded.is_none(), "redirected items must not acquire Core EOF navigation");
        notify_current_playback(&coordinator, None, |identity| {
            events.push(serde_json::to_value(identity).unwrap());
        });
        assert_eq!(events[1], serde_json::Value::Null);
    }

    #[test]
    fn clears_the_source_error_when_a_redirected_playlist_recovers() {
        let coordinator = PlaybackLoadCoordinator::new();
        let redirected = (coordinator.begin(), "playlist.m3u".to_string());
        let loaded: Option<(u64, String)> = None;
        let mut snapshot = PlaybackSnapshot {
            source_loading_key: Some(redirected.1.clone()),
            source_load_error: Some("Failed to open media".to_string()),
            ..Default::default()
        };
        let (generation, key) = loaded.as_ref().or(Some(&redirected)).unwrap();
        coordinator.execute_if_current(*generation, || {
            clear_source_load_error_for_playback(&mut snapshot, key);
        });
        assert!(snapshot.source_load_error.is_none());
        assert!(snapshot.source_loading_key.is_none());
        assert!(loaded.is_none(), "redirected items must not acquire Core EOF navigation");
    }

    #[test]
    fn a_loaded_old_request_does_not_clear_a_newer_source_error() {
        let coordinator = PlaybackLoadCoordinator::new();
        let old_generation = coordinator.begin();
        coordinator.begin();
        let mut snapshot = PlaybackSnapshot {
            source_loading_key: Some("same.mp4".to_string()),
            source_load_error: Some("new request failed".to_string()),
            ..Default::default()
        };
        assert_eq!(coordinator.execute_if_current(old_generation, || {
            clear_source_load_error_for_playback(&mut snapshot, "same.mp4");
        }), None);
        assert_eq!(snapshot.source_load_error.as_deref(), Some("new request failed"));

        clear_source_load_error_for_playback(&mut snapshot, "other.mp4");
        assert_eq!(snapshot.source_load_error.as_deref(), Some("new request failed"));
        snapshot.source_loading = true;
        clear_source_load_error_for_playback(&mut snapshot, "same.mp4");
        assert_eq!(snapshot.source_load_error.as_deref(), Some("new request failed"));
    }

    #[test]
    fn reports_a_confirmed_missing_local_file_in_the_playback_error() {
        let missing = std::env::temp_dir().join(format!("soia-missing-{}.mp4", uuid::Uuid::now_v7()));
        assert_eq!(
            playback_error_message(-13, missing.to_str().unwrap(), None),
            "File not found. The file may have been moved or deleted.",
        );
        assert!(playback_error_message(-13, "https://example.invalid/missing.mp4", None)
            .starts_with("Failed to open media:"));
    }

    #[test]
    fn preserves_extractor_errors_over_generic_load_and_format_errors() {
        let source = "https://www.youtube.com/watch?v=example";
        let resolution_error = "YouTube requires sign-in verification. Configure Browser Cookies in Settings.";
        for error in [-13, -17] {
            assert_eq!(playback_error_message(error, source, Some(resolution_error)), resolution_error);
        }
        for error in [-14, -15] {
            let message = playback_error_message(error, source, Some(resolution_error));
            assert!(message.starts_with("Failed to open media:"));
            assert_ne!(message, resolution_error);
        }
    }

    #[test]
    fn associates_playback_errors_with_the_starting_or_loaded_request() {
        let starting = (2, "starting.mp4".to_string());
        let loaded = (1, "loaded.mp4".to_string());
        assert_eq!(failed_playback_for_end_file(4, Some(&starting), Some(&loaded), None), Some(&starting));
        assert_eq!(failed_playback_for_end_file(4, None, Some(&loaded), None), Some(&loaded));
        assert_eq!(failed_playback_for_end_file(4, None, None, None), None);
        for reason in [0, 2, 3, 5, -1] {
            assert_eq!(failed_playback_for_end_file(reason, Some(&starting), Some(&loaded), None), None);
        }
    }

    #[test]
    fn associates_redirected_playlist_errors_with_the_original_request() {
        let redirected = (1, "playlist.m3u".to_string());
        let loaded = (2, "loaded.mp4".to_string());
        let starting = (3, "starting.mp4".to_string());
        assert_eq!(failed_playback_for_end_file(4, None, None, Some(&redirected)), Some(&redirected));
        assert_eq!(failed_playback_for_end_file(4, None, Some(&loaded), Some(&redirected)), Some(&loaded));
        assert_eq!(failed_playback_for_end_file(4, Some(&starting), Some(&loaded), Some(&redirected)), Some(&starting));
        for reason in [0, 2, 3, 5, -1] {
            assert_eq!(failed_playback_for_end_file(reason, None, None, Some(&redirected)), None);
        }
    }

    #[test]
    fn ignores_errors_from_a_superseded_playback_request() {
        let coordinator = PlaybackLoadCoordinator::new();
        let starting = (coordinator.begin(), "same.mp4".to_string());
        let current_generation = coordinator.begin();
        let mut reported = false;
        let (generation, _) = failed_playback_for_end_file(4, Some(&starting), None, None).unwrap();
        assert_eq!(coordinator.execute_if_current(*generation, || reported = true), None);
        assert!(!reported);
        assert_eq!(coordinator.current(), current_generation);
    }

    #[test]
    fn identifies_canonical_hdr_transfer_functions() {
        assert!(is_hdr_transfer("pq"));
        assert!(is_hdr_transfer("HLG"));
        assert!(!is_hdr_transfer("bt.2100-pq"));
        assert!(!is_hdr_transfer("bt.2100-hlg"));
        assert!(!is_hdr_transfer("bt.1886"));
        assert!(!is_hdr_transfer("srgb"));
    }

    #[test]
    fn treats_missing_and_null_audio_outputs_as_unavailable() {
        assert!(audio_output_unavailable(None));
        assert!(audio_output_unavailable(Some("")));
        assert!(audio_output_unavailable(Some("null")));
        assert!(!audio_output_unavailable(Some("wasapi")));
    }
}
