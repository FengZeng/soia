use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

use crate::core::playback_loading::{DownloadedPlaybackFallback, PendingPlaybackLoad};
use crate::core::playback_service::{PlaybackOutputTarget, PlaybackService};
use crate::core::state::{PlaybackStatePublisher, PreviewSession, YoutubePlayback};
use crate::hls::ParsedPlaylistMetadata;
use crate::playback_source::bilibili;
use crate::playback_source::load::SourceLoadTarget;
use crate::protocol::{
    CastSnapshotDto, ContinuePlaylistSourceOperationDto, PlaylistSourceClientActionDto,
    PlaylistSourceContinuationResultDto, PreparePlaylistSourceOperationDto,
    PreparePlaylistSourceOperationResultDto,
};
use crate::ytdlp::storyboard::{PreviewLayout, PreviewTier, Storyboard};
use crate::ytdlp::YoutubePage;

use crate::{
    json_value_to_string, mpv_set_option_string_checked, with_mpv, AppState,
    OpenFileState,
};

fn with_mpv_state<R>(
    state: &AppState,
    f: impl FnOnce(&crate::mpv::MpvHandle) -> Result<R, String>,
) -> Result<R, String> {
    let mpv_guard = state.mpv_player.lock().map_err(|e| e.to_string())?;
    f(&mpv_guard)
}

#[tauri::command]
pub(crate) async fn execute_playback_command(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    envelope: crate::protocol::CommandEnvelopeDto,
) -> Result<crate::protocol::CommandResultDto, crate::protocol::CoreErrorDto> {
    let result = state.playback_service.execute(&app, &state, envelope).await;
    if result.is_ok() {
        emit_playback_snapshot(&app, &state.playback_state.current());
        crate::commands::casting::emit_cast_snapshot(
            &app,
            &state.casting_service.current_snapshot(),
        );
    }
    result
}

#[tauri::command]
pub(crate) fn get_playback_snapshot(
    state: tauri::State<'_, AppState>,
) -> crate::protocol::PlaybackSnapshotDto {
    state.playback_state.current()
}

#[tauri::command]
pub(crate) async fn get_seek_preview_layout(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    generation: u64,
) -> Result<PreviewLayout, &'static str> {
    let started = Instant::now();
    let layout = read_preview_layout(
        &state.playback_state, &state.playback_command_lock, generation,
        |bvid, part| async move { bilibili::fetch_preview(Some(&app), &bvid, part).await },
    ).await;
    log::debug!("Seek preview metadata generation={generation} available={} elapsed_ms={}",
        layout.is_some(), started.elapsed().as_millis());
    layout.ok_or("Preview unavailable")
}

async fn read_preview_layout<F: std::future::Future<Output = Option<Storyboard>>>(
    playback: &PlaybackStatePublisher,
    admission: &tokio::sync::Mutex<()>,
    generation: u64,
    fetch: impl FnOnce(String, u32) -> F,
) -> Option<PreviewLayout> {
    // The prepared event is sent just before mpv commit. Never hold playback
    // admission during metadata requests, and cancel them with the session.
    let (bvid, part, mut retired) = {
        let _guard = admission.lock().await;
        playback.pending_preview(generation)?
    };
    tokio::select! {
        biased;
        _ = retired.changed() => None,
        board = fetch(bvid, part) => playback.finish_preview(generation, board?),
    }
}

#[tauri::command]
pub(crate) async fn get_seek_preview_sheet(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    generation: u64,
    tier: PreviewTier,
    index: usize,
) -> Result<tauri::ipc::Response, &'static str> {
    let started = Instant::now();
    let bytes = read_preview_sheet(
        &state.playback_state, &state.playback_command_lock, generation, tier, index,
        |url| crate::media_gateway::fetch_preview_sheet(Some(&app), url),
    ).await;
    log::debug!("Seek preview generation={generation} tier={tier:?} sheet={index} bytes={} elapsed_ms={}",
        bytes.as_ref().map_or(0, Vec::len), started.elapsed().as_millis());
    bytes.map(tauri::ipc::Response::new).ok_or("Preview unavailable")
}

async fn read_preview_sheet<F: std::future::Future<Output = Option<Vec<u8>>>>(
    playback: &PlaybackStatePublisher,
    admission: &tokio::sync::Mutex<()>,
    generation: u64,
    tier: PreviewTier,
    index: usize,
    fetch: impl FnOnce(url::Url) -> F,
) -> Option<Vec<u8>> {
    // The prepared event can race the commit. Wait only for the lookup, never
    // for HTTP. EOF navigation can advance the request generation without
    // replacing the committed mpv entry (e.g. no next item).
    let (url, mut retired) = {
        let _guard = admission.lock().await;
        playback.preview_sheet(generation, tier, index)?
    };
    tokio::select! {
        biased;
        _ = retired.changed() => None,
        bytes = fetch(url) => bytes.filter(|_| matches!(retired.has_changed(), Ok(false))),
    }
}

#[tauri::command]
pub(crate) async fn load_external_playback_track(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    playback_key: String,
    kind: String,
    path: String,
    select: bool,
    title: String,
) -> Result<bool, String> {
    let kind = match kind.as_str() {
        "audio" => crate::store::track_preferences::TrackKind::Audio,
        "sub" => crate::store::track_preferences::TrackKind::Subtitle,
        _ => return Err("unsupported external track type".into()),
    };
    crate::core::track_selection::load_external_track(&app, &state, &playback_key, kind, &path, select, &title).await
}

pub(crate) fn emit_playback_snapshot(
    app: &tauri::AppHandle,
    snapshot: &crate::protocol::PlaybackSnapshotDto,
) {
    if let Err(error) = app.emit("playback-snapshot", snapshot) {
        log::warn!("failed to emit playback snapshot: {error}");
    }
}

#[tauri::command]
pub(crate) async fn mpv_run_command(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    args: Vec<serde_json::Value>,
) -> Result<(), String> {
    let args_owned: Vec<String> = args
        .iter()
        .cloned()
        .map(json_value_to_string)
        .collect::<Result<Vec<_>, _>>()?;
    let args_str: Vec<&str> = args_owned.iter().map(|s| s.as_str()).collect();
    crate::core::track_selection::run_legacy_command(&app, &state, &args_str).await
}

