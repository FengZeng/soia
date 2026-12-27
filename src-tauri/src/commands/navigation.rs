use crate::casting::{CastLoadError, CastLoadGuard, CastReceiverStatus};
use crate::commands::casting::CastEndOfFile;
use crate::core::playback_service::{PlaybackOutputTarget, PlaybackService};
use crate::playback_source::load::SourceLoadTarget;
use crate::protocol::{CommandEnvelopeDto, CommandResultDto, CoreErrorDto, PlaybackCommandDto};
use crate::AppState;
use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;
use tauri::Manager;

const NAVIGATION_RESULT_CACHE_CAPACITY: usize = 64;

struct CachedNavResult {
    client_id: String,
    command_id: String,
    result: Result<CommandResultDto, CoreErrorDto>,
}

static NAV_RESULT_CACHE: std::sync::OnceLock<StdMutex<VecDeque<CachedNavResult>>> =
    std::sync::OnceLock::new();

fn nav_cache() -> &'static StdMutex<VecDeque<CachedNavResult>> {
    NAV_RESULT_CACHE.get_or_init(|| StdMutex::new(VecDeque::with_capacity(NAVIGATION_RESULT_CACHE_CAPACITY)))
}

fn lookup_cached(client_id: &str, command_id: &str) -> Option<Result<CommandResultDto, CoreErrorDto>> {
    nav_cache()
        .lock()
        .ok()?
        .iter()
        .find(|entry| entry.client_id == client_id && entry.command_id == command_id)
        .map(|entry| entry.result.clone())
}

fn store_cached(client_id: &str, command_id: &str, result: Result<CommandResultDto, CoreErrorDto>) {
    let Ok(mut cache) = nav_cache().lock() else { return };
    if cache.len() == NAVIGATION_RESULT_CACHE_CAPACITY {
        cache.pop_front();
    }
    cache.push_back(CachedNavResult {
        client_id: client_id.to_string(),
        command_id: command_id.to_string(),
        result,
    });
}

/// Tauri command for Desktop to execute navigation through Core.
/// Uses the same serialized path as Browser/WebSocket navigation.
#[tauri::command]
pub(crate) async fn execute_navigation_command(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    envelope: CommandEnvelopeDto,
) -> Result<CommandResultDto, CoreErrorDto> {
    execute_navigation_envelope(&app, &state, envelope).await
}

static NAVIGATION_IN_FLIGHT: std::sync::OnceLock<crate::core::playback_loading::CommandResultFlights> = std::sync::OnceLock::new();
static NAVIGATION_TARGET_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct NavigationPlan {
    generation: u64,
    key: String,
    title: Option<String>,
    playlist_id: Option<String>,
    previous: crate::protocol::PlaybackSnapshotDto,
    output: PlaybackOutputTarget,
    trigger: NavigationTrigger,
}

#[derive(Clone, Copy)]
enum NavigationTrigger {
    User(u64),
    LocalEndOfFile,
    CastEndOfFile,
}

impl NavigationTrigger {
    fn is_current(self, state: &AppState) -> bool {
        match self {
            Self::User(revision) => state.casting_service.disconnect_request_revision() == Some(revision),
            _ => true,
        }
    }
}

#[derive(Debug)]
pub(crate) enum CastAdvanceOutcome {
    Advanced,
    Retry(u64),
    Unable,
}

/// A receiver LOAD and its paused local mirror are one admission transaction. A newer
/// navigation can supersede extraction, but must not invalidate that accepted handoff midway.
async fn admit_navigation<T>(
    admission: &tokio::sync::Mutex<()>,
    begin: impl FnOnce() -> T,
) -> T {
    let _lock = admission.lock().await;
    begin()
}

// Local and outbound navigation can advance a queued playlist target. Inbound
// navigation belongs to a single Play, including retries after reconnection.
fn navigation_session_matches(requested: Option<&str>, current: Option<&str>) -> bool {
    let receiving = requested.is_some_and(crate::cast_receiver::is_receiver_key)
        || current.is_some_and(crate::cast_receiver::is_receiver_key);
    !receiving || requested == current
}

/// Only target selection is serialized. Extractor/network preparation does not block Stop.
pub(crate) async fn execute_navigation_envelope(
    app: &tauri::AppHandle,
    state: &AppState,
    envelope: CommandEnvelopeDto,
) -> Result<CommandResultDto, CoreErrorDto> {
    if envelope.command_id.trim().is_empty() || envelope.client_id.trim().is_empty() {
        return Err(CoreErrorDto::InvalidCommand { message: "commandId and clientId are required".into() });
    }
    NAVIGATION_IN_FLIGHT.get_or_init(Default::default).run(
        &envelope.client_id, &envelope.command_id,
        async {
            let result = execute_navigation_once(app, state, &envelope).await;
            state.diagnostics.command_result(&envelope.client_id, &envelope.command_id, &result);
            result
        },
    ).await
}

