use crate::casting::{CastLoadError, CastLoadGuard, CastMediaSource, CastProtocolCommand};
use crate::commands::navigation::{CastAdvanceOutcome, CastEndEvidence, CastEndOfFile};
use crate::core::playback_service::PlaybackService;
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
const DLNA_END_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DLNA_END_SAMPLE_MAX_AGE: Duration = Duration::from_secs(3);
const CAST_PLAYING_ENDPOINT_CONFIRMATION: Duration = Duration::from_secs(1);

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
) -> Result<Vec<CastDeviceDto>, CastErrorDto> {
    let result = state.casting_service.discover().await;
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
    let generation = state.playback_load_coordinator.current();
    let playback = state.playback_state.current();
    let output = crate::core::playback_service::PlaybackService::current_output_target(&state);
    let playback_key = playback.playback_key.clone().ok_or_else(|| media_error("no current playback source"))?;
    let source = state.playback_load_coordinator.run_until_current(generation,
        crate::casting::source::resolve(&app, &playback_key),
    ).await.ok_or_else(|| media_error("playback source changed while preparing casting"))?
        .map_err(|error| media_error(&error))?;
    let _playback_command_lock = state.playback_command_lock.lock().await;
    let cancellation_revision = state.playback_load_coordinator.cancellation_revision();
    let current = state.playback_state.current();
    if state.playback_load_coordinator.current() != generation
        || current.playback_session_id != playback.playback_session_id
        || current.source_loading
        || crate::core::playback_service::PlaybackService::current_output_target(&state) != output
    {
        return Err(media_error("playback source changed while preparing casting"));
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
    let result = if result.is_ok() && state.playback_load_coordinator.current() != generation {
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
                Ok(()) if state.playback_load_coordinator.current() == generation => {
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
                    "casting: receiver accepted media but local mpv could not be paused: {:?}",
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
        log::debug!("casting: remote stop before disconnect failed: {}", error.message);
    }
    let result = state.casting_service.disconnect().await;
    let result = match result {
        Ok(snapshot) if should_restore_local => match state
            .playback_service
            .restore_local_after_cast(last_position)
        {
            Ok(()) => {
                let playback_snapshot = state.playback_service.finish_cast_output(state, last_position);
                crate::commands::playback::emit_playback_snapshot(app, &playback_snapshot);
                Ok(snapshot)
            }
            Err(error) => Err(CastErrorDto {
                code: CastErrorCodeDto::CommandFailed,
                message: format!("could not restore local playback after casting: {error:?}"),
                device_id: snapshot_before_stop.device.map(|device| device.id),
            }),
        },
        other => other,
    };
    emit_cast_snapshot(app, &state.casting_service.current_snapshot());
    result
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
    if let Err(error) = app.emit(CAST_SNAPSHOT_EVENT, snapshot) {
        log::warn!("failed to emit cast snapshot: {error}");
    }
}

fn emit_devices(app: &tauri::AppHandle, devices: &[CastDeviceDto]) {
    if let Err(error) = app.emit(CAST_DEVICES_EVENT, devices) {
        log::warn!("failed to emit cast devices: {error}");
    }
}

struct DlnaPlayingSample {
    position: f64,
    duration: f64,
    sampled_at: Instant,
    position_lost_at: Option<Instant>,
}

#[derive(Default)]
struct DlnaEndDetector {
    last_playing: Option<DlnaPlayingSample>,
    ended_at: Option<f64>,
}

impl DlnaEndDetector {
    fn observe(
        &mut self,
        snapshot: &CastSnapshotDto,
        position: Option<f64>,
        sampled_at: Instant,
    ) -> Option<f64> {
        match snapshot.phase {
            CastPhaseDto::Playing => {
                self.ended_at = None;
                if let Some(position) = position.filter(|_| snapshot.duration > 0.0) {
                    let same_position = self.last_playing.as_ref().is_some_and(|last| {
                        // Whole-second reports may repeat during normal playback. A repeated
                        // fractional position is stronger evidence that playback stalled.
                        position.fract() == 0.0
                            && last.position == position
                            && last.duration == snapshot.duration
                            && last.position_lost_at.is_none()
                    });
                    if !same_position {
                        self.last_playing = Some(DlnaPlayingSample {
                            position,
                            duration: snapshot.duration,
                            sampled_at,
                            position_lost_at: None,
                        });
                    }
                } else if position == Some(0.0) {
                    self.last_playing = None;
                } else if let Some(last) = self.last_playing.as_mut() {
                    // Transport and position come from separate SOAP requests. A playing
                    // response with missing progress may be the first sign of a terminal reset.
                    last.position_lost_at.get_or_insert(sampled_at);
                }
            }
            CastPhaseDto::Stopped if position.unwrap_or_default() == 0.0 => {
                self.ended_at = self.ended_at.filter(|duration| {
                    snapshot.duration == 0.0 || snapshot.duration == *duration
                });
                if let Some(last) = self.last_playing.take() {
                    let lost_at = last.position_lost_at.unwrap_or(sampled_at);
                    let elapsed = lost_at.saturating_duration_since(last.sampled_at);
                    // A reset is ambiguous. Require a recent playing sample that had enough
                    // time to reach the end before the reset, without rounding the gap up.
                    if last.position > 0.0
                        && (snapshot.duration == 0.0 || snapshot.duration == last.duration)
                        && sampled_at.saturating_duration_since(last.sampled_at) <= DLNA_END_SAMPLE_MAX_AGE
                        && last.duration - last.position <= elapsed.as_secs_f64()
                    {
                        self.ended_at = Some(last.duration);
                    }
                }
            }
            _ => *self = Self::default(),
        }
        self.ended_at
    }
}

#[derive(Default)]
struct PlayingEndpoint {
    observed: Option<(f64, Instant)>,
    advance_attempted: bool,
}

impl PlayingEndpoint {
    fn observe(&mut self, snapshot: &CastSnapshotDto, sampled_at: Instant) -> Option<f64> {
        if snapshot.phase != CastPhaseDto::Playing
            || snapshot.duration <= 0.0
            || snapshot.position < snapshot.duration
        {
            *self = Self::default();
            return None;
        }
        match self.observed {
            Some((duration, first_sampled_at)) if duration == snapshot.duration => {
                (!self.advance_attempted
                    && sampled_at.saturating_duration_since(first_sampled_at) >= CAST_PLAYING_ENDPOINT_CONFIRMATION)
                    .then_some(duration)
            }
            _ => {
                self.observed = Some((snapshot.duration, sampled_at));
                self.advance_attempted = false;
                None
            }
        }
    }
}

pub(crate) fn start_cast_status_poll(app: tauri::AppHandle, session_id: String, cancellation_revision: u64) {
    let playback_session_id = app.state::<AppState>().playback_state.current().playback_session_id;
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let (initial_snapshot, initial_position) = state.casting_service.current_snapshot_with_position();
        let is_dlna = initial_snapshot.device.as_ref()
            .is_some_and(|device| device.protocol == CastProtocolDto::Dlna);
        let mut dlna_end = DlnaEndDetector::default();
        let mut playing_at_end = PlayingEndpoint::default();
        let mut last_confirmed_position = PlaybackService::cast_timeline_position(&initial_snapshot, initial_position)
            .unwrap_or_else(|| state.playback_state.current().position)
            .max(0.0);
        let mut last_control_revision = None;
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
                Ok(None) => continue,
                Err(error) => {
                    if last_control_revision != before_poll_control {
                        dlna_end = DlnaEndDetector::default();
                        playing_at_end = PlayingEndpoint::default();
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
                            "casting: status poll {}/{} failed for {}: {}",
                            consecutive_failures,
                            MAX_CONSECUTIVE_CAST_STATUS_FAILURES,
                            session_id,
                            error.message
                        );
                        continue;
                    }
                    let _playback_command_lock = state.playback_command_lock.lock().await;
                    let current = state.casting_service.current_snapshot();
                    if current.session_id.as_deref() != Some(session_id.as_str())
                        || state.playback_state.current().playback_session_id != playback_session_id
                    {
                        break;
                    }
                    if state.casting_service.playback_control_revision(&session_id) != before_poll_control
                        || state.playback_load_coordinator.cancellation_revision() != cancellation_revision
                        || state.casting_service.disconnect_pending()
                    {
                        consecutive_failures = 0;
                        continue;
                    }
                    let device = current.device.as_ref();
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
                        .disconnect_after_status_failures(&session_id, failure)
                        .await
                    else {
                        break;
                    };
                    emit_cast_snapshot(&app, &disconnected);
                    if let Err(error) = state
                        .playback_service
                        .restore_local_after_cast(last_confirmed_position)
                    {
                        log::warn!(
                            "casting: could not restore local playback after receiver disconnect: {:?}",
                            error
                        );
                    }
                    let playback_snapshot = state
                        .playback_service
                        .finish_cast_output(&state, last_confirmed_position);
                    crate::commands::playback::emit_playback_snapshot(&app, &playback_snapshot);
                    break;
                }
            };
            let mut playback_command_lock = state.playback_command_lock.lock().await;
            let (snapshot, sample) = state.casting_service.current_receiver_sample();
            if snapshot.session_id.as_deref() != Some(session_id.as_str())
                || state.playback_state.current().playback_session_id != playback_session_id
                || matches!(snapshot.phase, CastPhaseDto::Error | CastPhaseDto::Disconnected)
            {
                break;
            }
            if state.casting_service.playback_control_revision(&session_id) != Some(control_revision)
                || state.casting_service.disconnect_pending()
            {
                continue;
            }
            let Some(sample) = sample else { break; };
            let position = sample.position;
            let sampled_at = sample.observed_at.map(Instant::from_std).unwrap_or(poll_started);
            if last_control_revision != Some(control_revision) {
                dlna_end = DlnaEndDetector::default();
                playing_at_end = PlayingEndpoint::default();
                last_control_revision = Some(control_revision);
            }
            emit_cast_snapshot(&app, &snapshot);
            if let Some(playback_snapshot) = state.playback_service.sync_cast_output(&state) {
                crate::commands::playback::emit_playback_snapshot(&app, &playback_snapshot);
            }
            if let Some(position) = PlaybackService::cast_timeline_position(&snapshot, position) {
                last_confirmed_position = position.max(0.0);
            }
            let dlna_end_position = if sample.media_replaced {
                dlna_end = DlnaEndDetector::default();
                None
            } else if is_dlna {
                dlna_end.observe(&snapshot, position, sampled_at)
            } else { None };
            if is_dlna
                && snapshot.phase == CastPhaseDto::Playing
                && snapshot.duration > 0.0
                && position.is_some()
                && snapshot.duration - snapshot.position <= DLNA_END_SAMPLE_MAX_AGE.as_secs_f64()
            {
                // Sample the last seconds more closely so whole-second positions can be
                // tracked across the endpoint without extending the EOF inference window.
                next_poll = poll_started + DLNA_END_POLL_INTERVAL;
            }
            // Some receivers stay in PLAYING at the exact endpoint. Require it to persist
            // before advancing so a rounded position just before EOF does not cut off playback.
            let playing_endpoint = playing_at_end.observe(&snapshot, sampled_at);
            let reported = sample.ended_naturally;
            let evidence = match (dlna_end_position, playing_endpoint, reported) {
                (Some(duration), _, _) => CastEndEvidence::DlnaFinished(duration),
                (_, Some(duration), _) => CastEndEvidence::PlayingEndpoint(duration),
                (_, _, true) if is_dlna => CastEndEvidence::DlnaFinished(snapshot.duration),
                (_, _, true) => CastEndEvidence::Reported,
                _ => CastEndEvidence::Stopped,
            };
            let end = CastEndOfFile {
                session_id: &session_id,
                playback_session_id: playback_session_id.as_deref(),
                control_revision,
                cancellation_revision,
                evidence,
            };
            if !end.is_current(&state) || state.playback_state.current().source_loading {
                continue;
            }

            let ended_naturally = !matches!(evidence, CastEndEvidence::Stopped);
            if ended_naturally && crate::commands::navigation::is_auto_play_enabled(&app) {
                drop(playback_command_lock);
                let outcome = crate::commands::navigation::advance_cast_after_eof(&app, &state, &end).await;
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
                if !end.is_current(&state) {
                    // Evidence rejected by the fresh receiver status must not seed EOF again.
                    dlna_end = DlnaEndDetector::default();
                    playing_at_end = PlayingEndpoint::default();
                    continue;
                }
                if matches!(outcome, CastAdvanceOutcome::Retry) || state.playback_state.current().source_loading {
                    continue;
                }
                playing_at_end.advance_attempted = playing_endpoint.is_some();
            }
            if playing_endpoint.is_some() {
                continue;
            }

            let position = dlna_end_position.unwrap_or(last_confirmed_position);
            if let Err(error) = state.casting_service.disconnect().await {
                log::debug!(
                    "casting: teardown after receiver stopped failed: {}",
                    error.message
                );
            }
            if let Err(error) = state.playback_service.restore_local_after_cast(position) {
                log::warn!(
                    "casting: could not restore local playback after receiver stopped: {:?}",
                    error
                );
            }
            let playback_snapshot = state.playback_service.finish_cast_output(&state, position);
            crate::commands::playback::emit_playback_snapshot(&app, &playback_snapshot);
            emit_cast_snapshot(&app, &state.casting_service.current_snapshot());
            drop(playback_command_lock);
            break;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: CastPhaseDto, position: f64, duration: f64) -> CastSnapshotDto {
        CastSnapshotDto { phase, position, duration, ..Default::default() }
    }

    #[test]
    fn dlna_end_can_reset_reported_position_and_duration_between_polls() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let missing = status(CastPhaseDto::Playing, 0.0, 0.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);

        assert_eq!(detector.observe(&playing, Some(59.0), start), None);
        assert_eq!(detector.observe(&playing, Some(59.0), start + Duration::from_millis(750)), None);
        assert_eq!(detector.observe(&missing, None, start + Duration::from_millis(1500)), None);
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(2250)), Some(60.0));
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(3000)), Some(60.0));
    }

    #[test]
    fn dlna_end_can_reset_position_and_keep_the_same_duration() {
        let start = Instant::now();
        let ended_at = start + Duration::from_millis(1250);
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let mut detector = DlnaEndDetector::default();
        detector.observe(&playing, Some(59.0), start);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 60.0);
        assert_eq!(detector.observe(&stopped, Some(0.0), ended_at), Some(60.0));

        detector.observe(&playing, Some(59.0), start);
        let changed_duration = status(CastPhaseDto::Stopped, 0.0, 42.0);
        assert_eq!(detector.observe(&changed_duration, Some(0.0), ended_at), None);
    }

    #[test]
    fn dlna_progress_expires_while_the_receiver_keeps_reporting_playing() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let missing = status(CastPhaseDto::Playing, 0.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let mut detector = DlnaEndDetector::default();
        detector.observe(&playing, Some(59.0), start);
        detector.observe(&missing, None, start + Duration::from_millis(1250));
        detector.observe(&missing, None, start + Duration::from_secs(100));
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_secs(101)), None);
    }

    #[test]
    fn dlna_stop_before_end_does_not_become_eof_after_more_polls() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let mut detector = DlnaEndDetector::default();
        detector.observe(&playing, Some(59.0), start);
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(750)), None);
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(1500)), None);

        // A misleading PLAYING response must also pin the time of the first reset.
        detector.observe(&playing, Some(59.0), start);
        detector.observe(&status(CastPhaseDto::Playing, 0.0, 0.0), None, start + Duration::from_millis(750));
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(1500)), None);

        let stalled = status(CastPhaseDto::Playing, 59.4, 60.0);
        detector.observe(&stalled, Some(59.4), start);
        detector.observe(&stalled, Some(59.4), start + Duration::from_millis(750));
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(800)), None);
    }

    #[test]
    fn dlna_confirmed_restart_without_a_duration_clears_old_end_progress() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let restarted = status(CastPhaseDto::Playing, 0.0, 0.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let mut detector = DlnaEndDetector::default();
        detector.observe(&playing, Some(59.0), start);
        detector.observe(&restarted, Some(0.0), start + Duration::from_millis(1100));
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(1200)), None);
    }

    #[test]
    fn dlna_end_needs_recent_playing_progress_and_no_reported_early_stop() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let early_stop = status(CastPhaseDto::Stopped, 59.5, 60.0);
        let mut detector = DlnaEndDetector::default();
        detector.observe(&playing, Some(59.0), start);
        assert_eq!(detector.observe(&early_stop, Some(59.5), start + Duration::from_secs(1)), None);

        detector.observe(&playing, Some(59.0), start);
        detector.observe(&status(CastPhaseDto::Paused, 59.0, 60.0), Some(59.0), start + Duration::from_millis(750));
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_secs(2)), None);

        detector.observe(&playing, Some(59.0), start);
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_secs(5)), None);
    }

    #[test]
    fn receiver_stuck_playing_at_duration_can_advance_once() {
        let mut endpoint = PlayingEndpoint::default();
        let start = Instant::now();
        let near_end = status(CastPhaseDto::Playing, 59.75, 60.0);
        let at_end = status(CastPhaseDto::Playing, 60.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        assert_eq!(endpoint.observe(&near_end, start), None);
        assert_eq!(endpoint.observe(&at_end, start + Duration::from_millis(250)), None);
        assert_eq!(endpoint.observe(&stopped, start + Duration::from_millis(750)), None);

        assert_eq!(endpoint.observe(&at_end, start + Duration::from_secs(1)), None);
        assert_eq!(endpoint.observe(&at_end, start + Duration::from_secs(2)), Some(60.0));
        endpoint.advance_attempted = true;
        assert_eq!(endpoint.observe(&at_end, start + Duration::from_secs(3)), None);
    }
}