#[tauri::command]
pub(crate) fn mpv_set_option_string(
    state: tauri::State<'_, AppState>,
    name: String,
    value: serde_json::Value,
) -> Result<(), String> {
    let value_str = json_value_to_string(value)?;
    if name == "sid" {
        if let Some(key) = state.playback_state.current().playback_key {
            state.track_selection.cancel_restore(&key, crate::store::track_preferences::TrackKind::Subtitle);
        }
    }
    with_mpv(&state, |mpv_guard| {
        mpv_set_option_string_checked(mpv_guard, &name, &value_str)
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoadPlaybackSourcePayload {
    key_or_url: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(skip)]
    playback_playlist_id: Option<String>,
    #[serde(default)]
    preferred_title: Option<String>,
    #[serde(default = "default_auto_play")]
    auto_play: bool,
    #[serde(default)]
    resume_position: Option<f64>,
}

impl LoadPlaybackSourcePayload {
    pub(crate) fn new(key_or_url: String, preferred_title: Option<String>) -> Self {
        Self {
            key_or_url,
            request_id: None,
            playback_playlist_id: None,
            preferred_title,
            auto_play: true,
            resume_position: None,
        }
    }

    fn with_request_id(mut self, request_id: String) -> Self {
        self.request_id = Some(request_id);
        self
    }

    fn with_playlist_id(mut self, playlist_id: Option<String>) -> Self {
        self.playback_playlist_id = playlist_id;
        self
    }

    pub(crate) fn new_cast_navigation(
        key_or_url: String,
        preferred_title: Option<String>,
    ) -> Self {
        Self {
            key_or_url,
            request_id: None,
            playback_playlist_id: None,
            preferred_title,
            auto_play: false,
            // Cast navigation starts both outputs at the same deterministic position. The
            // receiver LOAD and paused local preparation must not independently resume history.
            resume_position: Some(0.0),
        }
    }
}

fn default_auto_play() -> bool { true }

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LoadPlaybackSourceResult {
    playback_key: Option<String>,
    title: Option<String>,
    is_live_playback: bool,
    superseded: bool,
}

impl LoadPlaybackSourceResult {
    pub(crate) fn is_superseded(&self) -> bool {
        self.superseded
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackLoadPreparedPayload {
    generation: u64,
    playback_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    seek_preview: Option<PreviewLayout>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    seek_preview_pending: bool,
    resume_position: f64,
    cast_accepted: bool,
    request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation_of: Option<u64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaybackLoadStartedPayload {
    generation: u64,
    playback_key: String,
    request_id: Option<String>,
    revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation_of: Option<u64>,
}

fn superseded_load_result() -> LoadPlaybackSourceResult {
    LoadPlaybackSourceResult {
        playback_key: None,
        title: None,
        is_live_playback: false,
        superseded: true,
    }
}

fn superseded_playlist_result() -> PlaylistSourceContinuationResultDto {
    PlaylistSourceContinuationResultDto {
        playlist_id: None,
        playback_key: None,
        title: None,
        is_live_playback: false,
        superseded: true,
    }
}

fn superseded_playlist_preparation() -> PreparePlaylistSourceOperationResultDto {
    PreparePlaylistSourceOperationResultDto::Completed {
        result: superseded_playlist_result(),
        playlist_entry_count: None,
    }
}

pub(crate) fn publish_source_load_state(
    app: &tauri::AppHandle,
    state: &AppState,
    loading: bool,
    loading_key: Option<String>,
    error: Option<String>,
) -> u64 {
    let snapshot = state.playback_state.update(|snapshot| {
        snapshot.set_youtube_refresh(None);
        snapshot.source_loading = loading;
        snapshot.source_loading_key = loading_key;
        snapshot.source_load_error = error;
    });
    emit_playback_snapshot(app, &snapshot);
    snapshot.revision
}

/// Caller holds the generation guard. The revision also identifies snapshots which arrived first.
pub(crate) fn publish_source_load_started(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    playback_key: &str,
    request_id: Option<&str>,
) {
    publish_source_load_attempt_started(app, state, generation, playback_key, request_id, None);
}

fn publish_source_load_attempt_started(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    playback_key: &str,
    request_id: Option<&str>,
    continuation_of: Option<u64>,
) {
    state.diagnostics.requested(generation, playback_key, request_id, continuation_of);
    let snapshot = state.playback_state.update(|snapshot| {
        snapshot.set_youtube_refresh(continuation_of);
        snapshot.source_loading = true;
        snapshot.source_loading_key = Some(playback_key.to_string());
        snapshot.source_load_error = None;
    });
    let revision = snapshot.revision;
    emit_playback_snapshot(app, &snapshot);
    let payload = PlaybackLoadStartedPayload {
        generation,
        playback_key: playback_key.to_string(),
        request_id: request_id.map(str::to_string),
        revision,
        continuation_of,
    };
    if let Err(error) = app.emit("playback-load-started", payload) {
        log::warn!("failed to emit started playback load: {error}");
    }
}

fn source_load_error_or_superseded(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    source_key: &str,
    error: String,
    publish_preparation: bool,
) -> Result<Option<PreparedSourceLoad>, String> {
    state
        .playback_load_coordinator
        .execute_if_current(generation, || {
            if publish_preparation {
                publish_source_load_state(
                    app,
                    state,
                    false,
                    Some(source_key.to_string()),
                    Some(error.clone()),
                );
            }
            Err(error)
        })
        .unwrap_or(Ok(None))
}

// Navigation and recovery already hold playback admission. They may stop
// mpv well before another video is ready to take over its preview session.
pub(super) fn stop_local_for_replacement(state: &AppState) -> Result<(), String> {
    with_mpv_state(state, |mpv| crate::mpv_command_checked(mpv, &["stop"]))?;
    state.playback_state.clear_seek_preview();
    Ok(())
}

// A rejected webpage never reaches loadfile, so it cannot replace the
// previous local item. A public Stop would also cancel the *new* retry target.
async fn fail_visible_preparation<T>(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    key: &str,
    error: String,
    superseded: T,
) -> Result<T, String> {
    let _admission = state.playback_command_lock.lock().await;
    state.playback_load_coordinator.execute_if_current(generation, || {
        state.diagnostics.finish(generation, "failed", "source_preparation_failed");
        let snapshot = apply_preparation_failure(
            &state.playback_state, PlaybackService::current_output_target(state), key, &error,
            || with_mpv_state(state, |mpv| crate::mpv_command_checked(mpv, &["stop"])),
        );
        emit_playback_snapshot(app, &snapshot);
        Err(error)
    }).unwrap_or(Ok(superseded))
}

fn apply_preparation_failure(
    playback: &crate::core::state::PlaybackStatePublisher,
    output: PlaybackOutputTarget,
    key: &str,
    error: &str,
    stop_local: impl FnOnce() -> Result<(), String>,
) -> crate::protocol::PlaybackSnapshotDto {
    let should_stop = output == PlaybackOutputTarget::LocalMpv
        && crate::playback_source::requires_extraction(key)
        && playback.current().playback_key.is_some();
    let stopped = should_stop && stop_local().inspect_err(|reason| {
        log::warn!("Failed to stop previous local playback: {reason}");
    }).is_ok();
    playback.update(|snapshot| {
        if stopped {
            snapshot.retire_local_media();
            snapshot.is_playing = false;
            snapshot.is_buffering = false;
            snapshot.download_speed_bps = 0.0;
        }
        snapshot.source_loading = false;
        snapshot.source_loading_key = Some(key.to_owned());
        snapshot.source_load_error = Some(error.to_owned());
    })
}

const SKIP_INTRO_SECONDS_SETTING_LABEL: &str = "SKIP_INTRO_SECONDS";

fn parse_skip_intro_seconds(value: Option<String>) -> f64 {
    value
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(0.0)
}

fn load_skip_intro_seconds(app: &tauri::AppHandle) -> f64 {
    match crate::store::ui_state_store::load_setting_value(
        app,
        SKIP_INTRO_SECONDS_SETTING_LABEL,
    ) {
        Ok(value) => parse_skip_intro_seconds(value),
        Err(error) => {
            log::warn!("failed to load skip-intro setting: {error}");
            0.0
        }
    }
}

#[tauri::command]
pub(crate) async fn load_playback_source(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    payload: LoadPlaybackSourcePayload,
) -> Result<LoadPlaybackSourceResult, String> {
    load_source(&app, &state, payload).await
}

/// Recognizes and prepares a playlist source without returning its entries to the client.
/// Core completes direct playback itself and only returns an action when a client confirmation is
/// required before persisting a prepared playlist.
#[tauri::command]
pub(crate) async fn prepare_playlist_source_operation(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    request: PreparePlaylistSourceOperationDto,
) -> Result<PreparePlaylistSourceOperationResultDto, String> {
    let client_id = request.client_id.trim();
    if client_id.is_empty() {
        return Err("playlist source clientId is required".to_string());
    }
    let sources = normalize_playlist_sources(request.sources, &state.direct_smb_sources)?;
    if sources.is_empty() {
        return Err("playlist source selection is empty".to_string());
    }

    let source_key = sources[0].clone();
    let Some(generation) = admit_source_load_request(&app, &state, &source_key, Some(client_id.to_string())).await else {
        return Ok(superseded_playlist_preparation());
    };
    let preferred_title = request.preferred_title.and_then(normalize_optional_title);
    let Some(prepared) = state.playback_load_coordinator.run_until_current(generation,
        prepare_playlist_source_operation_data(&app, &state, sources, preferred_title, generation),
    ).await else {
        return Ok(superseded_playlist_preparation());
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return fail_visible_preparation(
                &app, &state, generation, &source_key, error, superseded_playlist_preparation(),
            ).await;
        }
    };
    if state.playback_load_coordinator.current() != generation {
        return Ok(superseded_playlist_preparation());
    }
    let PreparedPlaylistSourceOperation::ClientActionRequired {
        prepared_playlist,
        playback_key,
        playback_title,
        source_label,
        is_live_playback,
        playlist_entry_count,
    } = prepared else {
        let PreparedPlaylistSourceOperation::DirectPlayback {
            playback_key,
            playback_title,
            is_live_playback,
            playlist_entry_count,
        } = prepared else { unreachable!() };
        let playback = load_source_for_generation(
            &app,
            &state,
            LoadPlaybackSourcePayload::new(playback_key, playback_title)
                .with_request_id(client_id.to_string()),
            generation,
        )
        .await?;
        return Ok(PreparePlaylistSourceOperationResultDto::Completed {
            result: PlaylistSourceContinuationResultDto {
                playlist_id: None,
                playback_key: playback.playback_key,
                title: playback.title,
                is_live_playback: is_live_playback.unwrap_or(playback.is_live_playback),
                superseded: playback.superseded,
            },
            playlist_entry_count,
        });
    };
    let item_count = u32::try_from(unique_prepared_entry_count(&prepared_playlist))
        .map_err(|_| "playlist source has too many entries".to_string())?;
    if item_count == 0 {
        return Err("playlist source contains no playable entries".to_string());
    }
    let suggested_name = prepared_playlist.name.clone();
    state.playback_load_coordinator.execute_if_current(generation, || {
    let operation_id = state.playlist_source_operations.begin(
        client_id.to_string(),
        generation,
        prepared_playlist,
        playback_key,
        playback_title,
    )?;
    publish_source_load_state(&app, &state, false, None, None);
    Ok(PreparePlaylistSourceOperationResultDto::ClientActionRequired {
        action: PlaylistSourceClientActionDto {
            operation_id,
            suggested_name,
            item_count,
            source_label: Some(source_label),
        },
        is_live_playback,
        playlist_entry_count,
    })
    }).unwrap_or_else(|| Ok(superseded_playlist_preparation()))
}

enum PreparedPlaylistSourceOperation {
    DirectPlayback {
        playback_key: String,
        playback_title: Option<String>,
        is_live_playback: Option<bool>,
        playlist_entry_count: Option<u32>,
    },
    ClientActionRequired {
        prepared_playlist: crate::core::playlist_service::PreparedPlaylist,
        playback_key: String,
        playback_title: Option<String>,
        source_label: String,
        is_live_playback: Option<bool>,
        playlist_entry_count: Option<u32>,
    },
}

/// Applies a client-local confirmation to a prepared operation. Import and playback are performed
/// by Core so a failed persistence transaction cannot leave an empty playlist behind.
#[tauri::command]
pub(crate) async fn continue_playlist_source_operation(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    request: ContinuePlaylistSourceOperationDto,
) -> Result<PlaylistSourceContinuationResultDto, String> {
    let client_id = request.client_id.trim();
    let operation_id = request.operation_id.trim();
    if client_id.is_empty() || operation_id.is_empty() {
        return Err("playlist source clientId and operationId are required".to_string());
    }
    let claim = state
        .playlist_source_operations
        .claim(client_id, operation_id)?;
    let crate::core::playlist_source_operations::PlaylistSourceOperationClaim::Execute {
        generation,
        mut prepared_playlist,
        playback_key,
        playback_title,
    } = claim else {
        let crate::core::playlist_source_operations::PlaylistSourceOperationClaim::Completed(outcome) = claim else { unreachable!() };
        return outcome;
    };
    if state.playback_load_coordinator.current() != generation {
        let result = superseded_playlist_result();
        state.playlist_source_operations.complete(client_id.to_string(), operation_id.to_string(), Ok(result.clone()))?;
        return Ok(result);
    }
    let _admission_lock = state.playback_command_lock.lock().await;
    if state.playback_load_coordinator.current() != generation {
        let result = superseded_playlist_result();
        state.playlist_source_operations.complete(client_id.to_string(), operation_id.to_string(), Ok(result.clone()))?;
        return Ok(result);
    }
    let playlist_id = state.playback_load_coordinator.execute_if_current(generation, || {
    let playlist_id = if request.create_playlist {
        if let Some(name) = request.playlist_name {
            let name = name.trim();
            if !name.is_empty() {
                prepared_playlist.name = name.to_string();
            }
        }
        let playlist = state
            .playlist_service
            .import_prepared_playlist_as_playback(&app, prepared_playlist);
        let playlist = match playlist {
            Ok(playlist) => playlist,
            Err(error) => {
                state.playlist_source_operations.release(client_id, operation_id)?;
                return Err(error);
            }
        };
        let snapshot = match state.playlist_service.publish_snapshot(&app) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                state.playlist_source_operations.complete(
                    client_id.to_string(), operation_id.to_string(), Err(error.clone()),
                )?;
                return Err(error);
            }
        };
        if let Err(error) = app.emit("playlist-snapshot", snapshot) {
            let error = error.to_string();
            state.playlist_source_operations.complete(
                client_id.to_string(), operation_id.to_string(), Err(error.clone()),
            )?;
            return Err(error);
        }
        Some(playlist.id)
    } else {
        None
    };
    Ok(playlist_id)
    });
    let playlist_id = match playlist_id {
        Some(result) => result?,
        None => {
            let result = superseded_playlist_result();
            state.playlist_source_operations.complete(client_id.to_string(), operation_id.to_string(), Ok(result.clone()))?;
            return Ok(result);
        }
    };
    drop(_admission_lock);
    let playback = load_source_for_generation(
        &app,
        &state,
        LoadPlaybackSourcePayload::new(playback_key, playback_title)
            .with_request_id(client_id.to_string())
            .with_playlist_id(playlist_id.clone()),
        generation,
    ).await;
    let playback = match playback {
        Ok(playback) => playback,
        Err(error) => {
            if playlist_id.is_some() {
                state.playlist_source_operations.complete(
                    client_id.to_string(), operation_id.to_string(), Err(error.clone()),
                )?;
            } else {
                state.playlist_source_operations.release(client_id, operation_id)?;
            }
            return Err(error);
        }
    };
    let result = PlaylistSourceContinuationResultDto {
        playlist_id,
        playback_key: playback.playback_key,
        title: playback.title,
        is_live_playback: playback.is_live_playback,
        superseded: playback.superseded,
    };
    state.playlist_source_operations.complete(
        client_id.to_string(),
        operation_id.to_string(),
        Ok(result.clone()),
    )?;
    Ok(result)
}

fn normalize_playlist_sources(
    sources: Vec<String>,
    direct_smb_sources: &crate::playback_source::direct_smb::DirectSmbSources,
) -> Result<Vec<String>, String> {
    let mut unique = std::collections::HashSet::new();
    let mut normalized = Vec::new();
    for source in &sources {
        let key = direct_smb_sources.protect_key(source.trim())?;
        if !key.is_empty() && unique.insert(key.to_string()) {
            normalized.push(key.into_owned());
        }
    }
    Ok(normalized)
}

fn unique_prepared_entry_count(prepared_playlist: &crate::core::playlist_service::PreparedPlaylist) -> usize {
    prepared_playlist
        .entries
        .iter()
        .map(|entry| entry.path.trim())
        .filter(|path| !path.is_empty())
        .collect::<std::collections::HashSet<_>>()
        .len()
}

async fn prepare_playlist_source_operation_data(
    app: &tauri::AppHandle,
    state: &AppState,
    sources: Vec<String>,
    preferred_title: Option<String>,
    generation: u64,
) -> Result<PreparedPlaylistSourceOperation, String> {
    if sources.len() > 1 {
        let fallback_name = next_default_playlist_name(state, app)?;
        let name = derive_playlist_name_from_paths(&sources, &fallback_name);
        let entries = sources
            .iter()
            .enumerate()
            .map(|(index, path)| crate::core::playlist_service::PreparedPlaylistEntry {
                path: path.clone(),
                title: None,
                artwork_ref: None,
                added_at: crate::store::media_db::now_millis() + index as i64,
            })
            .collect();
        return Ok(PreparedPlaylistSourceOperation::ClientActionRequired {
            prepared_playlist: crate::core::playlist_service::PreparedPlaylist { name, entries },
            playback_key: sources[0].clone(),
            playback_title: preferred_title,
            source_label: common_playlist_source_label(&sources),
            is_live_playback: None,
            playlist_entry_count: None,
        });
    }

    let source = &sources[0];
    if matches!(YoutubePage::parse(source), Some(YoutubePage::Playlist)) {
        let result = crate::ytdlp::resolve_playlist(app, source, Some(generation)).await;
        return youtube_playlist_operation(source, preferred_title, result);
    }

    if let Some(selection) = bilibili::resolve(app, source).await? {
        return Ok(match selection {
            bilibili::Selection::Video(key) => direct_playlist_source_playback(key, preferred_title, None, None),
            bilibili::Selection::Playlist { playlist, current } => {
                let entry = &playlist.entries[current];
                PreparedPlaylistSourceOperation::ClientActionRequired {
                    playback_key: entry.path.clone(),
                    playback_title: entry.title.clone().or(preferred_title),
                    source_label: source.split(['?', '#']).next().unwrap_or(source).to_string(),
                    prepared_playlist: playlist,
                    is_live_playback: Some(false),
                    playlist_entry_count: None,
                }
            }
        });
    }

    if !is_playlist_source(source) {
        return Ok(direct_playlist_source_playback(
            source.clone(),
            preferred_title,
            None,
            None,
        ));
    }
    let parse_app = app.clone();
    let parse_source = source.clone();
    let mut parsed = match tokio::task::spawn_blocking(move || {
        parse_playlist_source_inner(&parse_app, &parse_source)
    })
    .await
    {
        Ok(Ok(parsed)) => parsed,
        Ok(Err(error)) => {
            log::warn!("playlist source preparation fell back to original source: {error}");
            return Ok(direct_playlist_source_playback(
                source.clone(),
                preferred_title,
                None,
                None,
            ));
        }
        Err(error) => {
            log::warn!("playlist source preparation task failed; falling back to original source: {error}");
            return Ok(direct_playlist_source_playback(
                source.clone(),
                preferred_title,
                None,
                None,
            ));
        }
    };
    if parsed.metadata.has_hls_tags {
        return Ok(direct_playlist_source_playback(
            source.clone(),
            preferred_title,
            // Keep controls conservative until file_loaded supplies the selected rendition.
            Some(parsed.metadata.live_status().unwrap_or(true)),
            None,
        ));
    }
    for entry in &mut parsed.entries {
        if let std::borrow::Cow::Owned(key) = state.direct_smb_sources.protect_key(&entry.path)? {
            entry.path = key;
        }
    }
    let Some(first_entry) = parsed.entries.first() else {
        return Ok(direct_playlist_source_playback(
            source.clone(),
            preferred_title,
            None,
            None,
        ));
    };
    if parsed.entries.len() == 1 {
        return Ok(direct_playlist_source_playback(
            first_entry.path.clone(),
            first_entry.title.clone().or(preferred_title),
            Some(true),
            Some(1),
        ));
    }
    let fallback_name = next_default_playlist_name(state, app)?;
    let name = playlist_name_from_source(source).unwrap_or(fallback_name);
    let playback_key = first_entry.path.clone();
    let playback_title = first_entry.title.clone().or(preferred_title);
    let playlist_entry_count = u32::try_from(parsed.entries.len())
        .map_err(|_| "playlist source has too many entries".to_string())?;
    let entries = parsed
        .entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| crate::core::playlist_service::PreparedPlaylistEntry {
            path: entry.path,
            title: entry.title,
            artwork_ref: entry.icon,
            added_at: crate::store::media_db::now_millis() + index as i64,
        })
        .collect();
    Ok(PreparedPlaylistSourceOperation::ClientActionRequired {
        prepared_playlist: crate::core::playlist_service::PreparedPlaylist { name, entries },
        playback_key,
        playback_title,
        source_label: source.clone(),
        is_live_playback: Some(true),
        playlist_entry_count: Some(playlist_entry_count),
    })
}

fn youtube_playlist_operation(
    source: &str,
    preferred_title: Option<String>,
    result: Result<crate::ytdlp::ResolvedPlaylist, String>,
) -> Result<PreparedPlaylistSourceOperation, String> {
    let resolved = result.map_err(|error| crate::ytdlp::format_failure_message(&error))?;
    let first_entry = resolved.entries.first()
        .ok_or_else(|| "The YouTube playlist contains no playable entries.".to_string())?;
    let playback_key = first_entry.url.clone();
    let playback_title = first_entry.title.clone();
    let entries = resolved
        .entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| crate::core::playlist_service::PreparedPlaylistEntry {
            path: entry.url,
            title: entry.title,
            artwork_ref: None,
            added_at: crate::store::media_db::now_millis() + index as i64,
        })
        .collect();
    Ok(PreparedPlaylistSourceOperation::ClientActionRequired {
        prepared_playlist: crate::core::playlist_service::PreparedPlaylist {
            name: resolved.title.unwrap_or_else(|| "YouTube Playlist".to_string()),
            entries,
        },
        playback_key,
        playback_title: playback_title.or(preferred_title),
        source_label: source.to_string(),
        is_live_playback: None,
        playlist_entry_count: None,
    })
}