async fn execute_navigation_once(
    app: &tauri::AppHandle,
    state: &AppState,
    envelope: &CommandEnvelopeDto,
) -> Result<CommandResultDto, CoreErrorDto> {
    if let Some(cached) = lookup_cached(&envelope.client_id, &envelope.command_id) {
        return cached;
    }
    let cancellation_revision = state.playback_load_coordinator.cancellation_revision();
    let trigger = state.casting_service.disconnect_request_revision().map(NavigationTrigger::User);
    let (generation, plan, cast_navigation) = match &envelope.command {
        PlaybackCommandDto::PlaySource { key, title } => {
            if key.trim().is_empty() {
                return Err(CoreErrorDto::InvalidCommand { message: "playSource key cannot be empty".into() });
            }
            let admitted = admit_navigation(&state.playback_command_lock, || {
                let trigger = trigger.filter(|trigger| trigger.is_current(state))?;
                let output = PlaybackService::current_output_target(state);
                let casting = matches!(output, PlaybackOutputTarget::Cast { .. });
                let generation = state.playback_load_coordinator.begin_request_if_not_cancelled(
                    cancellation_revision, key.trim().to_string(), None, casting,
                )?;
                state.diagnostics.requested(generation, key.trim(), None, None);
                state.diagnostics.command(envelope, Some(generation), state.playback_state.current().position);
                reserve_user_navigation(app, state, generation, key.trim(), casting);
                let plan = NavigationPlan {
                    generation, key: key.clone(), title: title.clone(), playlist_id: None,
                    previous: state.playback_state.current(),
                    output,
                    trigger,
                };
                Some((generation, plan, casting))
            }).await;
            let Some((generation, plan, casting)) = admitted else {
                return cache_superseded_navigation(state, envelope);
            };
            (generation, Ok(Some(plan)), casting)
        }
        PlaybackCommandDto::Previous | PlaybackCommandDto::Next => {
            let next = matches!(&envelope.command, PlaybackCommandDto::Next);
            let admitted = admit_navigation(&state.playback_command_lock, || {
                let trigger = trigger.filter(|trigger| trigger.is_current(state))?;
                let snapshot = state.playback_state.current();
                if !navigation_session_matches(
                    envelope.playback_session_id.as_deref(), snapshot.playback_session_id.as_deref(),
                ) {
                    return None;
                }
                let output = PlaybackService::current_output_target(state);
                let casting = matches!(output, PlaybackOutputTarget::Cast { .. });
                if !casting && crate::cast_receiver::navigate(app, state, next, &snapshot) {
                    return None;
                }
                let (generation, epoch) = state.playback_load_coordinator
                    .begin_navigation_if_not_cancelled(cancellation_revision, casting)?;
                let key = state.playback_load_coordinator.navigation_target(epoch).flatten()
                    .or_else(|| state.current_playback_key.lock().ok().and_then(|key| key.clone()))
                    .unwrap_or_default();
                state.diagnostics.requested(generation, "", None, None);
                state.diagnostics.command(envelope, Some(generation), snapshot.position);
                reserve_user_navigation(app, state, generation, &key, casting);
                Some((generation, epoch, trigger, output))
            }).await;
            let Some((generation, epoch, trigger, output)) = admitted else {
                return cache_superseded_navigation(state, envelope);
            };
            let direction = if next { 1 } else { -1 };
            let casting = matches!(output, PlaybackOutputTarget::Cast { .. });
            (generation, resolve_direction_plan(
                app, state, direction, generation, epoch, trigger, &output,
            ).await, casting)
        }
        _ => return Err(CoreErrorDto::InvalidCommand {
            message: "only Previous, Next, and PlaySource are navigation commands".into(),
        }),
    };
    let result = match plan {
        Ok(Some(plan)) => run_navigation_plan(app, state, plan, None).await,
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    if matches!(result, Ok(None)) { state.diagnostics.finish(generation, "cancelled", "navigation_cancelled"); }
    if matches!(result, Ok(None)) || (cast_navigation && result.is_err()) {
        settle_cancelled_navigation(app, state, generation, !cast_navigation);
    }
    let result = if state.playback_load_coordinator.current() != generation {
        Ok(state.playback_state.current().revision)
    } else { result.map(|revision| revision.unwrap_or_else(|| state.playback_state.current().revision)) };
    if let Err(error) = &result { publish_navigation_failure(app, state, generation, error); }
    let result = result.map(|revision| CommandResultDto {
        command_id: envelope.command_id.clone(), applied_snapshot_revision: revision,
    });
    store_cached(&envelope.client_id, &envelope.command_id, result.clone());
    result
}

fn cache_superseded_navigation(state: &AppState, envelope: &CommandEnvelopeDto) -> Result<CommandResultDto, CoreErrorDto> {
    let result = Ok(CommandResultDto {
        command_id: envelope.command_id.clone(),
        applied_snapshot_revision: state.playback_state.current().revision,
    });
    store_cached(&envelope.client_id, &envelope.command_id, result.clone());
    result
}

fn publish_navigation_failure(app: &tauri::AppHandle, state: &AppState, generation: u64, error: &CoreErrorDto) {
    state.playback_load_coordinator.execute_if_current(generation, || {
        state.diagnostics.finish(generation, "failed", "navigation_failed");
        let snapshot = state.playback_state.current();
        if !snapshot.source_loading { return; }
        let message = match error {
            CoreErrorDto::NavigationFailed { message } | CoreErrorDto::ExecutionFailed { message } => message.clone(),
            _ => format!("{error:?}"),
        };
        crate::commands::playback::publish_source_load_state(app, state, false, snapshot.source_loading_key, Some(message));
    });
}

fn reserve_user_navigation(app: &tauri::AppHandle, state: &AppState, generation: u64, key: &str, casting: bool) {
    if !casting { crate::cast_receiver::take_over(app, state); }
    state.playback_load_coordinator.execute_if_current(generation, || {
        if casting {
            // Hold the Core loading flag without replacing the still-loaded desktop source.
            crate::commands::playback::publish_source_load_state(app, state, true, Some(key.to_string()), None);
        } else {
            crate::commands::playback::publish_source_load_started(app, state, generation, key, None);
        }
    });
}

fn settle_cancelled_navigation(app: &tauri::AppHandle, state: &AppState, generation: u64, announced: bool) {
    let snapshot = state.playback_state.current();
    if let Some(key) = snapshot.playback_key {
        state.playback_load_coordinator.update_target(generation, key);
    }
    state.playback_load_coordinator.execute_if_current(generation, || {
        let snapshot = state.playback_state.current();
        if snapshot.source_loading {
            if announced {
                crate::commands::playback::publish_source_load_cancelled(app, crate::core::playback_loading::CancelledPlaybackLoad {
                    generation,
                    playback_key: snapshot.source_loading_key,
                    request_id: None,
                });
            }
            crate::commands::playback::publish_source_load_state(app, state, false, None, None);
        }
    });
}

async fn resolve_direction_plan(
    app: &tauri::AppHandle,
    state: &AppState,
    direction: i32,
    generation: u64,
    epoch: u64,
    trigger: NavigationTrigger,
    expected_output: &PlaybackOutputTarget,
) -> Result<Option<NavigationPlan>, CoreErrorDto> {
    let _target_lock = NAVIGATION_TARGET_LOCK.lock().await;
    let Some(pending_key) = state.playback_load_coordinator.navigation_target(epoch) else { return Ok(None); };
    let is_end_of_file = !matches!(trigger, NavigationTrigger::User(_));
    let (key, previous, output, playlist_result) = {
        let _lock = state.playback_command_lock.lock().await;
        if !trigger.is_current(state) || state.playback_load_coordinator.navigation_target(epoch).is_none() {
            return Ok(None);
        }
        let key = pending_key.or_else(|| state.current_playback_key.lock().ok().and_then(|key| key.clone()))
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| CoreErrorDto::NavigationFailed { message: "no current playback source".into() })?;
        let output = PlaybackService::current_output_target(state);
        if &output != expected_output { return Ok(None); }
        let previous = state.playback_state.current();
        let playlist_result = state.playlist_service.resolve_navigation(
            app, &key, direction, &state.navigation_service.playlist_navigation_context(), is_end_of_file,
        ).map_err(|message| CoreErrorDto::NavigationFailed { message })?;
        // The desktop must keep the last accepted cast item until receiver
        // LOAD succeeds. commit_source_load_locked announces its replacement.
        if !is_end_of_file && matches!(&output, PlaybackOutputTarget::LocalMpv) {
            let stopped = state.playback_load_coordinator.execute_if_current(generation, || {
                crate::commands::playback::publish_source_load_started(app, state, generation, &key, None);
                let mpv = state.mpv_player.lock().map_err(|error| error.to_string())?;
                crate::mpv_command_checked(&mpv, &["stop"])?;
                Ok::<(), String>(())
            });
            if let Some(Err(message)) = stopped { return Err(CoreErrorDto::NavigationFailed { message }); }
        }
        (key, previous, output, playlist_result)
    };
    let (target, title, playlist_id) = if let Some(result) = playlist_result {
        (result.path, result.title, Some(result.playlist_id))
    } else {
        let adjacent = crate::playback_source::adjacency::resolve_adjacent_key(app, &key, direction)
            .await.map_err(|message| CoreErrorDto::NavigationFailed { message })?;
        let Some(adjacent) = adjacent else {
            return Err(CoreErrorDto::NavigationFailed { message: "no adjacent media found".into() });
        };
        let title = state.playlist_service.title_for_path(
            app, &adjacent.playback_key, &state.navigation_service.playlist_navigation_context(),
        ).unwrap_or(None).or(adjacent.title);
        (adjacent.playback_key, title, None)
    };
    let target = state.direct_smb_sources.protect_key(&target)
        .map_err(|message| CoreErrorDto::NavigationFailed { message })?.into_owned();
    // A cast EOF can still lose to receiver controls while its source is being prepared.
    // Keep navigation anchored at the active item until we are ready to load the receiver.
    if !matches!(trigger, NavigationTrigger::CastEndOfFile)
        && !state.playback_load_coordinator.advance_navigation_target(epoch, target.clone())
    { return Ok(None); }
    if state.playback_load_coordinator.current() != generation || !trigger.is_current(state) { return Ok(None); }
    if matches!(trigger, NavigationTrigger::LocalEndOfFile) {
        state.playback_load_coordinator.execute_if_current(generation, || {
            crate::commands::playback::publish_source_load_started(app, state, generation, &target, None);
        });
    }
    Ok(Some(NavigationPlan { generation, key: target, title, playlist_id, previous, output, trigger }))
}

