mod autoplay;
#[cfg(test)]
pub(crate) use autoplay::tests::assert_receiver_autoplay;
mod dlna_end;
mod dlna_remux;
mod dlna_tail;
mod evidence;
mod remux_failure;
#[cfg(test)]
mod tests;

use self::autoplay::CastAutoplay;
use self::remux_failure::{RemuxFailureWatch, RemuxStatus};
pub(crate) use self::evidence::CastEndOfFile;
use crate::casting::{CastLoadError, CastLoadGuard, CastMediaSource, CastProtocolCommand};
use crate::commands::navigation::CastAdvanceOutcome;
use crate::core::playback_service::{PlaybackOutputTarget, PlaybackService};
use crate::protocol::{CastDeviceDto, CastErrorCodeDto, CastErrorDto, CastPhaseDto, CastProtocolDto, CastSnapshotDto};
use crate::AppState;
use std::net::Ipv4Addr;
use tauri::{Emitter, Manager};
use tokio::time::{sleep_until, Duration, Instant};

const CAST_SNAPSHOT_EVENT: &str = "cast-snapshot";
const CAST_DEVICES_EVENT: &str = "cast-devices";
const CAST_STATUS_POLL_INTERVAL: Duration = Duration::from_millis(750);
const CAST_STATUS_POLL_MAX_INTERVAL: Duration = Duration::from_secs(6);
const MAX_CONSECUTIVE_CAST_STATUS_FAILURES: u32 = 3;

#[tauri::command]
pub(crate) fn get_cast_snapshot(state: tauri::State<'_, AppState>) -> CastSnapshotDto {
    state.casting_service.current_snapshot()
}

#[tauri::command]
pub(crate) fn get_cast_devices(state: tauri::State<'_, AppState>) -> Vec<CastDeviceDto> {
    state.casting_service.devices()
}

#[tauri::command]
pub(crate) async fn discover_cast_devices(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    background: Option<bool>,
) -> Result<Vec<CastDeviceDto>, CastErrorDto> {
    let result = state.casting_service.discover_devices(background.unwrap_or(false)).await;
    let snapshot = state.casting_service.current_snapshot();
    emit_cast_snapshot(&app, &snapshot);
    if let Ok(devices) = &result {
        emit_devices(&app, devices);
    }
    result
}