fn direct_playlist_source_playback(
    playback_key: String,
    playback_title: Option<String>,
    is_live_playback: Option<bool>,
    playlist_entry_count: Option<u32>,
) -> PreparedPlaylistSourceOperation {
    PreparedPlaylistSourceOperation::DirectPlayback {
        playback_key,
        playback_title,
        is_live_playback,
        playlist_entry_count,
    }
}

fn is_playlist_source(source: &str) -> bool {
    let trimmed = source.trim();
    let path = url::Url::parse(trimmed)
        .ok()
        .map(|url| url.path().to_string())
        .unwrap_or_else(|| trimmed.to_string());
    let path = path.to_ascii_lowercase();
    path.ends_with(".m3u") || path.ends_with(".m3u8")
}

fn playlist_name_from_source(source: &str) -> Option<String> {
    let path = url::Url::parse(source)
        .ok()
        .map(|url| url.path().to_string())
        .unwrap_or_else(|| source.to_string());
    Path::new(&path)
        .file_stem()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn next_default_playlist_name(state: &AppState, app: &tauri::AppHandle) -> Result<String, String> {
    let count = state
        .playlist_service
        .list_summaries(app)?
        .into_iter()
        .filter(|playlist| !playlist.is_protected)
        .count();
    Ok(format!("Playlist {}", count + 1))
}

fn normalize_optional_title(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn derive_playlist_name_from_paths(paths: &[String], fallback: &str) -> String {
    let item_names = paths
        .iter()
        .filter_map(|path| playlist_name_from_source(path))
        .collect::<Vec<_>>();
    if item_names.is_empty() {
        return fallback.to_string();
    }
    if item_names.iter().all(|name| name.chars().all(|character| character.is_ascii_digit())) {
        if let Some(parent) = paths.first().and_then(|path| Path::new(path).parent()).and_then(|path| path.file_name()).and_then(|name| name.to_str()).filter(|name| !name.trim().is_empty()) {
            return parent.to_string();
        }
    }
    if item_names.len() == 1 {
        return item_names[0].clone();
    }
    let mut prefix = item_names[0].clone();
    for name in item_names.iter().skip(1) {
        while !prefix.is_empty() && !name.starts_with(&prefix) {
            prefix.pop();
        }
    }
    let prefix = prefix.trim_end_matches(|character: char| character.is_whitespace() || matches!(character, '.' | '_' | '-')).trim();
    if prefix.chars().count() >= 2 { prefix.to_string() } else { item_names[0].clone() }
}

fn common_playlist_source_label(sources: &[String]) -> String {
    let first = sources.first().cloned().unwrap_or_default();
    let parent = Path::new(&first).parent().and_then(|path| path.to_str());
    let label = match parent {
        Some(parent) if sources.iter().all(|source| Path::new(source).parent().and_then(|path| path.to_str()) == Some(parent)) => parent.to_string(),
        _ => first,
    };
    collapse_home_playlist_source_label(&label)
}

fn collapse_home_playlist_source_label(value: &str) -> String {
    let Some(rest) = value.strip_prefix("/Users/") else { return value.to_string(); };
    let Some(separator) = rest.find('/') else { return value.to_string(); };
    format!("~{}", &rest[separator..])
}

pub(crate) struct ReceiverLoadOptions {
    pub live: Arc<AtomicBool>,
    pub speed: f64,
}

pub(crate) struct PreparedSourceLoad {
    generation: u64,
    source_key: String,
    request_id: Option<String>,
    requested_start: Option<f64>,
    auto_play: bool,
    prepared: crate::playback_source::load::PreparedPlaybackSource,
    local_hls_live: Option<bool>,
    receiver: Option<ReceiverLoadOptions>,
    effective_title: Option<String>,
    playlist_id: Option<String>,
    continuation_of: Option<u64>,
}

impl PreparedSourceLoad {
    pub(crate) fn with_playlist_id(mut self, playlist_id: Option<String>) -> Self {
        self.playlist_id = playlist_id;
        self
    }

    // Local controls share the admission lock with commit. The original mpv
    // generation still owns the user's intent until the new load is committed.
    fn controls_at_commit(&self, playback: &crate::core::state::PlaybackStatePublisher, position: f64) -> (bool, f64) {
        match self.continuation_of.and_then(|previous| playback.youtube_controls(previous)) {
            Some(controls) => (controls.auto_play, controls.seek_target.unwrap_or(position)),
            None => (self.auto_play, position),
        }
    }

    fn start_at_commit(
        &self,
        read_history: impl FnOnce(&str) -> crate::store::play_history::PlaybackResume,
    ) -> (f64, Option<f64>) {
        if let Some(position) = self.requested_start {
            return (position, None);
        }
        automatic_start(&self.source_key, read_history(&self.source_key), &self.prepared)
    }
}

async fn admit_source_load_request(
    app: &tauri::AppHandle,
    state: &AppState,
    key: &str,
    request_id: Option<String>,
) -> Option<u64> {
    let cancellation_revision = state.playback_load_coordinator.cancellation_revision();
    let _admission_lock = state.playback_command_lock.lock().await;
    begin_source_load_if_not_cancelled(app, state, key, request_id, cancellation_revision)
}

/// Caller holds playback admission. Stop can still cancel an older queued request before it starts.
pub(crate) fn begin_source_load_if_not_cancelled(
    app: &tauri::AppHandle,
    state: &AppState,
    key: &str,
    request_id: Option<String>,
    cancellation_revision: u64,
) -> Option<u64> {
    let generation = state.playback_load_coordinator.begin_request_if_not_cancelled(
        cancellation_revision, key.trim().to_string(), request_id.clone(), false,
    )?;
    if !crate::cast_receiver::is_receiver_key(key) { crate::cast_receiver::take_over(app, state); }
    state.playback_load_coordinator.execute_if_current(generation, || {
        publish_source_load_started(app, state, generation, key.trim(), request_id.as_deref());
    });
    Some(generation)
}

pub(crate) fn publish_source_load_cancelled(app: &tauri::AppHandle, cancelled: crate::core::playback_loading::CancelledPlaybackLoad) {
    if let Err(error) = app.emit("playback-load-cancelled", cancelled) {
        log::warn!("failed to emit cancelled playback load: {error}");
    }
}

/// Async resolution never holds playback admission. Only the final mutation is serialized.
pub(crate) async fn load_source(
    app: &tauri::AppHandle,
    state: &AppState,
    mut payload: LoadPlaybackSourcePayload,
) -> Result<LoadPlaybackSourceResult, String> {
    if payload.key_or_url.trim().is_empty() {
        return Err("playback source cannot be empty".to_string());
    }
    if let std::borrow::Cow::Owned(key) = state.direct_smb_sources.protect_key(&payload.key_or_url)? {
        payload.key_or_url = key;
    }
    let Some(generation) = admit_source_load_request(app, state, &payload.key_or_url, payload.request_id.clone()).await else {
        return Ok(superseded_load_result());
    };
    load_source_for_generation(app, state, payload, generation).await
}

pub(crate) async fn load_source_for_generation(
    app: &tauri::AppHandle,
    state: &AppState,
    payload: LoadPlaybackSourcePayload,
    generation: u64,
) -> Result<LoadPlaybackSourceResult, String> {
    let Some(prepared) = prepare_source_load(app, state, payload, generation, SourceLoadTarget::Local).await? else {
        return Ok(superseded_load_result());
    };
    let _admission_lock = state.playback_command_lock.lock().await;
    let Some(output) = state.playback_load_coordinator.execute_if_current(generation, || {
        PlaybackService::current_output_target(state)
    }) else {
        return Ok(superseded_load_result());
    };
    // A desktop open targets local mpv. Retire the receiver only after preparation has succeeded,
    // while admission prevents the old cast from advancing against the new local source.
    if matches!(output, PlaybackOutputTarget::Cast { .. }) {
        if let Err(error) = crate::commands::casting::disconnect_active_cast_locked(app, state).await {
            // The cast session has already been retired even if receiver or mirror cleanup fails.
            log::warn!(target: "soia::cast", "Error returning to local playback: {}", error.message);
        }
    }
    commit_source_load_locked(app, state, prepared, None)
}

pub(crate) async fn prepare_source_load(
    app: &tauri::AppHandle,
    state: &AppState,
    payload: LoadPlaybackSourcePayload,
    generation: u64,
    target: SourceLoadTarget<'_>,
) -> Result<Option<PreparedSourceLoad>, String> {
    state.diagnostics.requested(generation, &payload.key_or_url, payload.request_id.as_deref(), None);
    let started = Instant::now();
    let result = state.playback_load_coordinator.run_until_current(generation,
        prepare_source_load_inner(app, state, payload, generation, target),
    ).await.unwrap_or(Ok(None));
    let elapsed_ms = started.elapsed().as_millis();
    match &result {
        Ok(Some(source)) => state.diagnostics.prepared(generation, &source.source_key, elapsed_ms,
            source.prepared.resolution_error.is_some(), source.prepared.is_local_download),
        Ok(None) => state.diagnostics.finish(generation, "superseded", "new_request"),
        Err(_) => state.diagnostics.finish(generation, "failed", "source_preparation_failed"),
    }
    match &result {
        Ok(Some(source)) if source.prepared.resolution_error.is_some() => {
            log::info!("Original URL prepared generation={generation} elapsed_ms={elapsed_ms}");
        }
        Ok(Some(_)) => log::info!("Source prepared generation={generation} elapsed_ms={elapsed_ms}"),
        Ok(None) => log::debug!("Source superseded generation={generation} elapsed_ms={elapsed_ms}"),
        Err(_) => log::warn!("Playback failed generation={generation} elapsed_ms={elapsed_ms} reason=source_preparation_failed"),
    }
    result
}

async fn prepare_source_load_inner(
    app: &tauri::AppHandle,
    state: &AppState,
    payload: LoadPlaybackSourcePayload,
    generation: u64,
    target: SourceLoadTarget<'_>,
) -> Result<Option<PreparedSourceLoad>, String> {
    let publish_preparation = matches!(target, SourceLoadTarget::Local);
    let request_key = state.direct_smb_sources.protect_key(payload.key_or_url.trim())?.into_owned();
    let request_id = payload.request_id.clone();
    let preferred_title = payload.preferred_title.and_then(|t| {
        let trimmed = t.trim().to_string();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    });
    if request_key.is_empty() {
        return Err("playback source cannot be empty".to_string());
    }
    if state.playback_load_coordinator.current() != generation {
        return Ok(None);
    }
    if publish_preparation {
        state.playback_load_coordinator.execute_if_current(generation, || {
            publish_source_load_started(app, state, generation, &request_key, request_id.as_deref());
        });
    }
    if let Err(error) = crate::flush_pending_play_history_entry(&app) {
        log::warn!("failed to flush playback history before loading source: {error}");
    }
    let source = match crate::playback_source::resolve::resolve(&app, &request_key).await {
        Ok(source) => source,
        Err(error) => {
            return source_load_error_or_superseded(
                &app,
                &state,
                generation,
                &request_key,
                error,
                publish_preparation,
            );
        }
    };
    let source_key = source.playback_key().to_string();
    if publish_preparation {
        state.playback_load_coordinator.update_target(generation, source_key.clone());
        if state.playback_load_coordinator.execute_if_current(generation, || {
            publish_source_load_started(app, state, generation, &source_key, request_id.as_deref());
        }).is_none() {
            return Ok(None);
        }
    }
    if payload.resume_position.is_some_and(|position| !position.is_finite() || position < 0.0) {
        return source_load_error_or_superseded(
            app, state, generation, &source_key,
            "resume position must be a non-negative finite number".to_string(),
            publish_preparation,
        );
    }
    let prepared = match crate::playback_source::load::prepare(
        &app, source, Some(generation), target,
    ).await {
        Ok(prepared) => prepared,
        Err(error) if publish_preparation => {
            return fail_visible_preparation(app, state, generation, &source_key, error, None).await;
        }
        Err(error) => return Err(error),
    };
    if let Some(error) = prepared.resolution_error.as_ref() {
        state.playback_load_coordinator.record_resolution_error(generation, error.clone());
    }
    let effective_title = preferred_title.or(prepared.title.clone());
    let local_hls_live = if publish_preparation && source_key == prepared.playback_url {
        crate::playback_source::load::local_hls_live_status(&source_key).await
    } else {
        None
    };
    Ok(Some(PreparedSourceLoad {
        generation,
        source_key,
        request_id,
        requested_start: payload.resume_position,
        auto_play: payload.auto_play,
        prepared,
        local_hls_live,
        receiver: None,
        effective_title,
        playlist_id: payload.playback_playlist_id,
        continuation_of: None,
    }))
}

// A live history flag or playlist suffix is only a hint. Let the current
// demuxer distinguish a sliding live stream from a recording or DVR window.
fn automatic_start(
    key: &str,
    history: crate::store::play_history::PlaybackResume,
    prepared: &crate::playback_source::load::PreparedPlaybackSource,
) -> (f64, Option<f64>) {
    if history.position > 0.0 && !prepared.is_local_download
        && (history.was_live || prepared.is_live_playback || is_playlist_source(key))
    {
        (0.0, Some(history.position))
    } else {
        (history.position, None)
    }
}

/// A receiver item is never resolved as a web page, looked up in history or
/// submitted to mpv with the controller's original network address.
pub(crate) fn load_receiver(
    app: &tauri::AppHandle, state: &AppState, key: &str, title: &str, local_url: &str,
    receiver: ReceiverLoadOptions,
) -> Result<u64, String> {
    let generation = begin_source_load_if_not_cancelled(
        app, state, key, None, state.playback_load_coordinator.cancellation_revision(),
    ).ok_or("receiver load cancelled")?;
    let source = PreparedSourceLoad {
        generation, source_key: key.to_owned(), request_id: None,
        requested_start: Some(0.0), auto_play: true,
        effective_title: Some(title.to_owned()), playlist_id: None,
        continuation_of: None, local_hls_live: None, receiver: Some(receiver),
        prepared: crate::playback_source::load::PreparedPlaybackSource {
            playback_url: local_url.to_owned(), title: Some(title.to_owned()),
            preview: None,
            is_live_playback: false, resolution_error: None, is_local_download: false, resolver_retry: None,
            command_mode: crate::core::playback_loading::LoadCommandMode::Direct,
            mpv_load_options: crate::cast_receiver::load_options(local_url),
        },
    };
    let result = commit_source_load_locked(app, state, source, None)?;
    if result.is_superseded() { return Err("receiver load superseded".into()); }
    Ok(generation)
}

/// Caller holds playback_command_lock. Generation validation and mpv/state commit are atomic.
pub(crate) fn commit_source_load_locked(
    app: &tauri::AppHandle,
    state: &AppState,
    source: PreparedSourceLoad,
    cast: Option<&CastSnapshotDto>,
) -> Result<LoadPlaybackSourceResult, String> {
    // Disconnect flushes the receiver's final position after async preparation.
    // Reopening the same source must read that checkpoint before dispatching to mpv.
    let (resume_position, deferred_start) = source.start_at_commit(|key| {
        let skip = load_skip_intro_seconds(app);
        crate::store::play_history::resolve_resume_position(app, key, skip)
            .unwrap_or_else(|error| {
                log::warn!("failed to resolve playback resume position: {error}");
                crate::store::play_history::PlaybackResume { position: skip, was_live: false }
            })
    });
    let (auto_play, resume_position) = source.controls_at_commit(&state.playback_state, resume_position);
    let PreparedSourceLoad {
        generation, source_key, request_id, prepared, effective_title, playlist_id,
        continuation_of, local_hls_live, receiver, ..
    } = source;
    // A paused YouTube mirror can outlive its signed URLs while casting.
    let youtube = prepared.resolver_retry.as_ref().and_then(|retry| YoutubePlayback::from_retry(retry, auto_play));
    let preview = prepared.preview.map(PreviewSession::new);
    let allow_fallback = youtube.is_some()
        || (cast.is_none() && (prepared.is_local_download || prepared.resolver_retry.is_some()));
    let download_fallback = allow_fallback.then(|| {
        DownloadedPlaybackFallback {
            resolver_retry: prepared.resolver_retry,
            playback_key: source_key.clone(),
            request_id: request_id.clone(),
            resume_position,
            auto_play,
            title: effective_title.clone(),
        }
    });
    let mpv_load_options = prepared.mpv_load_options.clone();
    let receiving = crate::cast_receiver::is_receiver_key(&source_key);
    let track_preferences = if receiving { Default::default() } else {
        crate::store::track_preferences::load(app, &source_key)
            .unwrap_or_else(|error| {
                log::warn!("failed to load track preferences: {error}");
                Default::default()
            })
    };
    let subtitles_disabled = crate::store::ui_state_store::load_setting_value(app, "DISABLE_SUBTITLES")
        .ok().flatten().as_deref() == Some("On");
    let load_result = state
        .playback_load_coordinator
        .commit_if_current(generation, download_fallback, || {
            // Disconnect records its intent before acquiring playback admission and can
            // arrive while the local settings and track preferences are being read.
            if cast.is_some() {
                if state.casting_service.disconnect_pending() {
                    return None;
                }
                publish_source_load_started(app, state, generation, &source_key, request_id.as_deref());
            }
            if let Some(playlist_id) = playlist_id {
                state.navigation_service.set_playback_playlist_id(Some(playlist_id));
            }
            state.track_selection.begin(generation, source_key.clone(), track_preferences, subtitles_disabled);
            let seek_preview = preview.as_ref().and_then(PreviewSession::layout);
            if let Err(error) = app.emit(
                "playback-load-prepared",
                PlaybackLoadPreparedPayload {
                    generation,
                    playback_key: source_key.clone(),
                    seek_preview_pending: preview.is_some() && seek_preview.is_none(),
                    seek_preview,
                    resume_position,
                    cast_accepted: cast.is_some(),
                    request_id: request_id.clone(),
                    continuation_of,
                },
            ) {
                log::warn!("failed to emit prepared playback load: {error}");
            }
            // START_FILE may be queued before loadfile returns its entry ID.
            let mut pending_loads = state.pending_playback_loads.lock().unwrap_or_else(|p| p.into_inner());
            let dispatch_started = Instant::now();
            Some(match with_mpv_state(state, |mpv_guard| {
                let speed = receiver.as_ref().map(|options| options.speed)
                    .unwrap_or_else(|| state.playback_state.current().speed);
                let load_options = crate::core::playback_loading::PlaybackLoadOptions::from_optional(
                    Some(resume_position), Some(auto_play), Some(speed),
                )?;
                mpv_set_option_string_checked(
                    mpv_guard,
                    "force-media-title",
                    effective_title.as_deref().unwrap_or(""),
                )?;
                // A cancelled or rejected cast may never reach the local player.
                if prepared.resolution_error.is_some() {
                    log::info!("Trying original URL generation={generation} fallback=mpv after=yt-dlp");
                }
                crate::core::playback_loading::load(
                    mpv_guard,
                    &prepared.playback_url,
                    &mpv_load_options,
                    load_options,
                    prepared.command_mode,
                    state.diagnostics.gateway(generation),
                )
            }) {
                Ok(entry_id) => {
                    pending_loads.push_back(PendingPlaybackLoad {
                        generation, entry_id, key: source_key.clone(), deferred_start, local_hls_live,
                        youtube_attempt: youtube.as_ref().map(|playback| playback.attempt.clone()),
                        receiver_live: receiver.map(|options| options.live),
                    });
                    // START_FILE consumes this queue. Publish the diagnostic binding
                    // before releasing the entry so even a very fast load is ordered.
                    {
                        let mut current_playback_key = state
                            .current_playback_key
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *current_playback_key = Some(source_key.clone());
                    }
                    let playback_playlist_id = state
                        .navigation_service
                        .playlist_navigation_context()
                        .playback_playlist_id;
                    let snapshot = state.playback_state.update(|snapshot| {
                        if continuation_of.is_none() {
                            snapshot.download_failed = false;
                            // Each receiver Play already has a fresh, opaque key. Reuse it so
                            // a delayed receiver command stays identifiable after local takeover.
                            snapshot.playback_session_id = Some(if receiving {
                                source_key.clone()
                            } else {
                                uuid::Uuid::now_v7().to_string()
                            });
                        }
                        snapshot.set_source(&source_key, effective_title.as_deref());
                        snapshot.mpv_generation = generation;
                        snapshot.youtube = youtube;
                        snapshot.preview = preview;
                        snapshot.cast_mirror = crate::core::state::CastMirror::Inactive;
                        snapshot.playback_playlist_id = if receiving { None } else { playback_playlist_id };
                        snapshot.source_loading = false;
                        snapshot.source_loading_key = None;
                        snapshot.source_load_error = None;
                        if let Some(cast) = cast {
                            PlaybackService::apply_cast_presentation(snapshot, cast, Some(cast.position), true);
                        }
                    });
                    state.diagnostics.committed(generation, entry_id, snapshot.playback_session_id.as_deref(),
                        snapshot.revision, resume_position, auto_play, cast.is_some(), prepared.is_live_playback);
                    drop(pending_loads);
                    if let Err(error) = app.emit("playback-snapshot", snapshot) {
                        log::warn!("failed to emit loaded source snapshot: {error}");
                    }
                    Ok(LoadPlaybackSourceResult {
                        playback_key: Some(source_key.clone()),
                        title: effective_title,
                        is_live_playback: prepared.is_live_playback,
                        superseded: false,
                    })
                }
                Err(error) => {
                    // A rejected load command need not produce an mpv END_FILE.
                    log::warn!(
                        "Playback failed generation={generation} elapsed_ms={} reason=load_command_failed",
                        dispatch_started.elapsed().as_millis()
                    );
                    drop(pending_loads);
                    state.diagnostics.finish(generation, "failed", "load_command_failed");
                    publish_source_load_state(
                        &app,
                        &state,
                        false,
                        Some(source_key),
                        Some(if receiving { "DLNA playback failed".into() } else { error.clone() }),
                    );
                    Err(error)
                }
            })
        });
    load_result.unwrap_or_else(|| Ok(superseded_load_result()))
}

pub(crate) enum PlaybackFailure {
    Open,
    Ended { position: Option<f64>, auto_play: bool },
    Denied { position: Option<f64>, status: u16 },
}

impl PlaybackFailure {
    fn apply(&self, fallback: &mut DownloadedPlaybackFallback) {
        let position = match *self {
            Self::Open => return,
            Self::Ended { position, auto_play } => {
                fallback.auto_play = auto_play;
                position
            }
            Self::Denied { position, .. } => position,
        };
        // A damaged container can emit PLAYBACK_RESTART without delivering a time position.
        if let Some(position) = position {
            fallback.resume_position = position;
        }
    }
}

pub(crate) fn try_playback_fallback(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    playback_key: &str,
    failure: PlaybackFailure,
) -> bool {
    if PlaybackService::current_output_target(state) != PlaybackOutputTarget::LocalMpv {
        return false;
    }
    let Some(mut fallback) = state.playback_load_coordinator.take_download_fallback(generation, playback_key) else {
        return false;
    };
    if let Some(retry) = &fallback.resolver_retry {
        if !retry.was_denied() { return false; }
        if retry.retried() && !matches!(failure, PlaybackFailure::Denied { .. }) {
            state.playback_load_coordinator.record_resolution_error(generation, retry.denial_message().into());
            return false;
        }
    } else {
        state.playback_load_coordinator.execute_if_current(generation, || {
            state.playback_state.mark_download_failed(playback_key);
        });
    }
    failure.apply(&mut fallback);
    let (reason, status) = match failure {
        PlaybackFailure::Denied { status, .. } => ("stream_denied", Some(status)),
        PlaybackFailure::Open => ("open_failed", None),
        PlaybackFailure::Ended { .. } => ("stream_failed", None),
    };
    state.diagnostics.interrupted(generation, reason, status, fallback.resume_position);
    // A denied stream is admitted by the event loop under playback_command_lock.
    // Reserve the continuation before releasing it so a cast cannot take over
    // between consuming the single retry and announcing the replacement load.
    let started = if let PlaybackFailure::Denied { status, .. } = failure {
        let Some(retry) = state.playback_load_coordinator.begin_download_retry(generation, playback_key, |retry| {
            publish_source_load_attempt_started(
                app, state, retry, playback_key, fallback.request_id.as_deref(), Some(generation),
            );
            log::warn!("Playback interrupted generation={generation} status={status} position={:.3}", fallback.resume_position);
            if let Err(error) = stop_local_for_replacement(state) {
                log::warn!("Failed to stop interrupted playback: {error}");
            }
        }) else { return false; };
        Some(retry)
    } else { None };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        retry_download_playback_online(&app, generation, fallback, started).await;
    });
    true
}