async fn run_navigation_plan(
    app: &tauri::AppHandle,
    state: &AppState,
    plan: NavigationPlan,
    cast_end: Option<&CastEndOfFile<'_>>,
) -> Result<Option<u64>, CoreErrorDto> {
    if !plan.trigger.is_current(state) || cast_end.is_some_and(|end| !end.is_current(state)) {
        return Ok(None);
    }
    let casting = matches!(&plan.output, PlaybackOutputTarget::Cast { .. });
    let payload = if casting {
        crate::commands::playback::LoadPlaybackSourcePayload::new_cast_navigation(plan.key.clone(), plan.title.clone())
    } else {
        crate::commands::playback::LoadPlaybackSourcePayload::new(plan.key.clone(), plan.title.clone())
    };
    let download = if casting {
        let Some(download) = state.playback_load_coordinator.run_until_current(plan.generation,
            crate::casting::source::verified_download(app, &plan.key),
        ).await else { return Ok(None); };
        download
    } else { None };
    let target = if casting {
        SourceLoadTarget::CastMirror(download.as_ref().map(|file| file.path.as_path()))
    } else { SourceLoadTarget::Local };
    let prepared = crate::commands::playback::prepare_source_load(
        app, state, payload, plan.generation, target,
    ).await;
    if cast_end.is_some_and(|end| !end.is_current(state)) {
        return Ok(None);
    }
    let prepared = prepared.map_err(|message| CoreErrorDto::NavigationFailed { message })?;
    let Some(prepared) = prepared else { return Ok(None); };
    let cast_source = if casting {
        let Some(source) = state.playback_load_coordinator.run_until_current(plan.generation,
            crate::casting::source::resolve(app, &plan.key, download),
        ).await else { return Ok(None); };
        if cast_end.is_some_and(|end| !end.is_current(state)) {
            return Ok(None);
        }
        Some(source.map_err(|message| CoreErrorDto::NavigationFailed { message })?)
    } else { None };
    if let Some(end) = cast_end {
        if state.playback_load_coordinator.current() != plan.generation || !end.is_current(state) {
            return Ok(None);
        }
        // Source resolution may take seconds. Query the receiver again before admitting LOAD
        // so a stop or replay initiated on the receiver can invalidate the old observation.
        match state.casting_service.refresh_status_for(end.session_id).await {
            Ok(Some(_)) => {
                let (_, sample) = state.casting_service.current_receiver_sample();
                if !sample.is_some_and(|sample| end.matches_receiver(&sample)) {
                    return Ok(None);
                }
            }
            Ok(None) => return Ok(None),
            Err(error) => {
                log::debug!("casting: could not recheck receiver before automatic LOAD: {}", error.message);
                return Ok(None);
            }
        }
    }
    let _lock = state.playback_command_lock.lock().await;
    let cancellation_revision = state.playback_load_coordinator.cancellation_revision();
    if state.playback_load_coordinator.current() != plan.generation
        || !plan.trigger.is_current(state)
        || cast_end.is_some_and(|end| !end.is_current(state))
        || (cast_source.is_some() && state.casting_service.disconnect_pending())
    {
        return Ok(None);
    }
    let previous = state.playback_state.current();
    if PlaybackService::current_output_target(state) != plan.output
        || previous.playback_session_id != plan.previous.playback_session_id
    {
        return Err(CoreErrorDto::NavigationFailed { message: "playback session changed during navigation preparation".into() });
    }
    let cast = if let (Some(source), PlaybackOutputTarget::Cast { session_id }) = (cast_source, &plan.output) {
        let Some(control_revision) = state.casting_service.playback_control_revision(session_id) else {
            return Ok(None);
        };
        let is_current = || {
            state.playback_load_coordinator.current() == plan.generation
                && state.casting_service.playback_control_revision(session_id) == Some(control_revision)
                && cast_end.is_none_or(|end| end.intent_is_current(state))
                && plan.trigger.is_current(state)
                && !state.casting_service.disconnect_pending()
        };
        let pre_write_check = || cast_end.is_none_or(|end| end.is_current(state));
        let receiver_check = |sample: &CastReceiverStatus| cast_end.is_none_or(|end| end.matches_receiver(sample));
        let guard = CastLoadGuard::new(cast_end.is_some(), &is_current)
            .with_pre_write_check(&pre_write_check)
            .with_receiver_check(&receiver_check);
        // Source preparation may have taken several polls. Save the old key
        // under command admission before the receiver starts the next item.
        state.playback_service.save_cast_progress(app, state);
        let load = crate::commands::casting::reload_active_cast_source_prepared(
            app, state, source, plan.title.clone(), guard,
        ).await;
        let cast = match load {
            Ok(Some(cast)) => cast,
            Ok(None) => return Ok(None),
            Err(error) => {
                let receiver_changed = matches!(error, CastLoadError::ReceiverMayHaveChanged(_));
                let superseded = !is_current() || (!receiver_changed && !pre_write_check());
                if receiver_changed {
                    rollback_cast_navigation(app, state, &previous).await;
                }
                if superseded || state.casting_service.disconnect_pending() {
                    return Ok(None);
                }
                return Err(CoreErrorDto::NavigationFailed { message: error.into_error().message });
            }
        };
        if cast.session_id.as_deref().and_then(|id| state.casting_service.playback_control_revision(id))
            != Some(control_revision)
            || state.casting_service.disconnect_pending()
        {
            rollback_cast_navigation(app, state, &previous).await;
            return Ok(None);
        }
        Some(cast)
    } else { None };
    if state.playback_load_coordinator.current() != plan.generation
        || !plan.trigger.is_current(state)
        || (cast.is_some() && state.casting_service.disconnect_pending())
    {
        if cast.is_some() { rollback_cast_navigation(app, state, &previous).await; }
        return Ok(None);
    }
    let committed = match crate::commands::playback::commit_source_load_locked(
        app, state, prepared.with_playlist_id(plan.playlist_id), cast.as_ref(),
    ) {
        Ok(result) => result,
        Err(message) => {
            if cast.is_some() { rollback_cast_navigation(app, state, &previous).await; }
            return Err(CoreErrorDto::NavigationFailed { message });
        }
    };
    if committed.is_superseded() {
        if cast.is_some() { rollback_cast_navigation(app, state, &previous).await; }
        return Ok(None);
    }
    if let Some(cast) = cast {
        if let Some(key) = state.playback_state.current().playback_key {
            state.playback_load_coordinator.update_target(plan.generation, key);
        }
        if let Some(snapshot) = state.playback_service.sync_cast_output(state) {
            crate::commands::playback::emit_playback_snapshot(app, &snapshot);
        }
        crate::commands::casting::emit_cast_snapshot(app, &cast);
        if let Some(session_id) = cast.session_id {
            crate::commands::casting::start_cast_status_poll(app.clone(), session_id, cancellation_revision);
        }
    }
    Ok(Some(state.playback_state.current().revision))
}