#[tauri::command]
pub(crate) async fn connect_cast_device(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    device_id: String,
) -> Result<CastSnapshotDto, CastErrorDto> {
    // A stale device list can dispatch a click before the active snapshot arrives.
    // Return the existing session without resolving the media or replacing the transport.
    let cast = state.casting_service.current_snapshot();
    if cast.session_id.is_some() && cast.device.as_ref().is_some_and(|device| device.id == device_id) {
        return Ok(cast);
    }
    state.casting_service.validate_target(&device_id)?;
    let disconnect_revision = state.casting_service.disconnect_request_revision()
        .ok_or_else(|| media_error("disconnect in progress"))?;
    let admission = state.playback_command_lock.lock().await;
    let generation = state.playback_load_coordinator.current();
    let (playback, download_failed) = state.playback_state.current_for_cast();
    let output = PlaybackService::current_output_target(&state);
    let playback_key = playback.playback_key.clone().ok_or_else(|| media_error("no current playback source"))?;
    // Cover async source preparation as well as rollback before the session takes ownership.
    if crate::cast_receiver::is_receiver_key(&playback_key) {
        return Err(media_error("stop receiving before casting to another device"));
    }
    if playback.source_loading || state.casting_service.disconnect_request_revision() != Some(disconnect_revision) {
        return Err(media_error("playback changed before casting"));
    }
    let _preparing = state.cast_receiver.try_outbound()
        .ok_or_else(|| media_error("stop receiving before casting to another device"))?;
    drop(admission);
    let prepare = state.playback_load_coordinator.run_until_current(generation, async {
        let download = if download_failed { None } else {
            crate::casting::source::verified_download(&app, &playback_key).await
        };
        crate::casting::source::resolve(&app, &playback_key, download).await
    });
    let source = tokio::select! {
        _ = state.casting_service.disconnected_since(disconnect_revision) => return Err(media_error("casting cancelled")),
        prepared = prepare => prepared.ok_or_else(|| media_error("playback source changed while preparing casting"))?
            .map_err(|error| media_error(&error))?,
    };
    let _playback_command_lock = state.playback_command_lock.lock().await;
    let cancellation_revision = state.playback_load_coordinator.cancellation_revision();
    let (current, current_download_failed) = state.playback_state.current_for_cast();
    if state.playback_load_coordinator.current() != generation
        || state.casting_service.disconnect_request_revision() != Some(disconnect_revision)
        || current.playback_session_id != playback.playback_session_id
        || current_download_failed != download_failed
        || current.source_loading
        || PlaybackService::current_output_target(&state) != output
    {
        return Err(media_error("playback source changed while preparing casting"));
    }
    let switching_receiver = matches!(output, PlaybackOutputTarget::Cast { .. });
    if switching_receiver {
        state.playback_service.save_cast_progress(&app, &state);
    }
    let title = current.title.clone();
    let duration = (current.duration > 0.0).then_some(current.duration);
    let position = current.position.max(0.0);
    let app_for_media = app.clone();
    let result = state
        .casting_service
        .connect_and_load_with(&device_id, move |session_id, device| {
            let receiver_ip = device.address.parse::<Ipv4Addr>().map_err(|_| CastErrorDto {
                code: CastErrorCodeDto::DeviceUnsupported,
                message: "cast device does not have an IPv4 address".to_string(),
                device_id: Some(device.id.clone()),
            })?;
            create_descriptor(
                source,
                app_for_media.clone(),
                session_id,
                receiver_ip,
                title,
                duration,
                position,
            )
        })
        .await;
    let still_current = || state.playback_load_coordinator.current() == generation
        && state.casting_service.disconnect_request_revision() == Some(disconnect_revision);
    let result = if result.is_ok() && !still_current() {
        let _ = state.casting_service.command(CastProtocolCommand::Stop).await;
        let _ = state.casting_service.disconnect().await;
        Err(media_error("playback source changed while connecting the receiver"))
    } else { result };
    let result = match result {
        Ok(_) => {
            let controls = if !current.is_playing {
                state.casting_service.command(CastProtocolCommand::Pause).await.map(|_| ())
            } else { Ok(()) };
            let controls = if controls.is_ok() && current.volume != playback.volume {
                state.casting_service.command(CastProtocolCommand::SetVolume { volume: current.volume }).await.map(|_| ())
            } else { controls };
            match controls {
                Ok(()) if still_current() => {
                    Ok(state.casting_service.current_snapshot())
                }
                result => {
                    let _ = state.casting_service.command(CastProtocolCommand::Stop).await;
                    let _ = state.casting_service.disconnect().await;
                    Err(result.err().unwrap_or_else(|| media_error("playback source changed while applying receiver controls")))
                }
            }
        }
        Err(error) => Err(error),
    };
    let result = match result {
        Ok(snapshot) => match state.playback_service.pause_local_for_cast_handoff() {
            Ok(()) => Ok(snapshot),
            Err(error) => {
                log::error!(
                    "Receiver accepted media but local mpv could not be paused: {:?}",
                    error
                );
                let _ = state.casting_service.command(CastProtocolCommand::Stop).await;
                let _ = state.casting_service.disconnect().await;
                Err(CastErrorDto {
                    code: CastErrorCodeDto::LoadFailed,
                    message: "could not pause local playback after the receiver accepted media"
                        .to_string(),
                    device_id: Some(device_id),
                })
            }
        },
        Err(error) => Err(error),
    };
    if result.is_err() && switching_receiver && PlaybackService::current_output_target(&state) == PlaybackOutputTarget::LocalMpv {
        // The old transport was already released. Restore its last position
        // only if the new selection actually displaced it.
        if let Err(error) = state.playback_service.restore_local_after_cast(&state, position) {
            log::warn!("Could not restore local playback after receiver switch failed: {error:?}");
        }
        let snapshot = state.playback_service.finish_cast_output(&app, &state, position);
        crate::commands::playback::emit_playback_snapshot(&app, &snapshot);
    }
    emit_cast_snapshot(&app, &state.casting_service.current_snapshot());
    if result.is_ok() {
        if let Some(snapshot) = state.playback_service.activate_cast_output(&state) {
            crate::commands::playback::emit_playback_snapshot(&app, &snapshot);
        }
    }
    if let Ok(snapshot) = &result {
        if let Some(session_id) = snapshot.session_id.as_deref() {
            start_cast_status_poll(app.clone(), session_id.to_string(), cancellation_revision);
        }
    }
    result
}