async fn retry_download_playback_online(
    app: &tauri::AppHandle,
    failed_generation: u64,
    fallback: DownloadedPlaybackFallback,
    started: Option<u64>,
) {
    let state = app.state::<AppState>();
    let DownloadedPlaybackFallback { playback_key, request_id, resume_position, auto_play, title, resolver_retry } = fallback;
    let resume_position = if resolver_retry.as_ref().is_some_and(|r| r.live) { 0.0 } else { resume_position };
    let generation = if let Some(generation) = started { generation } else {
        let _admission_lock = state.playback_command_lock.lock().await;
        if PlaybackService::current_output_target(&state) != PlaybackOutputTarget::LocalMpv {
            return;
        }
        let Some(generation) = state.playback_load_coordinator.begin_download_retry(failed_generation, &playback_key, |generation| {
            publish_source_load_attempt_started(
                app, &state, generation, &playback_key, request_id.as_deref(), Some(failed_generation),
            );
        }) else {
            return;
        };
        generation
    };
    let started_at = Instant::now();
    // Use the normal network resolver without checking the filesystem cache again.
    let prepared = state.playback_load_coordinator.run_until_current(
        generation,
        async {
            if let Some(retry) = resolver_retry {
                crate::playback_source::load::retry_resolver_source(app, playback_key.clone(), retry).await
            } else {
                crate::playback_source::load::prepare_direct_source(app, playback_key.clone(), Some(generation)).await
            }
        },
    ).await;
    let Some(prepared) = prepared else { return; };
    let _admission_lock = state.playback_command_lock.lock().await;
    if PlaybackService::current_output_target(&state) != PlaybackOutputTarget::LocalMpv {
        state.playback_load_coordinator.execute_if_current(generation, || {
            state.diagnostics.finish(generation, "cancelled", "output_changed");
            publish_source_load_state(app, &state, false, None, None);
        });
        return;
    }
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            state.diagnostics.finish(generation, "failed", "retry_preparation_failed");
            let _ = source_load_error_or_superseded(app, &state, generation, &playback_key, error, true);
            return;
        }
    };
    if let Some(error) = prepared.resolution_error.as_ref() {
        state.playback_load_coordinator.record_resolution_error(generation, error.clone());
    }
    state.diagnostics.prepared(generation, &playback_key, started_at.elapsed().as_millis(),
        prepared.resolution_error.is_some(), prepared.is_local_download);
    let effective_title = title.or_else(|| prepared.title.clone());
    let _ = commit_source_load_locked(app, &state, PreparedSourceLoad {
        generation,
        source_key: playback_key,
        request_id,
        requested_start: Some(resume_position),
        auto_play,
        prepared,
        local_hls_live: None,
        receiver: None,
        effective_title,
        playlist_id: None,
        continuation_of: Some(failed_generation),
    }, None);
}