async fn rollback_cast_navigation(
    app: &tauri::AppHandle,
    state: &AppState,
    previous: &crate::protocol::PlaybackSnapshotDto,
) {
    let _ = state.casting_service.rollback_failed_load().await;
    crate::commands::casting::emit_cast_snapshot(app, &state.casting_service.current_snapshot());
    if let Err(error) = state.playback_service.restore_local_after_cast(state, previous.position.max(0.0)) {
        log::warn!("casting navigation rollback failed: {error:?}");
    }
    let snapshot = state.playback_service.finish_cast_output(app, state, previous.position.max(0.0));
    crate::commands::playback::emit_playback_snapshot(app, &snapshot);
}

const AUTO_PLAY_NEXT_SETTING_LABEL: &str = "AUTO_PLAY_NEXT_IN_PLAYLIST";

/// Old EOF callbacks never become a new intent after a later user command.
pub(crate) async fn handle_end_of_file(app: &tauri::AppHandle, ended_generation: u64, ended_key: &str) {
    let state: tauri::State<'_, AppState> = app.state();
    if !is_auto_play_enabled(app) { return; }
    let attempt = {
        let _lock = state.playback_command_lock.lock().await;
        if state.current_playback_key.lock().ok().and_then(|key| key.clone()).as_deref() != Some(ended_key)
            || PlaybackService::current_output_target(&state) != PlaybackOutputTarget::LocalMpv
        { return; }
        state.playback_load_coordinator.begin_navigation_from_eof(ended_generation, ended_key, false)
    };
    if let Some((generation, epoch)) = attempt {
        let _ = advance_after_eof(app, &state, generation, epoch, None).await;
    }
}