/// Reloads the currently selected receiver with a new playback source. The receiver transport is
/// reused, while CastingService allocates a new Core session ID and media lease. Local mpv is
/// intentionally updated by the navigation command only after the remote LOAD succeeds.
pub(crate) async fn reload_active_cast_source_prepared(
    app: &tauri::AppHandle,
    state: &AppState,
    source: CastMediaSource,
    title: Option<String>,
    guard: CastLoadGuard<'_>,
) -> Result<Option<CastSnapshotDto>, CastLoadError> {
    let app_for_media = app.clone();
    state
        .casting_service
        .reload_active_with(guard, move |session_id, device| {
            let receiver_ip = device.address.parse::<Ipv4Addr>().map_err(|_| CastErrorDto {
                code: CastErrorCodeDto::DeviceUnsupported,
                message: "cast device does not have an IPv4 address".to_string(),
                device_id: Some(device.id.clone()),
            })?;
            create_descriptor(
                source,
                app_for_media.clone(),
                session_id,
                receiver_ip,
                title,
                // mpv still describes the previous item. Only the new source
                // can supply a duration before the receiver accepts this LOAD.
                None,
                0.0,
            )
        })
        .await
}

#[tauri::command]
pub(crate) async fn disconnect_casting(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<CastSnapshotDto, CastErrorDto> {
    let _disconnect_request = state.casting_service.begin_disconnect_request();
    let _playback_command_lock = state.playback_command_lock.lock().await;
    let current_key = state.current_playback_key.lock().ok().and_then(|key| key.clone());
    state.playback_load_coordinator.reset_direction_target(current_key);
    disconnect_active_cast_locked(&app, &state).await
}

/// Caller holds playback admission while restoring local output.
pub(crate) async fn disconnect_active_cast_locked(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<CastSnapshotDto, CastErrorDto> {
    let snapshot_before_stop = state.casting_service.current_snapshot();
    if snapshot_before_stop.session_id.is_none() {
        return Ok(snapshot_before_stop);
    }
    let should_restore_local = matches!(
        snapshot_before_stop.phase,
        CastPhaseDto::Playing | CastPhaseDto::Paused | CastPhaseDto::Buffering | CastPhaseDto::Stopped
    );
    let last_position = if should_restore_local {
        let _ = state.casting_service.refresh_status().await;
        let (cast, position) = state.casting_service.current_snapshot_with_position();
        PlaybackService::cast_timeline_position(&cast, position)
            .unwrap_or_else(|| state.playback_state.current().position)
    } else {
        0.0
    };
    if let Err(error) = state.casting_service.command(CastProtocolCommand::Stop).await {
        log::debug!("Remote stop before disconnect failed: {}", error.message);
    }
    let result = state.casting_service.disconnect().await;
    let restored = if should_restore_local {
        let restored = state.playback_service.restore_local_after_cast(state, last_position);
        let playback_snapshot = state.playback_service.finish_cast_output(app, state, last_position);
        crate::commands::playback::emit_playback_snapshot(app, &playback_snapshot);
        restored.map_err(|error| CastErrorDto {
            code: CastErrorCodeDto::CommandFailed,
            message: format!("could not restore local playback after casting: {error:?}"),
            device_id: snapshot_before_stop.device.map(|device| device.id),
        })
    } else {
        Ok(())
    };
    emit_cast_snapshot(app, &state.casting_service.current_snapshot());
    result.and_then(|snapshot| restored.map(|_| snapshot))
}

fn create_descriptor(
    source: CastMediaSource,
    app: tauri::AppHandle,
    session_id: &str,
    receiver_ip: Ipv4Addr,
    title: Option<String>,
    duration: Option<f64>,
    position: f64,
) -> Result<crate::casting::CastMediaDescriptor, CastErrorDto> {
    source
        .create_descriptor(app, session_id, receiver_ip, title, duration, position)
        .map_err(|error| media_error(&error))
}

fn media_error(message: &str) -> CastErrorDto {
    CastErrorDto {
        code: CastErrorCodeDto::MediaUnavailable,
        message: message.to_string(),
        device_id: None,
    }
}

pub(crate) fn emit_cast_snapshot(app: &tauri::AppHandle, snapshot: &CastSnapshotDto) {
    if let Some(state) = app.try_state::<AppState>() {
        let target = PlaybackOutputTarget::from_cast_snapshot(snapshot);
        state.diagnostics.cast(snapshot, matches!(target, PlaybackOutputTarget::Cast { .. }));
    }
    if let Err(error) = app.emit(CAST_SNAPSHOT_EVENT, snapshot) {
        log::warn!("failed to emit cast snapshot: {error}");
    }
}

fn emit_devices(app: &tauri::AppHandle, devices: &[CastDeviceDto]) {
    if let Err(error) = app.emit(CAST_DEVICES_EVENT, devices) {
        log::warn!("failed to emit cast devices: {error}");
    }
}

fn restore_after_poll(app: &tauri::AppHandle, state: &AppState, position: f64, cast: &CastSnapshotDto) {
    if let Err(error) = state.playback_service.restore_local_after_cast(state, position) {
        log::warn!("Could not restore local playback after casting: {error:?}");
    }
    let playback = state.playback_service.finish_cast_output(app, state, position);
    crate::commands::playback::emit_playback_snapshot(app, &playback);
    emit_cast_snapshot(app, cast);
}

pub(crate) fn start_cast_status_poll(app: tauri::AppHandle, session_id: String, cancellation_revision: u64) {
    let playback_session_id = app.state::<AppState>().playback_state.current().playback_session_id;
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let initial_snapshot = state.casting_service.current_snapshot();
        let is_dlna = initial_snapshot.device.as_ref()
            .is_some_and(|device| device.protocol == CastProtocolDto::Dlna);
        let mut autoplay = CastAutoplay::new(
            &session_id, playback_session_id.as_deref(), cancellation_revision, is_dlna,
        );
        let mut last_control_revision = None;
        let mut remux_failure = RemuxFailureWatch::default();
        let mut consecutive_failures = 0;
        let mut next_poll = Instant::now() + CAST_STATUS_POLL_INTERVAL;
        loop {
            sleep_until(next_poll).await;
            let state: tauri::State<'_, AppState> = app.state();
            let current = state.casting_service.current_snapshot();
            if current.session_id.as_deref() != Some(session_id.as_str())
                || state.playback_state.current().playback_session_id != playback_session_id
                || !matches!(
                    current.phase,
                    CastPhaseDto::Playing
                        | CastPhaseDto::Paused
                        | CastPhaseDto::Buffering
                        | CastPhaseDto::Stopped
                )
            {
                break;
            }
            let before_poll_control = state.casting_service.playback_control_revision(&session_id);
            let poll_started = Instant::now();
            let status = state.casting_service.refresh_status_for(&session_id).await;
            next_poll = Instant::now() + CAST_STATUS_POLL_INTERVAL;
            let control_revision = match status {
                Ok(Some((_, control_revision))) => {
                    consecutive_failures = 0;
                    control_revision
                }
                Ok(None) => {
                    autoplay.interrupt_poll();
                    continue;
                }
                Err(error) => {
                    autoplay.interrupt_poll();
                    if last_control_revision != before_poll_control {
                        autoplay.reset();
                        consecutive_failures = 0;
                        last_control_revision = before_poll_control;
                    }
                    consecutive_failures += 1;
                    if consecutive_failures < MAX_CONSECUTIVE_CAST_STATUS_FAILURES {
                        let factor = 1u32 << consecutive_failures.min(3);
                        let poll_delay = (CAST_STATUS_POLL_INTERVAL * factor)
                            .min(CAST_STATUS_POLL_MAX_INTERVAL);
                        next_poll = Instant::now() + poll_delay;
                        log::debug!(
                            "Status poll {}/{} failed for {}: {}",
                            consecutive_failures,
                            MAX_CONSECUTIVE_CAST_STATUS_FAILURES,
                            session_id,
                            error.message
                        );
                        continue;
                    }
                    let _playback_command_lock = state.playback_command_lock.lock().await;
                    let current = state.casting_service.current_snapshot();
                    let playback = state.playback_state.current();
                    if current.session_id.as_deref() != Some(session_id.as_str())
                        || playback.playback_session_id != playback_session_id
                    {
                        break;
                    }
                    if state.casting_service.playback_control_revision(&session_id) != before_poll_control
                        || state.playback_load_coordinator.cancellation_revision() != cancellation_revision
                        || state.casting_service.disconnect_pending()
                        || state.casting_service.playback_control_pending()
                    {
                        consecutive_failures = 0;
                        continue;
                    }
                    let device = current.device.as_ref();
                    let last_confirmed_position = playback.position.max(0.0);
                    let failure = CastErrorDto {
                        code: CastErrorCodeDto::DeviceDisconnected,
                        message: format!(
                            "{} stopped responding after {} status checks: {}",
                            device.map(|device| device.name.as_str()).unwrap_or("Cast receiver"),
                            MAX_CONSECUTIVE_CAST_STATUS_FAILURES,
                            error.message,
                        ),
                        device_id: device.map(|device| device.id.clone()),
                    };
                    let Some(disconnected) = state
                        .casting_service
                        .disconnect_after_failure(&session_id, failure, || {
                            state.casting_service.playback_control_revision(&session_id) == before_poll_control
                                && !state.casting_service.disconnect_pending()
                                && !state.casting_service.playback_control_pending()
                        })
                        .await
                    else {
                        break;
                    };
                    if is_dlna {
                        log::info!(
                            "DLNA disconnected failures={consecutive_failures} position={last_confirmed_position}"
                        );
                    }
                    restore_after_poll(&app, &state, last_confirmed_position, &disconnected);
                    break;
                }
            };
            let mut playback_command_lock = state.playback_command_lock.lock().await;
            let (mut snapshot, sample) = state.casting_service.current_receiver_sample();
            if snapshot.session_id.as_deref() != Some(session_id.as_str())
                || state.playback_state.current().playback_session_id != playback_session_id
                || matches!(snapshot.phase, CastPhaseDto::Error | CastPhaseDto::Disconnected)
            {
                break;
            }
            if state.casting_service.playback_control_revision(&session_id) != Some(control_revision)
                || state.casting_service.disconnect_pending()
                || state.casting_service.playback_control_pending()
            {
                autoplay.control_pending();
                continue;
            }
            let Some(sample) = sample else { break; };
            let position = sample.position;
            let sampled_at = sample.observed_at.map(Instant::from_std).unwrap_or(poll_started);
            if last_control_revision != Some(control_revision) {
                autoplay.reset();
                remux_failure = RemuxFailureWatch::default();
                last_control_revision = Some(control_revision);
            }
            emit_cast_snapshot(&app, &snapshot);
            // Commands also publish confirmed positions between polls. A positionless
            // stop must preserve the latest one, including a seek back to zero.
            let Some(playback_snapshot) = state.playback_service.sync_cast_output(&state) else { break; };
            crate::commands::playback::emit_playback_snapshot(&app, &playback_snapshot);
            state.playback_service.poll_cast_progress(&app, &state, &playback_snapshot);
            // Use the accepted resume clock here. A receiver may report zero or
            // STOPPED when a truncated response runs out of buffered packets.
            let failed = if sample.media_replaced { None } else {
                crate::media_gateway::cast_remux_failure(&session_id)
            };
            let resume = playback_snapshot.position.max(0.0);
            match remux_failure.observe(failed, resume, sampled_at) {
                RemuxStatus::Normal => {}
                RemuxStatus::Draining => {
                    autoplay.reset();
                    continue;
                }
                RemuxStatus::Interrupted(id) => {
                    let mut failure = media_error(
                        "Casting stopped because the media stream was interrupted. Select the device to cast again.",
                    );
                    failure.device_id = snapshot.device.as_ref().map(|device| device.id.clone());
                    let disconnected = state.casting_service.disconnect_after_failure(&session_id, failure, || {
                        !state.playback_state.current().source_loading
                            && state.playback_load_coordinator.cancellation_revision() == cancellation_revision
                            && state.casting_service.playback_control_revision(&session_id) == Some(control_revision)
                            && !state.casting_service.disconnect_pending()
                            && !state.casting_service.playback_control_pending()
                            && crate::media_gateway::cast_remux_failure(&session_id) == Some(id)
                    }).await;
                    let Some(disconnected) = disconnected else { continue; };
                    log::warn!("Casting interrupted remux_id={id} position={resume}");
                    restore_after_poll(&app, &state, resume, &disconnected);
                    break;
                }
            }
            // End detection must use the actual sample, never the held resume clock.
            snapshot.position = sample.position.unwrap_or_default();
            snapshot.duration = sample.duration.unwrap_or_default();
            if is_dlna {
                if let Some(deadline) = dlna_end::fast_poll_deadline(&snapshot, &sample, poll_started) {
                    next_poll = deadline;
                }
            }
            let Some(plan) = autoplay.plan(&app, &state, &snapshot, &sample, sampled_at, control_revision) else {
                continue;
            };
            if let Some(generation) = plan.advance_generation {
                drop(playback_command_lock);
                let outcome = crate::commands::navigation::advance_cast_after_eof(&app, &state, &plan.end, generation).await;
                if is_dlna {
                    log::info!("DLNA autoplay evidence={:?} outcome={outcome:?}", plan.end.evidence);
                }
                autoplay.record_outcome(&outcome, Instant::now());
                if matches!(&outcome, CastAdvanceOutcome::Advanced) {
                    break;
                }
                if matches!(&outcome, CastAdvanceOutcome::Unable)
                    && !matches!(state.casting_service.refresh_status_for(&session_id).await, Ok(Some(_)))
                {
                    // Preparation can fail before the pre-LOAD check. Do not disconnect a
                    // receiver that may have resumed while the next source was being resolved.
                    continue;
                }
                playback_command_lock = state.playback_command_lock.lock().await;
                if !autoplay.can_finish(&state, &plan, &outcome) {
                    continue;
                }
            }
            let Some(position) = plan.restore_position(position, &playback_snapshot) else { continue; };
            if let Err(error) = state.casting_service.disconnect().await {
                log::debug!(
                    "Teardown after receiver stopped failed: {}",
                    error.message
                );
            }
            restore_after_poll(&app, &state, position, &state.casting_service.current_snapshot());
            drop(playback_command_lock);
            break;
        }
    });
}