#[cfg(test)]
mod tests {
    use super::{parse_skip_intro_seconds, LoadPlaybackSourcePayload, PlaybackLoadPreparedPayload, PlaybackLoadStartedPayload};
    use crate::core::state::PreviewSession;
    use crate::ytdlp::storyboard::{preview_media_for_test, PreviewSource, PreviewTier, Storyboard};

    #[tokio::test]
    async fn bilibili_metadata_waits_for_commit_and_is_retired_with_the_local_entry() {
        use super::{read_preview_layout, PlaybackStatePublisher};
        use std::task::Poll;

        let admission = tokio::sync::Mutex::new(());
        let playback = PlaybackStatePublisher::new();
        let commit = |generation, part| playback.update(|s| {
            s.mpv_generation = generation;
            s.preview = Some(PreviewSession::new(PreviewSource::Bilibili {
                bvid: "BV1PY411e7J6".into(), part,
            }));
        });
        let board = || Storyboard::from_bilibili(160, 90, 10, 10, vec![0, 3, 14],
            vec!["https://i0.hdslb.com/bfs/videoshot/42.jpg".parse().unwrap()]).unwrap();

        let guard = admission.lock().await;
        let mut pending = Box::pin(read_preview_layout(&playback, &admission, 1, |_, _| std::future::pending()));
        assert!(futures_util::poll!(&mut pending).is_pending());
        commit(1, 1);
        drop(guard);
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert!(admission.try_lock().is_ok());
        assert!(playback.preview_sheet(1, PreviewTier::Detail, 0).is_none());

        commit(2, 4);
        assert!(matches!(futures_util::poll!(&mut pending), Poll::Ready(None)));
        assert!(playback.finish_preview(1, board()).is_none());
        let layout = read_preview_layout(&playback, &admission, 2, |id, part| async move {
            assert_eq!((id.as_str(), part), ("BV1PY411e7J6", 4));
            Some(board())
        }).await.unwrap();
        assert_eq!(serde_json::to_value(layout).unwrap(), serde_json::json!({
            "width":160, "height":90, "columns":10, "rows":10, "frameCount":3, "timestamps":[0, 3, 14]
        }));
        assert!(playback.pending_preview(2).is_none());
        assert!(playback.preview_sheet(2, PreviewTier::Medium, 0).is_none());
        let (_, lifetime) = playback.preview_sheet(2, PreviewTier::Detail, 0).unwrap();

        commit(3, 1);
        assert!(lifetime.has_changed().is_err());
        let mut pending = Box::pin(read_preview_layout(&playback, &admission, 3, |_, _| std::future::pending()));
        assert!(futures_util::poll!(&mut pending).is_pending());
        playback.clear_seek_preview();
        assert!(matches!(futures_util::poll!(&mut pending), Poll::Ready(None)));
        assert!(playback.finish_preview(3, board()).is_none());
    }