pub(crate) async fn advance_cast_after_eof(
    app: &tauri::AppHandle,
    state: &AppState,
    end: &CastEndOfFile<'_>,
    expected_generation: u64,
) -> CastAdvanceOutcome {
    let (generation, epoch) = {
        let _lock = state.playback_command_lock.lock().await;
        if state.playback_load_coordinator.current() != expected_generation
            || state.playback_state.current().source_loading
            || !end.is_current(state)
        {
            return CastAdvanceOutcome::Retry(expected_generation);
        }
        let Some(key) = state.current_playback_key.lock().ok().and_then(|key| key.clone()) else {
            return CastAdvanceOutcome::Unable;
        };
        let Some(attempt) = state.playback_load_coordinator.begin_navigation_from_eof(expected_generation, &key, true) else {
            return CastAdvanceOutcome::Retry(expected_generation);
        };
        attempt
    };
    match advance_after_eof(app, state, generation, epoch, Some(end)).await {
        Ok(Some(_)) => CastAdvanceOutcome::Advanced,
        Ok(None) => CastAdvanceOutcome::Retry(generation),
        Err(_) => CastAdvanceOutcome::Unable,
    }
}

async fn advance_after_eof(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    epoch: u64,
    cast_end: Option<&CastEndOfFile<'_>>,
) -> Result<Option<u64>, CoreErrorDto> {
    let (trigger, expected_output) = if let Some(end) = cast_end {
        (NavigationTrigger::CastEndOfFile, PlaybackOutputTarget::Cast { session_id: end.session_id.to_string() })
    } else {
        (NavigationTrigger::LocalEndOfFile, PlaybackOutputTarget::LocalMpv)
    };
    let plan = resolve_direction_plan(app, state, 1, generation, epoch, trigger, &expected_output).await;
    if cast_end.is_some_and(|end| !end.is_current(state)) {
        return Ok(None);
    }
    let result = match plan {
        Ok(Some(plan)) => run_navigation_plan(app, state, plan, cast_end).await,
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    if matches!(result, Ok(None)) { state.diagnostics.finish(generation, "cancelled", "autoplay_cancelled"); }
    if let Err(error) = &result {
        publish_navigation_failure(app, state, generation, error);
        log::warn!("auto-play next after EOF failed: {error:?}");
    }
    result
}

pub(crate) fn is_auto_play_enabled(app: &tauri::AppHandle) -> bool {
    match crate::store::ui_state_store::load_setting_value(app, AUTO_PLAY_NEXT_SETTING_LABEL) {
        Ok(Some(value)) => value != "Off",
        Ok(None) => true, // Default is enabled
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{admit_navigation, CastLoadError, CastLoadGuard};
    use crate::casting::{CastAdapterSession, CastMediaDescriptor, CastProtocolAdapter, CastProtocolCommand, CastReceiverStatus, CastingService, DlnaMediaStatus};
    use crate::core::playback_loading::PlaybackLoadCoordinator;
    use futures_util::future::BoxFuture;
    use soia_protocol::{CastCapabilitiesDto, CastDeviceDto, CastErrorDto, CastPhaseDto, CastProtocolDto};
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Poll;
    use tokio::sync::oneshot;

    #[test]
    fn cast_receiver_navigation_cannot_cross_playback_sessions() {
        use super::navigation_session_matches as accepts;
        let receiver = Some("soia-receiver://first");
        assert!(accepts(receiver, receiver));
        for other in [None, Some("local"), Some("outbound"), Some("soia-receiver://second")] {
            assert!(!accepts(receiver, other));
            assert!(!accepts(other, receiver));
        }
        assert!(accepts(Some("local-a"), Some("local-b")));
        assert!(accepts(None, Some("outbound")));
    }

    struct DeferredReceiver {
        load_started: Mutex<Option<oneshot::Sender<()>>>,
        finish_load: Mutex<Option<oneshot::Receiver<()>>>,
        receiver_title: Mutex<Option<String>>,
        disconnects: AtomicUsize,
    }

    fn status(phase: CastPhaseDto) -> CastReceiverStatus {
        CastReceiverStatus {
            phase, position: Some(0.0), duration: Some(60.0), volume: Some(25.0),
            muted: Some(false), seekable: true, ended_naturally: false, media_replaced: false, observed_at: None,
            dlna_media_status: DlnaMediaStatus::Unconfirmed,
        }
    }

    impl CastProtocolAdapter for DeferredReceiver {
        fn protocol(&self) -> CastProtocolDto { CastProtocolDto::Dlna }

        fn discover<'a>(&'a self) -> BoxFuture<'a, Result<Vec<CastDeviceDto>, CastErrorDto>> {
            Box::pin(async { Ok(vec![CastDeviceDto {
                id: "receiver".to_string(), protocol: CastProtocolDto::Dlna,
                name: "Receiver".to_string(), model_name: None, address: "192.0.2.20".to_string(),
                capabilities: CastCapabilitiesDto { play: true, pause: true, seek: true, stop: true, volume: true },
                last_seen_at: 1,
            }]) })
        }

        fn connect<'a>(&'a self, device: &'a CastDeviceDto) -> BoxFuture<'a, Result<CastAdapterSession, CastErrorDto>> {
            Box::pin(async move { Ok(CastAdapterSession { id: "transport".to_string(), device_id: device.id.clone() }) })
        }

        fn load<'a>(&'a self, _session: &'a CastAdapterSession, media: &'a CastMediaDescriptor, guard: CastLoadGuard<'a>) -> BoxFuture<'a, Result<Option<CastReceiverStatus>, CastLoadError>> {
            Box::pin(async move {
                if media.title.as_deref() == Some("B") {
                    let started = self.load_started.lock().unwrap().take();
                    let finish = self.finish_load.lock().unwrap().take();
                    if let Some(started) = started { let _ = started.send(()); }
                    if let Some(finish) = finish { finish.await.unwrap(); }
                }
                if !guard.is_current() { return Ok(None); }
                *self.receiver_title.lock().unwrap() = media.title.clone();
                Ok(Some(status(CastPhaseDto::Playing)))
            })
        }

        fn command<'a>(&'a self, _session: &'a CastAdapterSession, command: CastProtocolCommand) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
            Box::pin(async move { Ok(status(if command == CastProtocolCommand::Stop { CastPhaseDto::Stopped } else { CastPhaseDto::Playing })) })
        }

        fn status<'a>(&'a self, _session: &'a CastAdapterSession) -> BoxFuture<'a, Result<CastReceiverStatus, CastErrorDto>> {
            Box::pin(async { Ok(status(CastPhaseDto::Playing)) })
        }

        fn disconnect<'a>(&'a self, _session: &'a CastAdapterSession) -> BoxFuture<'a, Result<(), CastErrorDto>> {
            Box::pin(async move {
                self.disconnects.fetch_add(1, Ordering::SeqCst);
                *self.receiver_title.lock().unwrap() = None;
                Ok(())
            })
        }
    }

    fn media(title: &str) -> CastMediaDescriptor {
        CastMediaDescriptor {
            url: format!("http://192.0.2.1:39002/cast/test/{title}"), title: Some(title.to_string()),
            mime_type: Some("video/mp4".to_string()), duration: Some(60.0), position: 0.0,
        }
    }

    struct HandoffFixture {
        casting: Arc<CastingService>,
        receiver: Arc<DeferredReceiver>,
        admission: Arc<tokio::sync::Mutex<()>>,
        coordinator: Arc<PlaybackLoadCoordinator>,
        mirror: Arc<Mutex<String>>,
    }

    impl HandoffFixture {
        async fn new() -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (started, wait_started) = oneshot::channel();
            let (finish, wait_finish) = oneshot::channel();
            let receiver = Arc::new(DeferredReceiver {
                load_started: Mutex::new(Some(started)), finish_load: Mutex::new(Some(wait_finish)),
                receiver_title: Mutex::new(None), disconnects: AtomicUsize::new(0),
            });
            let casting = Arc::new(CastingService::new(vec![receiver.clone()]));
            casting.discover().await.unwrap();
            casting.connect_and_load("receiver", media("A")).await.unwrap();
            let coordinator = Arc::new(PlaybackLoadCoordinator::new());
            coordinator.begin_target("A".to_string());
            (Self {
                casting, receiver, admission: Arc::new(tokio::sync::Mutex::new(())),
                coordinator, mirror: Arc::new(Mutex::new("A".to_string())),
            }, wait_started, finish)
        }

        async fn begin_b(&self) -> (u64, tokio::task::JoinHandle<bool>) {
            self.begin_b_with_commit_gate(None).await
        }

        async fn begin_b_with_commit_gate(
            &self,
            commit_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
        ) -> (u64, tokio::task::JoinHandle<bool>) {
            let cancellation_revision = self.coordinator.cancellation_revision();
            let generation = admit_navigation(&self.admission, || self.coordinator
                .begin_request_if_not_cancelled(cancellation_revision, "B".to_string(), None, true)
            ).await.unwrap();
            let casting = self.casting.clone();
            let admission = self.admission.clone();
            let coordinator = self.coordinator.clone();
            let mirror = self.mirror.clone();
            let handoff = tokio::spawn(async move {
                let _lock = admission.lock().await;
                casting.reload_active_with(CastLoadGuard::UNGUARDED, |_, _| Ok(media("B"))).await.unwrap().unwrap();
                let committed = if coordinator.current() == generation {
                    if let Some((ready, resume)) = commit_gate {
                        ready.send(()).unwrap();
                        resume.await.unwrap();
                    }
                    coordinator.execute_if_current(generation, || *mirror.lock().unwrap() = "B".to_string())
                        .is_some()
                } else {
                    false
                };
                if !committed {
                    casting.command(CastProtocolCommand::Stop).await.unwrap();
                    casting.disconnect().await.unwrap();
                    return false;
                }
                true
            });
            (generation, handoff)
        }
    }

    async fn newer_navigation_waits_for_receiver_and_mirror(fail_preparation: bool) {
        let (fixture, started, finish) = HandoffFixture::new().await;
        let (generation_b, handoff) = fixture.begin_b().await;
        started.await.unwrap();
        let cancellation_revision = fixture.coordinator.cancellation_revision();
        let mut next = Box::pin(admit_navigation(&fixture.admission, || {
            let generation = fixture.coordinator.begin_request_if_not_cancelled(
                cancellation_revision, "C".to_string(), None, true,
            )?;
            Some((generation, fixture.casting.current_snapshot(), fixture.mirror.lock().unwrap().clone()))
        }));
        std::future::poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        }).await;
        assert_eq!(fixture.coordinator.current(), generation_b);
        finish.send(()).unwrap();
        assert!(handoff.await.unwrap());
        let (generation_c, previous_cast, previous_mirror) = next.await.unwrap();
        assert_eq!(previous_cast.media_title.as_deref(), Some("B"));
        assert_eq!(previous_cast.device.unwrap().id, "receiver");
        assert_eq!(previous_mirror, "B");
        if !fail_preparation {
            let _lock = fixture.admission.lock().await;
            fixture.casting.reload_active_with(CastLoadGuard::UNGUARDED, |_, _| Ok(media("C"))).await.unwrap().unwrap();
            fixture.coordinator.execute_if_current(generation_c, || *fixture.mirror.lock().unwrap() = "C".to_string());
        }
        let expected = if fail_preparation { "B" } else { "C" };
        assert_eq!(fixture.casting.current_snapshot().media_title.as_deref(), Some(expected));
        assert_eq!(fixture.receiver.receiver_title.lock().unwrap().as_deref(), Some(expected));
        assert_eq!(*fixture.mirror.lock().unwrap(), expected);
        assert_eq!(fixture.receiver.disconnects.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn newer_navigation_preserves_cast_output_after_a_deferred_receiver_load() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
            .block_on(newer_navigation_waits_for_receiver_and_mirror(false));
    }

    #[test]
    fn failed_newer_preparation_retains_the_accepted_receiver_and_its_local_mirror() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
            .block_on(newer_navigation_waits_for_receiver_and_mirror(true));
    }

    #[test]
    fn stop_retires_a_navigation_already_queued_behind_receiver_load() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let (fixture, started, finish) = HandoffFixture::new().await;
            let (_, handoff) = fixture.begin_b().await;
            started.await.unwrap();
            let cancellation_revision = fixture.coordinator.cancellation_revision();
            let mut next = Box::pin(admit_navigation(&fixture.admission, || fixture.coordinator
                .begin_navigation_if_not_cancelled(cancellation_revision, true)
            ));
            std::future::poll_fn(|cx| {
                assert!(next.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            }).await;
            let (stopped, _) = fixture.coordinator.cancel();
            finish.send(()).unwrap();
            assert!(!handoff.await.unwrap());
            assert!(next.await.is_none(), "the older queued Next must not revive playback after Stop");
            assert_eq!(fixture.coordinator.current(), stopped);
            assert!(fixture.casting.current_snapshot().session_id.is_none());
            assert!(fixture.receiver.receiver_title.lock().unwrap().is_none());
            assert_eq!(*fixture.mirror.lock().unwrap(), "A");
            assert_eq!(fixture.receiver.disconnects.load(Ordering::SeqCst), 1);
        });
    }

    #[tokio::test]
    async fn stop_after_receiver_load_rolls_back_a_superseded_local_commit() {
        let (fixture, started, finish) = HandoffFixture::new().await;
        let (ready, wait_ready) = oneshot::channel();
        let (resume, wait_resume) = oneshot::channel();
        let (_, handoff) = fixture.begin_b_with_commit_gate(Some((ready, wait_resume))).await;
        started.await.unwrap();
        finish.send(()).unwrap();
        wait_ready.await.unwrap();
        assert_eq!(fixture.casting.current_snapshot().media_title.as_deref(), Some("B"));
        fixture.coordinator.cancel();
        resume.send(()).unwrap();
        assert!(!handoff.await.unwrap());
        assert!(fixture.casting.current_snapshot().session_id.is_none());
        assert_eq!(*fixture.mirror.lock().unwrap(), "A");
        assert_eq!(fixture.receiver.disconnects.load(Ordering::SeqCst), 1);
    }
}