    #[tokio::test]
    async fn previews_follow_the_committed_video_across_eof_and_cancel_on_replacement() {
        use super::{read_preview_sheet, PlaybackStatePublisher};
        use crate::core::playback_loading::PlaybackLoadCoordinator;
        use std::task::Poll;

        let admission = tokio::sync::Mutex::new(());
        let playback = PlaybackStatePublisher::new();
        let coordinator = PlaybackLoadCoordinator::new();
        let key = "https://youtu.be/X0-3a2B_yZ1";
        let original = coordinator.begin_target(key.into());
        let commit = |generation| {
            playback.update(|s| {
                s.set_source(key, None);
                s.mpv_generation = generation;
                s.preview = preview_media_for_test().preview.map(PreviewSession::new);
            });
        };

        // A prefetch from playback-load-prepared waits for commit, then
        // releases admission while the HTTP request is still outstanding.
        let guard = admission.lock().await;
        let mut pending = Box::pin(read_preview_sheet(
            &playback, &admission, original, PreviewTier::Detail, 0, |_| std::future::pending(),
        ));
        assert!(futures_util::poll!(&mut pending).is_pending());
        commit(original);
        drop(guard);
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert!(admission.try_lock().is_ok());

        // No next item was found. Keep-open replay still uses the old video.
        let (next, _) = coordinator.begin_navigation_from_eof(original, key, false).unwrap();
        assert_ne!(coordinator.current(), original);
        assert!(futures_util::poll!(&mut pending).is_pending());
        let read = |generation| read_preview_sheet(
            &playback, &admission, generation, PreviewTier::Detail, 1, |_| async { Some(vec![1]) },
        );
        assert_eq!(read(original).await, Some(vec![1]));
        assert!(read(next).await.is_none());

        // Even a same-URL replacement must cancel the old request.
        commit(next);
        assert!(matches!(futures_util::poll!(&mut pending), Poll::Ready(None)));
        assert!(read(original).await.is_none());
        assert_eq!(read(next).await, Some(vec![1]));

        // A stop does not have to change the mpv generation to retire a read.
        let mut pending = Box::pin(read_preview_sheet(
            &playback, &admission, next, PreviewTier::Detail, 0, |_| std::future::pending(),
        ));
        assert!(futures_util::poll!(&mut pending).is_pending());
        playback.update(|s| s.retire_local_media());
        assert!(matches!(futures_util::poll!(&mut pending), Poll::Ready(None)));
        assert!(read(next).await.is_none());
    }

    #[test]
    fn interrupted_youtube_load_keeps_current_position_and_cannot_stop_a_newer_load() {
        use super::{DownloadedPlaybackFallback, PlaybackFailure};
        let coordinator = crate::core::playback_loading::PlaybackLoadCoordinator::new();
        let key = "https://www.youtube.com/watch?v=X0-3a2B_yZ1";
        let generation = coordinator.begin_target(key.to_owned());
        let media = crate::ytdlp::youtube_test_media("https://example.org/v", "https://example.org/a", false);
        let fallback = DownloadedPlaybackFallback {
            resolver_retry: media.retry, playback_key: key.into(), request_id: None,
            resume_position: 259.85, auto_play: false, title: None,
        };
        coordinator.commit_if_current(generation, Some(fallback), || Some(Ok(()))).unwrap().unwrap();
        media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
        let mut fallback = coordinator.take_download_fallback(generation, key).unwrap();
        PlaybackFailure::Denied { position: Some(529.25), status: 403 }.apply(&mut fallback);
        assert_eq!(fallback.resume_position, 529.25);
        assert!(!fallback.auto_play);
        assert!(coordinator.take_download_fallback(generation, key).is_none());
        coordinator.begin_target("next.mp4".into());
        assert!(coordinator.begin_download_retry(generation, key, |_| panic!("stale stop")).is_none());
    }

    #[tokio::test]
    async fn youtube_refresh_commits_the_latest_seek_and_pause_received_during_extraction() {
        use crate::core::playback_loading::PlaybackLoadCoordinator;
        use crate::core::state::{PlaybackStatePublisher, YoutubePlayback};

        for resume_again in [false, true] {
            let coordinator = PlaybackLoadCoordinator::new();
            let playback = PlaybackStatePublisher::new();
            let key = "https://youtu.be/X0-3a2B_yZ1";
            let original = coordinator.begin_target(key.into());
            playback.update(|snapshot| {
                snapshot.mpv_generation = original;
                let media = preview_media_for_test();
                snapshot.youtube = YoutubePlayback::from_retry(media.retry.as_ref().unwrap(), true);
                snapshot.preview = media.preview.map(PreviewSession::new);
                snapshot.position = 170.0;
                snapshot.duration = 180.0;
                snapshot.is_playing = true;
            });
            assert!(playback.set_refresh_paused(true).is_none());
            let (_, lifetime) = playback.preview_sheet(original, PreviewTier::Detail, 0).unwrap();
            let retry = coordinator.begin_download_retry(original, key, |_| {
                playback.update(|snapshot| {
                    snapshot.set_youtube_refresh(Some(original));
                    snapshot.source_loading = true;
                });
                playback.clear_seek_preview();
            }).unwrap();
            assert!(lifetime.has_changed().is_err());
            assert!(playback.preview_sheet(original, PreviewTier::Detail, 0).is_none());
            let prepared = coordinator.run_until_current(retry, async {
                let (_, paused) = playback.set_refresh_paused(true).unwrap();
                assert!(!paused.is_playing);
                assert_eq!(paused.position, 170.0);
                let no_mpv = || -> Result<(), ()> { panic!("seek dispatched to idle mpv") };
                let (_, seek) = playback.dispatch_local_seek(|_| 90.0, no_mpv).unwrap().unwrap();
                assert!(seek.source_loading && !seek.is_playing && seek.revision > paused.revision);
                let (_, latest) = playback.dispatch_local_seek(|base| base - 5.0, no_mpv).unwrap().unwrap();
                assert_eq!(latest.position, 85.0);
                // Idle notifications from the stopped player are not user commands.
                playback.update(|snapshot| snapshot.is_playing = false);
                if resume_again {
                    let (_, playing) = playback.set_refresh_paused(false).unwrap();
                    assert!(playing.is_playing && playing.revision > paused.revision);
                    playback.dispatch_local_seek(|_| 0.0, no_mpv).unwrap();
                }
            }).await;
            assert!(prepared.is_some());
            let mut source = super::PreparedSourceLoad {
                generation: retry, source_key: key.into(), request_id: None,
                requested_start: Some(170.0), auto_play: !resume_again, prepared: prepared_source(),
                local_hls_live: None, receiver: None, effective_title: None, playlist_id: None,
                continuation_of: Some(original),
            };
            let target = if resume_again { 0.0 } else { 85.0 };
            assert_eq!(source.controls_at_commit(&playback, 170.0), (resume_again, target));
            assert_eq!(playback.current().is_playing, resume_again);
            source.continuation_of = None;
            assert_eq!(source.controls_at_commit(&playback, 170.0), (!resume_again, 170.0));
            source.continuation_of = Some(retry);
            assert_eq!(source.controls_at_commit(&playback, 170.0), (!resume_again, 170.0));
            playback.update(|snapshot| snapshot.set_youtube_refresh(None));
            assert!(playback.set_refresh_paused(false).is_none());
            assert!(!playback.current().is_playing);
        }
    }

    #[test]
    fn started_events_bind_unprepared_requests_to_their_source_snapshot_revision() {
        for request_id in [None, Some("desktop-open-1".to_string())] {
            let payload = serde_json::to_value(PlaybackLoadStartedPayload {
                generation: 41,
                playback_key: "https://example.invalid/watch".to_string(),
                request_id: request_id.clone(),
                revision: 97,
                continuation_of: None,
            }).unwrap();
            assert_eq!(payload, serde_json::json!({
                "generation": 41,
                "playbackKey": "https://example.invalid/watch",
                "requestId": request_id,
                "revision": 97,
            }));
        }
    }

    #[test]
    fn preserves_optional_client_request_identity_in_prepared_events() {
        let payload: LoadPlaybackSourcePayload = serde_json::from_value(serde_json::json!({
            "keyOrUrl": "https://example.invalid/video.mp4",
            "requestId": "desktop-open-42",
        })).unwrap();
        let prepared = serde_json::to_value(PlaybackLoadPreparedPayload {
            generation: 42,
            playback_key: "/media/resolved.mp4".to_string(),
            seek_preview: None,
            seek_preview_pending: false,
            resume_position: 12.0,
            cast_accepted: true,
            request_id: payload.request_id,
            continuation_of: Some(41),
        }).unwrap();
        assert_eq!(prepared["continuationOf"], 41);
        assert_eq!(prepared["castAccepted"], true);
        assert_eq!(prepared["requestId"], "desktop-open-42");
        assert_eq!(prepared["generation"], 42);
        assert_eq!(prepared["playbackKey"], "/media/resolved.mp4");
        assert!(prepared.get("seekPreviewPending").is_none());
    }

    #[test]
    fn accepts_legacy_load_requests_without_a_client_request_id() {
        let payload: LoadPlaybackSourcePayload = serde_json::from_value(serde_json::json!({
            "keyOrUrl": "/media/video.mp4",
        })).unwrap();
        assert!(payload.request_id.is_none());
        assert!(LoadPlaybackSourcePayload::new("/media/video.mp4".to_string(), None).request_id.is_none());
    }

    fn prepared_source() -> crate::playback_source::load::PreparedPlaybackSource {
        crate::playback_source::load::PreparedPlaybackSource {
            playback_url: "http://localhost/stream".into(),
            mpv_load_options: vec![],
            command_mode: crate::core::playback_loading::LoadCommandMode::Normal,
            title: None,
            is_live_playback: false,
            resolution_error: None,
            is_local_download: false,
            resolver_retry: None,
            preview: None,
        }
    }

    #[test]
    fn reopening_cast_media_uses_the_final_checkpoint_unless_start_was_explicit() {
        use crate::store::play_history::PlaybackResume;

        let history = std::cell::Cell::new(100.0);
        let read_history = |key: &str| {
            assert_eq!(key, "episode.mp4");
            PlaybackResume { position: history.get(), was_live: false }
        };
        let mut load = super::PreparedSourceLoad {
            generation: 2, source_key: "episode.mp4".into(), request_id: None,
            requested_start: None, auto_play: true, prepared: prepared_source(),
            local_hls_live: None,
            receiver: None,
            effective_title: None, playlist_id: None, continuation_of: None,
        };
        assert_eq!(load.start_at_commit(read_history), (100.0, None));
        // Disconnect can also flush a rewind that happened during preparation.
        for position in [110.0, 20.0] {
            history.set(position);
            assert_eq!(load.start_at_commit(read_history), (position, None));
        }
        for position in [0.0, 56.0] {
            load.requested_start = Some(position);
            assert_eq!(load.start_at_commit(|_| panic!("explicit start read history")), (position, None));
        }
    }

    #[test]
    fn only_defer_automatic_starts_for_potential_live_sources() {
        use super::automatic_start;
        use crate::store::play_history::PlaybackResume;

        let mut prepared = prepared_source();
        let history = |was_live| PlaybackResume { position: 133.4, was_live };
        let url = "https://example.test/stream";
        assert_eq!(automatic_start(url, history(false), &prepared), (133.4, None));
        assert_eq!(automatic_start(url, history(true), &prepared), (0.0, Some(133.4)));
        let hls = "https://example.test/channel.M3U8?quality=auto";
        assert_eq!(automatic_start(hls, history(false), &prepared), (0.0, Some(133.4)));
        let zero = PlaybackResume { position: 0.0, was_live: true };
        assert_eq!(automatic_start(hls, zero, &prepared), (0.0, None));
        prepared.is_live_playback = true;
        assert_eq!(automatic_start(url, history(false), &prepared), (0.0, Some(133.4)));
        prepared.is_local_download = true;
        assert_eq!(automatic_start(url, history(true), &prepared), (133.4, None));
    }

    #[test]
    fn failed_youtube_replacement_stops_only_the_previous_local_item_and_keeps_the_error() {
        use super::{apply_preparation_failure, PlaybackOutputTarget};
        use crate::core::state::{PlaybackStatePublisher, YoutubePlayback};

        let message = "YouTube requires sign-in verification.";
        let video = "https://youtu.be/Y1-4b3C_zX2";
        let playlist = "https://www.youtube.com/playlist?list=PL1";
        let cast = PlaybackOutputTarget::Cast { session_id: "receiver".into() };
        for (key, output, mut stop_result) in [
            (video, PlaybackOutputTarget::LocalMpv, Some(Ok(()))),
            (playlist, PlaybackOutputTarget::LocalMpv, Some(Ok(()))),
            (video, PlaybackOutputTarget::LocalMpv, Some(Err("mpv stop failed".to_string()))),
            (video, cast, None),
            ("https://media.example/stream", PlaybackOutputTarget::LocalMpv, None),
        ] {
            let playback = PlaybackStatePublisher::new();
            let media = preview_media_for_test();
            let Some(PreviewSource::Ready(board)) = &media.preview else { panic!() };
            let preview = std::sync::Arc::downgrade(board);
            playback.update(|s| {
                s.playback_key = Some("https://youtu.be/X0-3a2B_yZ1".into());
                s.mpv_generation = 7;
                s.youtube = YoutubePlayback::from_retry(media.retry.as_ref().unwrap(), true);
                s.preview = media.preview.map(PreviewSession::new);
                s.source_loading = true;
                s.is_playing = true;
                s.is_buffering = true;
                s.download_speed_bps = 50.0;
            });
            assert!(playback.youtube_controls(7).is_some());
            let stopped = matches!(stop_result, Some(Ok(())));
            let snapshot = apply_preparation_failure(&playback, output, key, message, || {
                stop_result.take().expect("unexpected stop")
            });
            assert!(stop_result.is_none(), "expected a stop attempt");
            assert_eq!(playback.youtube_controls(7).is_some(), !stopped);
            assert_eq!(preview.upgrade().is_some(), !stopped);
            assert_eq!(snapshot.is_playing, !stopped);
            assert_eq!(snapshot.is_buffering, !stopped);
            assert_eq!(snapshot.download_speed_bps, if stopped { 0.0 } else { 50.0 });
            assert!(!snapshot.source_loading);
            assert_eq!(snapshot.source_loading_key.as_deref(), Some(key));
            assert_eq!(snapshot.source_load_error.as_deref(), Some(message));
        }
    }

    #[test]
    fn failed_or_empty_youtube_playlists_never_request_direct_playback() {
        let source = "https://www.youtube.com/playlist?list=PL1";
        let error = "ERROR: [youtube] Sign in to confirm you're not a bot";
        let result = super::youtube_playlist_operation(source, None, Err(error.to_string()));
        assert_eq!(result.err(), Some(crate::ytdlp::format_failure_message(error)));

        let empty = crate::ytdlp::ResolvedPlaylist { title: None, entries: Vec::new() };
        assert!(super::youtube_playlist_operation(source, None, Ok(empty)).is_err());
    }

    #[test]
    fn parses_positive_skip_intro_seconds() {
        assert_eq!(parse_skip_intro_seconds(Some("15.5".to_string())), 15.5);
    }

    #[test]
    fn defaults_invalid_skip_intro_seconds_to_zero() {
        assert_eq!(parse_skip_intro_seconds(None), 0.0);
        assert_eq!(parse_skip_intro_seconds(Some("".to_string())), 0.0);
        assert_eq!(parse_skip_intro_seconds(Some("invalid".to_string())), 0.0);
        assert_eq!(parse_skip_intro_seconds(Some("-5".to_string())), 0.0);
        assert_eq!(parse_skip_intro_seconds(Some("NaN".to_string())), 0.0);
    }
}

#[tauri::command]
pub(crate) fn get_runtime_versions(
    state: tauri::State<'_, AppState>,
) -> crate::runtime_versions::RuntimeVersions {
    state.runtime_versions.clone()
}

fn resolve_local_media_path(path: &str) -> Option<PathBuf> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("file://") {
        let parsed = url::Url::parse(trimmed).ok()?;
        if parsed.scheme() == "file" {
            return parsed.to_file_path().ok();
        }
        return None;
    }
    Some(PathBuf::from(trimmed))
}

#[tauri::command]
pub(crate) fn get_media_file_size(path: String) -> Result<Option<u64>, String> {
    let Some(local_path) = resolve_local_media_path(&path) else {
        return Ok(None);
    };
    if !local_path.is_file() {
        return Ok(None);
    }
    match std::fs::metadata(local_path) {
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(_) => Ok(None),
    }
}

#[tauri::command]
pub(crate) fn list_local_media_siblings(path: String) -> Result<Vec<String>, String> {
    let Some(local_path) = resolve_local_media_path(&path) else {
        return Ok(Vec::new());
    };
    if !local_path.is_file() {
        return Ok(Vec::new());
    }
    let Some(parent) = local_path.parent() else {
        return Ok(Vec::new());
    };

    let mut files: Vec<PathBuf> = std::fs::read_dir(parent)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|entry_path| entry_path.is_file())
        .collect();

    files.sort_by(|left, right| {
        let left_name = left
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_lowercase();
        let right_name = right
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_lowercase();
        left_name.cmp(&right_name)
    });

    Ok(files
        .into_iter()
        .map(|entry_path| entry_path.to_string_lossy().into_owned())
        .collect())
}

#[tauri::command]
pub(crate) fn consume_pending_open_files(
    state: tauri::State<'_, OpenFileState>,
) -> Result<Vec<String>, String> {
    let mut pending = state.pending_paths.lock().map_err(|e| e.to_string())?;
    Ok(std::mem::take(&mut *pending))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolveYoutubePlaylistPayload {
    url: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolvedYoutubePlaylistEntry {
    url: String,
    title: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolvedYoutubePlaylist {
    playlist_title: Option<String>,
    entries: Vec<ResolvedYoutubePlaylistEntry>,
}

#[tauri::command]
pub(crate) async fn resolve_youtube_playlist(
    app: tauri::AppHandle,
    payload: ResolveYoutubePlaylistPayload,
) -> Result<ResolvedYoutubePlaylist, String> {
    let resolved = crate::ytdlp::resolve_playlist(&app, &payload.url, None).await
        .map_err(|error| crate::ytdlp::format_failure_message(&error))?;
    Ok(ResolvedYoutubePlaylist {
        playlist_title: resolved.title,
        entries: resolved
            .entries
            .into_iter()
            .map(|entry| ResolvedYoutubePlaylistEntry {
                url: entry.url,
                title: entry.title,
            })
            .collect(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsePlaylistFilePayload {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsePlaylistSourcePayload {
    source: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsedPlaylistEntry {
    path: String,
    title: Option<String>,
    icon: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsedPlaylistFile {
    entries: Vec<ParsedPlaylistEntry>,
    metadata: ParsedPlaylistMetadata,
}

enum PlaylistBase<'a> {
    Local(&'a Path),
    Remote(url::Url),
}

fn is_absolute_local_path(candidate: &str) -> bool {
    let path = Path::new(candidate);
    if path.is_absolute() {
        return true;
    }
    let bytes = candidate.as_bytes();
    bytes.len() >= 3
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
        && bytes[0].is_ascii_alphabetic()
}

fn resolve_playlist_entry_path(base: &PlaylistBase<'_>, raw: &str) -> Option<String> {
    let candidate = raw.trim();
    if candidate.is_empty() {
        return None;
    }
    if let Ok(parsed) = url::Url::parse(candidate) {
        if !parsed.scheme().is_empty() {
            return Some(candidate.to_string());
        }
    }
    if is_absolute_local_path(candidate) {
        return Some(candidate.to_string());
    }
    match base {
        PlaylistBase::Local(base_dir) => {
            Some(base_dir.join(candidate).to_string_lossy().into_owned())
        }
        PlaylistBase::Remote(base_url) => {
            base_url.join(candidate).ok().map(|item| item.to_string())
        }
    }
}

fn parse_extinf_attribute(line: &str, key: &str) -> Option<String> {
    let key_prefix = format!("{}=", key);
    let lower_line = line.to_ascii_lowercase();
    let start = lower_line.find(&key_prefix)? + key_prefix.len();
    let rest = &line[start..];
    let value = if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        &stripped[..end]
    } else {
        rest.split_whitespace().next().unwrap_or_default()
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_extinf_title(line: &str) -> Option<String> {
    let mut in_quotes = false;
    let mut comma_index = None;
    for (index, ch) in line.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if ch == ',' && !in_quotes {
            comma_index = Some(index);
            break;
        }
    }
    let comma_index = comma_index?;
    let title = line[(comma_index + 1)..].trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

fn parse_extinf_icon(line: &str, base: &PlaylistBase<'_>) -> Option<String> {
    parse_extinf_attribute(line, "tvg-logo")
        .or_else(|| parse_extinf_attribute(line, "logo"))
        .and_then(|raw| resolve_playlist_entry_path(base, &raw))
}

fn parse_m3u_playlist(content: &str, base: &PlaylistBase<'_>) -> ParsedPlaylistFile {
    let mut entries = Vec::new();
    let mut pending_title: Option<String> = None;
    let mut pending_icon: Option<String> = None;
    let mut metadata = ParsedPlaylistMetadata::default();

    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(stripped) = trimmed.strip_prefix("#EXTINF:") {
            pending_title = parse_extinf_title(stripped);
            pending_icon = parse_extinf_icon(stripped, base);
            continue;
        }
        if trimmed.starts_with('#') {
            metadata.observe_tag(trimmed);
            continue;
        }

        let Some(path) = resolve_playlist_entry_path(base, trimmed) else {
            log::debug!(target: "soia::playlist", "Unresolved entry on line {}", index + 1);
            continue;
        };
        let title = pending_title.take();
        let icon = pending_icon.take();
        entries.push(ParsedPlaylistEntry { path, title, icon });
    }

    ParsedPlaylistFile { entries, metadata }
}

fn parse_playlist_source_inner(
    app: &tauri::AppHandle,
    source: &str,
) -> Result<ParsedPlaylistFile, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("Playlist source is empty".to_string());
    }

    if let Ok(url) = url::Url::parse(trimmed) {
        if matches!(url.scheme(), "http" | "https") {
            let origin = url.origin().ascii_serialization();
            log::debug!(target: "soia::playlist", "Parsing origin={origin}");
            let client = crate::network::proxy::configure_blocking_client_builder(
                app,
                reqwest::blocking::Client::builder().timeout(Duration::from_secs(20)),
            )?
            .build()
                .map_err(|e| e.to_string())?;
            let response = client.get(url.clone()).send().map_err(|e| e.to_string())?;
            let status = response.status();
            if !status.is_success() {
                log::warn!(target: "soia::playlist", "Fetch failed origin={origin} status={status}");
                return Err(format!("Playlist request failed: {}", status));
            }
            let content = response.text().map_err(|e| e.to_string())?;
            let parsed = parse_m3u_playlist(&content, &PlaylistBase::Remote(url));
            log::info!(
                target: "soia::playlist",
        "Parsed origin={origin} bytes={} entries={} has_hls_tags={}",
                content.len(),
                parsed.entries.len(),
                parsed.metadata.has_hls_tags
            );
            return Ok(parsed);
        }
    }

    let input_path = PathBuf::from(trimmed);
    log::debug!(target: "soia::playlist", "Parsing source=local");
    if !input_path.is_file() {
        log::warn!(target: "soia::playlist", "Local file not found");
        return Err("Playlist file not found".to_string());
    }
    let content = std::fs::read_to_string(&input_path).map_err(|e| e.to_string())?;
    let base_dir = input_path.parent().unwrap_or_else(|| Path::new(""));
    let parsed = parse_m3u_playlist(&content, &PlaylistBase::Local(base_dir));
    log::info!(
        target: "soia::playlist",
        "Parsed source=local bytes={} entries={} has_hls_tags={}",
        content.len(),
        parsed.entries.len(),
        parsed.metadata.has_hls_tags
    );
    Ok(parsed)
}

#[tauri::command]
pub(crate) fn parse_playlist_file(
    app: tauri::AppHandle,
    payload: ParsePlaylistFilePayload,
) -> Result<ParsedPlaylistFile, String> {
    parse_playlist_source_inner(&app, &payload.path)
}

#[tauri::command]
pub(crate) fn parse_playlist_source(
    app: tauri::AppHandle,
    payload: ParsePlaylistSourcePayload,
) -> Result<ParsedPlaylistFile, String> {
    parse_playlist_source_inner(&app, &payload.source)
}

pub(crate) fn prepare_playlist_import(
    app: &tauri::AppHandle,
    source: &str,
) -> Result<crate::core::playlist_service::PreparedPlaylist, String> {
    let parsed = parse_playlist_source_inner(app, source)?;
    let name = Path::new(source)
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Imported Playlist")
        .to_string();
    Ok(crate::core::playlist_service::PreparedPlaylist {
        name,
        entries: parsed.entries.into_iter().map(|entry| crate::core::playlist_service::PreparedPlaylistEntry {
            path: entry.path,
            title: entry.title,
            artwork_ref: entry.icon,
            added_at: crate::store::media_db::now_millis(),
        }).collect(),
    })
}

#[cfg(test)]
mod playlist_source_tests {
    use super::{is_playlist_source, parse_m3u_playlist, PlaylistBase};
    use std::path::Path;

    #[test]
    fn parses_local_entries_titles_icons_and_relative_paths() {
        let parsed = parse_m3u_playlist(
            "\u{feff}#EXTM3U\n#EXTINF:-1 tvg-logo=\"logos/news.png\",News, HD\nchannels/news.ts\n#EXTINF:-1,Absolute\n/exports/movie.mkv\n",
            &PlaylistBase::Local(Path::new("/media/lists")),
        );

        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].path, "/media/lists/channels/news.ts");
        assert_eq!(parsed.entries[0].title.as_deref(), Some("News, HD"));
        assert_eq!(
            parsed.entries[0].icon.as_deref(),
            Some("/media/lists/logos/news.png")
        );
        assert_eq!(parsed.entries[1].path, "/exports/movie.mkv");
        assert_eq!(parsed.entries[1].title.as_deref(), Some("Absolute"));
        assert!(!parsed.metadata.has_hls_tags);
    }

    #[test]
    fn resolves_remote_entries_and_icons_against_playlist_url() {
        let base = url::Url::parse("https://media.example/lists/main.m3u").unwrap();
        let parsed = parse_m3u_playlist(
            "#EXTM3U\n#EXTINF:-1 tvg-logo=\"../art/channel.png\",Channel\n../streams/channel.m3u8\n",
            &PlaylistBase::Remote(base),
        );

        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(
            parsed.entries[0].path,
            "https://media.example/streams/channel.m3u8"
        );
        assert_eq!(
            parsed.entries[0].icon.as_deref(),
            Some("https://media.example/art/channel.png")
        );
    }

    #[test]
    fn characterizes_live_hls_metadata() {
        let parsed = parse_m3u_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:10\nsegment-10.ts\n",
            &PlaylistBase::Remote(
                url::Url::parse("https://media.example/live/index.m3u8").unwrap(),
            ),
        );

        assert!(parsed.metadata.has_hls_tags);
        assert!(!parsed.metadata.has_end_list);
        assert_eq!(parsed.metadata.playlist_type, None);
        assert_eq!(parsed.metadata.target_duration, Some(6.0));
        assert_eq!(
            parsed.entries[0].path,
            "https://media.example/live/segment-10.ts"
        );
    }

    #[test]
    fn characterizes_vod_hls_metadata() {
        let parsed = parse_m3u_playlist(
            "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:8\nsegment.ts\n#EXT-X-ENDLIST\n",
            &PlaylistBase::Remote(
                url::Url::parse("https://media.example/vod/index.m3u8").unwrap(),
            ),
        );

        assert!(parsed.metadata.has_hls_tags);
        assert!(parsed.metadata.has_end_list);
        assert_eq!(parsed.metadata.playlist_type.as_deref(), Some("VOD"));
        assert_eq!(parsed.metadata.target_duration, Some(8.0));
    }

    #[test]
    fn recognizes_local_and_remote_playlist_sources() {
        assert!(is_playlist_source("/media/channels.M3U"));
        assert!(is_playlist_source("https://media.example/live/list.m3u8?token=abc"));
        assert!(!is_playlist_source("https://media.example/video.mp4"));
    }

    #[test]
    fn master_defers_live_status_even_with_only_one_variant() {
        let parsed = parse_m3u_playlist(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1920x1080\n2000kb/hls/index.m3u8\n",
            &PlaylistBase::Remote(url::Url::parse("https://media.example/index.m3u8").unwrap()),
        );
        assert_eq!(parsed.entries.len(), 1);
        assert!(parsed.metadata.is_master);
        assert_eq!(parsed.metadata.live_status(), None);
    }

    #[test]
    fn classifies_hls_live_and_vod_from_core_metadata() {
        for (tag, live) in [
            ("", true),
            ("#EXT-X-PLAYLIST-TYPE:EVENT", true),
            ("#EXT-X-ENDLIST", false),
            ("#EXT-X-PLAYLIST-TYPE:vod", false),
            ("#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-ENDLIST", false),
        ] {
            let parsed = parse_m3u_playlist(
                &format!("#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\nsegment.ts\n{tag}\n"),
                &PlaylistBase::Local(Path::new("/media")),
            );
            assert_eq!(parsed.metadata.live_status(), Some(live), "{tag}");
        }
    }
}
