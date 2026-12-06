mod dlna_tail;

use self::dlna_tail::DlnaPlayingTail;
use crate::casting::{CastLoadError, CastLoadGuard, CastMediaSource, CastProtocolCommand, CastReceiverStatus, DlnaMediaStatus};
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
const DLNA_AUTOPLAY_MAX_ATTEMPTS: u8 = 3;
const DLNA_AUTOPLAY_RETRY_DELAY: Duration = Duration::from_secs(1);
const DLNA_AUTOPLAY_CONFIRMATION_GRACE: Duration = Duration::from_secs(10);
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
    finished: Option<f64>,
}

impl DlnaEndDetector {
    fn observe_sample(
        &mut self,
        snapshot: &CastSnapshotDto,
        sample: &CastReceiverStatus,
        sampled_at: Instant,
    ) -> Option<f64> {
        if sample.phase == CastPhaseDto::Stopped && sample.dlna_media_status == DlnaMediaStatus::PositionUnavailable {
            *self = Self::default();
            return None;
        }
        self.observe(snapshot, sample.position, sampled_at)
    }

    fn observe(
        &mut self,
        snapshot: &CastSnapshotDto,
        position: Option<f64>,
        sampled_at: Instant,
    ) -> Option<f64> {
        match snapshot.phase {
            CastPhaseDto::Playing => {
                self.finished = None;
                if let Some(position) = position.filter(|_| snapshot.duration > 0.0) {
                    // Whole-second reports may repeat during normal playback. A repeated
                    // fractional position is stronger evidence that playback stalled.
                    if self.last_playing.as_ref().is_some_and(|last| {
                        position.fract() == 0.0
                            && last.position == position
                            && last.duration == snapshot.duration
                            && last.position_lost_at.is_none()
                    }) {
                        return None;
                    }
                    self.last_playing = Some(DlnaPlayingSample {
                        position,
                        duration: snapshot.duration,
                        sampled_at,
                        position_lost_at: None,
                    });
                } else if position == Some(0.0) {
                    self.last_playing = None;
                } else if let Some(last) = self.last_playing.as_mut() {
                    // Transport and position come from separate SOAP requests. A playing
                    // response with missing progress may be the first sign of a terminal reset.
                    last.position_lost_at.get_or_insert(sampled_at);
                }
            }
            CastPhaseDto::Stopped if position.unwrap_or_default() == 0.0 => {
                self.finished = self.finished.filter(|duration| {
                    snapshot.duration == 0.0 || snapshot.duration == *duration
                });
                if let Some(last) = self.last_playing.take() {
                    let lost_at = last.position_lost_at.unwrap_or(sampled_at);
                    let elapsed = lost_at.saturating_duration_since(last.sampled_at);
                    // A reset is ambiguous. Require enough time to finish before the
                    // first stop or loss of progress.
                    if last.position > 0.0
                        && (snapshot.duration == 0.0 || snapshot.duration == last.duration)
                        && sampled_at.saturating_duration_since(last.sampled_at) <= DLNA_END_SAMPLE_MAX_AGE
                        && last.duration - last.position <= elapsed.as_secs_f64()
                    {
                        self.finished = Some(last.duration);
                    }
                }
            }
            _ => *self = Self::default(),
        }
        self.finished
    }
}

struct DlnaAutoplayAttempt {
    evidence: CastEndEvidence,
    generation: u64,
    attempts_left: u8,
    retry_at: Instant,
}

impl DlnaAutoplayAttempt {
    fn observe(
        pending: &mut Option<Self>,
        candidate: Option<CastEndEvidence>,
        generation: u64,
        now: Instant,
        still_matches: impl FnOnce(CastEndEvidence) -> bool,
    ) -> Option<CastEndEvidence> {
        if pending.as_ref().is_some_and(|attempt| !still_matches(attempt.evidence)) {
            *pending = None;
        }
        if pending.is_none() {
            *pending = candidate.map(|evidence| Self {
                evidence,
                generation,
                attempts_left: DLNA_AUTOPLAY_MAX_ATTEMPTS,
                retry_at: now,
            });
        }
        pending.as_ref().map(|attempt| attempt.evidence)
    }

    fn waiting(&self, now: Instant) -> bool {
        self.attempts_left > 0 && now < self.retry_at
    }

    fn finished(&self) -> bool {
        self.attempts_left == 0
    }

    fn stop_if_superseded(&mut self, generation: u64) {
        if self.generation != generation {
            self.attempts_left = 0;
        }
    }

    fn retain_unavailable_confirmation(
        &mut self,
        sample: &CastReceiverStatus,
        now: Instant,
        delivery: impl FnOnce() -> Option<u64>,
    ) -> bool {
        if sample.media_replaced {
            return false;
        }
        let compatible = match (sample.dlna_media_status, self.evidence) {
            (DlnaMediaStatus::PositionUnavailable | DlnaMediaStatus::MediaIdentityUnavailable, CastEndEvidence::DlnaEndOfMedia) => {
                matches!(sample.phase, CastPhaseDto::Playing | CastPhaseDto::Stopped)
            }
            (DlnaMediaStatus::PositionUnavailable, CastEndEvidence::DlnaFinished(_)) => sample.phase == CastPhaseDto::Stopped,
            (DlnaMediaStatus::PositionUnavailable, CastEndEvidence::DlnaPlayingTail { delivery: expected, .. }) => {
                sample.phase == CastPhaseDto::Playing && delivery() == Some(expected)
            }
            _ => false,
        };
        if !compatible {
            return false;
        }
        if now >= self.retry_at + DLNA_AUTOPLAY_CONFIRMATION_GRACE {
            self.attempts_left = 0;
        }
        // Keep an exhausted attempt until a real mismatch so a temporary read failure
        // cannot rearm it if the same end marker comes back on the next poll.
        true
    }

    fn record_outcome(&mut self, outcome: &CastAdvanceOutcome, now: Instant) {
        if let CastAdvanceOutcome::Retry(generation) = outcome {
            self.generation = *generation;
            self.attempts_left = self.attempts_left.saturating_sub(1);
            self.retry_at = now + DLNA_AUTOPLAY_RETRY_DELAY;
        } else {
            self.attempts_left = 0;
        }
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
        let mut dlna_playing_tail = DlnaPlayingTail::default();
        let mut dlna_autoplay: Option<DlnaAutoplayAttempt> = None;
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
                Ok(None) => {
                    dlna_playing_tail = DlnaPlayingTail::default();
                    continue;
                }
                Err(error) => {
                    dlna_playing_tail = DlnaPlayingTail::default();
                    if last_control_revision != before_poll_control {
                        dlna_end = DlnaEndDetector::default();
                        playing_at_end = PlayingEndpoint::default();
                        dlna_autoplay = None;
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
                        || state.casting_service.playback_control_pending()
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
                || state.casting_service.playback_control_pending()
            {
                dlna_playing_tail = DlnaPlayingTail::default();
                dlna_autoplay = None;
                continue;
            }
            let Some(sample) = sample else { break; };
            let position = sample.position;
            let sampled_at = sample.observed_at.map(Instant::from_std).unwrap_or(poll_started);
            if last_control_revision != Some(control_revision) {
                dlna_end = DlnaEndDetector::default();
                dlna_playing_tail = DlnaPlayingTail::default();
                dlna_autoplay = None;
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
            let dlna_end_vetoed = matches!(sample.dlna_media_status,
                DlnaMediaStatus::TransportError | DlnaMediaStatus::UnconfirmedEndOfMedia
                    | DlnaMediaStatus::MediaIdentityUnavailable
            );
            let dlna_finish = if sample.media_replaced || dlna_end_vetoed {
                dlna_end = DlnaEndDetector::default();
                None
            } else if is_dlna {
                dlna_end.observe_sample(&snapshot, &sample, sampled_at)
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
            let playing_endpoint = if dlna_end_vetoed {
                playing_at_end = PlayingEndpoint::default();
                None
            } else {
                playing_at_end.observe(&snapshot, sampled_at)
            };
            let dlna_reported_end = is_dlna && sample.dlna_media_status == DlnaMediaStatus::EndOfMedia;
            let playing_tail = if is_dlna {
                dlna_playing_tail.observe(&sample, || crate::media_gateway::cast_local_file_tail_delivery(&session_id))
            } else { None };
            let reported = sample.ended_naturally;
            let end_for = |evidence| CastEndOfFile {
                session_id: &session_id,
                playback_session_id: playback_session_id.as_deref(),
                control_revision,
                cancellation_revision,
                evidence,
            };
            let current_generation = state.playback_load_coordinator.current();
            if let Some(attempt) = &mut dlna_autoplay {
                // A more recent navigation consumes the prior signal even if the device
                // keeps returning the same terminal sample.
                attempt.stop_if_superseded(current_generation);
            }
            let latest_delivery = || crate::media_gateway::cast_local_file_tail_delivery(&session_id);
            let unavailable_confirmation = dlna_autoplay.as_mut().is_some_and(|attempt| {
                attempt.retain_unavailable_confirmation(&sample, Instant::now(), latest_delivery)
                    && end_for(attempt.evidence).intent_is_current(&state)
            });
            if unavailable_confirmation && (sample.phase == CastPhaseDto::Playing
                || dlna_autoplay.as_ref().is_some_and(|attempt| !attempt.finished()))
            {
                continue;
            }
            let dlna_reported_stop = (is_dlna && reported).then_some(snapshot.duration);
            let dlna_candidate = if dlna_reported_end {
                Some(CastEndEvidence::DlnaEndOfMedia)
            } else {
                playing_tail.or(dlna_finish.or(dlna_reported_stop).map(CastEndEvidence::DlnaFinished))
            };
            // Confirmation performs its own SOAP reads and can interrupt the ordinary poll
            // cadence. Keep already-qualified evidence while fresh samples still confirm it.
            let evidence = if unavailable_confirmation {
                CastEndEvidence::Stopped
            } else {
                DlnaAutoplayAttempt::observe(
                    &mut dlna_autoplay, dlna_candidate, current_generation, Instant::now(),
                    |evidence| end_for(evidence).matches_receiver(&sample),
                ).unwrap_or_else(|| {
                    match (playing_endpoint, reported) {
                        (Some(duration), _) => CastEndEvidence::PlayingEndpoint(duration),
                        (_, true) => CastEndEvidence::Reported,
                        _ => CastEndEvidence::Stopped,
                    }
                })
            };
            let end = end_for(evidence);
            let end_is_current = end.is_current(&state);
            let source_loading = state.playback_state.current().source_loading;
            if !end_is_current || source_loading {
                if !end_is_current {
                    dlna_autoplay = None;
                }
                continue;
            }

            let ended_naturally = !matches!(evidence, CastEndEvidence::Stopped);
            let ended_while_playing = ended_naturally && snapshot.phase == CastPhaseDto::Playing;
            if dlna_autoplay.as_ref().is_some_and(|attempt| {
                attempt.waiting(Instant::now()) || (attempt.finished() && ended_while_playing)
            }) {
                continue;
            }
            let try_autoplay = ended_naturally && dlna_autoplay.as_ref().is_none_or(|attempt| !attempt.finished())
                && crate::commands::navigation::is_auto_play_enabled(&app);
            if try_autoplay {
                let expected_generation = dlna_autoplay.as_ref().map_or(current_generation, |attempt| attempt.generation);
                drop(playback_command_lock);
                let outcome = crate::commands::navigation::advance_cast_after_eof(&app, &state, &end, expected_generation).await;
                if let Some(attempt) = &mut dlna_autoplay {
                    attempt.record_outcome(&outcome, Instant::now());
                }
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
                    if end.intent_is_current(&state) && dlna_autoplay.as_mut().is_some_and(|attempt| {
                        let (_, sample) = state.casting_service.current_receiver_sample();
                        sample.is_some_and(|sample| {
                            attempt.retain_unavailable_confirmation(&sample, Instant::now(), latest_delivery)
                        })
                    }) {
                        continue;
                    }
                    // Evidence rejected by the fresh receiver status must not seed EOF again.
                    dlna_end = DlnaEndDetector::default();
                    dlna_playing_tail = DlnaPlayingTail::default();
                    dlna_autoplay = None;
                    playing_at_end = PlayingEndpoint::default();
                    continue;
                }
                if matches!(outcome, CastAdvanceOutcome::Retry(_)) || state.playback_state.current().source_loading {
                    continue;
                }
                playing_at_end.advance_attempted = playing_endpoint.is_some();
            } else if let Some(attempt) = &mut dlna_autoplay {
                attempt.attempts_left = 0;
            }
            if ended_while_playing {
                continue;
            }

            let position = match evidence {
                CastEndEvidence::DlnaFinished(duration) if position.unwrap_or_default() == 0.0 => duration,
                _ => last_confirmed_position,
            };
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

    fn receiver_sample(phase: CastPhaseDto, dlna_media_status: DlnaMediaStatus) -> CastReceiverStatus {
        CastReceiverStatus {
            phase, dlna_media_status, position: None, duration: None, volume: None, muted: None,
            seekable: false, ended_naturally: false, media_replaced: false, observed_at: None,
        }
    }

    fn matches_receiver(evidence: CastEndEvidence, sample: &CastReceiverStatus) -> bool {
        CastEndOfFile {
            session_id: "cast", playback_session_id: None, control_revision: 0, cancellation_revision: 0, evidence,
        }.matches_receiver(sample)
    }

    #[test]
    fn dlna_explicit_end_retries_are_bounded_and_do_not_outlive_user_navigation() {
        let start = Instant::now();
        let evidence = CastEndEvidence::DlnaEndOfMedia;
        let mut pending = None;
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 10, start, |_| false).is_some());
        let attempt = pending.as_mut().unwrap();
        for offset in 0..DLNA_AUTOPLAY_MAX_ATTEMPTS {
            let at = start + DLNA_AUTOPLAY_RETRY_DELAY * u32::from(offset);
            assert!(!attempt.waiting(at));
            assert!(!attempt.finished());
            let generation = 11 + u64::from(offset);
            attempt.record_outcome(&CastAdvanceOutcome::Retry(generation), at);
            attempt.stop_if_superseded(generation);
            assert_eq!(attempt.waiting(at), offset + 1 < DLNA_AUTOPLAY_MAX_ATTEMPTS);
        }
        assert!(attempt.finished());
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 13, start, |_| true).is_some());
        assert!(pending.as_ref().unwrap().finished());

        // A different receiver observation may retire the old terminal marker.
        assert!(DlnaAutoplayAttempt::observe(&mut pending, None, 13, start, |_| false).is_none());
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 13, start, |_| false).is_some());
        let attempt = pending.as_mut().unwrap();
        attempt.record_outcome(&CastAdvanceOutcome::Retry(14), start);
        attempt.stop_if_superseded(15);
        assert!(attempt.finished());
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 15, start, |_| true).is_some());
        assert!(pending.unwrap().finished());
    }

    #[test]
    fn dlna_pending_tail_waits_for_missing_position_only_while_the_same_media_can_be_playing() {
        let start = Instant::now();
        let mut attempt = DlnaAutoplayAttempt {
            evidence: CastEndEvidence::DlnaPlayingTail { position: 50.0, duration: 51.0, delivery: 7 },
            generation: 4,
            attempts_left: 2,
            retry_at: start,
        };
        let mut sample = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::PositionUnavailable);
        assert!(attempt.retain_unavailable_confirmation(&sample, start, || Some(7)));
        assert!(!attempt.retain_unavailable_confirmation(&sample, start, || Some(8)));
        sample.phase = CastPhaseDto::Stopped;
        assert!(!attempt.retain_unavailable_confirmation(&sample, start, || Some(7)));
        sample.phase = CastPhaseDto::Playing;
        sample.media_replaced = true;
        assert!(!attempt.retain_unavailable_confirmation(&sample, start, || Some(7)));
        sample.media_replaced = false;
        sample.dlna_media_status = DlnaMediaStatus::UnconfirmedEndOfMedia;
        assert!(!attempt.retain_unavailable_confirmation(&sample, start, || Some(7)));
        sample.dlna_media_status = DlnaMediaStatus::CurrentMedia;
        sample.position = Some(51.0);
        assert!(!attempt.retain_unavailable_confirmation(&sample, start, || Some(7)));
    }

    #[test]
    fn dlna_explicit_end_retries_when_media_identity_recovers_without_rearming() {
        let start = Instant::now();
        let evidence = CastEndEvidence::DlnaEndOfMedia;
        let mut sample = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::EndOfMedia);
        let mut pending = None;
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 4, start, |_| false).is_some());
        assert!(matches_receiver(evidence, &sample));

        for attempt_index in 0..DLNA_AUTOPLAY_MAX_ATTEMPTS {
            let generation = 5 + u64::from(attempt_index);
            let at = start + DLNA_AUTOPLAY_RETRY_DELAY * u32::from(attempt_index);
            let attempt = pending.as_mut().unwrap();
            attempt.record_outcome(&CastAdvanceOutcome::Retry(generation), at);
            sample.dlna_media_status = DlnaMediaStatus::MediaIdentityUnavailable;
            assert!(!matches_receiver(evidence, &sample));
            assert!(attempt.retain_unavailable_confirmation(&sample, at, || None));
            sample.dlna_media_status = DlnaMediaStatus::EndOfMedia;
            assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), generation,
                at + DLNA_AUTOPLAY_RETRY_DELAY, |evidence| matches_receiver(evidence, &sample)).is_some());
            assert_eq!(pending.as_ref().unwrap().attempts_left, DLNA_AUTOPLAY_MAX_ATTEMPTS - attempt_index - 1);
        }
        assert!(pending.as_ref().unwrap().finished());

        sample.dlna_media_status = DlnaMediaStatus::UnconfirmedEndOfMedia;
        assert!(!pending.as_mut().unwrap().retain_unavailable_confirmation(&sample, start, || None));
        assert!(DlnaAutoplayAttempt::observe(&mut pending, None, 7, start, |evidence| {
            matches_receiver(evidence, &sample)
        }).is_none());
    }

    #[test]
    fn dlna_confirmed_reset_has_a_finite_retry_budget_and_unknown_stop_is_not_proof() {
        let start = Instant::now();
        let mut detector = DlnaEndDetector::default();
        let playing = status(CastPhaseDto::Playing, 50.0, 51.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let unavailable = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::PositionUnavailable);
        detector.observe(&playing, Some(50.0), start);
        let stop_at = start + Duration::from_millis(1250);
        assert_eq!(detector.observe_sample(&stopped, &unavailable, stop_at), None);

        let reset = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::Unconfirmed);
        assert_eq!(detector.observe_sample(&stopped, &reset, stop_at), None);
        detector.observe(&playing, Some(50.0), start);
        let evidence = CastEndEvidence::DlnaFinished(detector.observe_sample(&stopped, &reset, stop_at).unwrap());
        let mut pending = None;
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 10, stop_at, |_| false).is_some());
        let attempt = pending.as_mut().unwrap();
        for index in 0..DLNA_AUTOPLAY_MAX_ATTEMPTS {
            attempt.record_outcome(&CastAdvanceOutcome::Retry(11 + u64::from(index)), stop_at);
        }
        assert!(attempt.finished());
        assert!(attempt.retain_unavailable_confirmation(&unavailable, stop_at, || None));
        assert!(!matches_receiver(evidence, &unavailable));
        assert!(matches_receiver(CastEndEvidence::Stopped, &unavailable));
        assert!(DlnaAutoplayAttempt::observe(&mut pending, Some(evidence), 13, stop_at, |evidence| {
            matches_receiver(evidence, &reset)
        }).is_some());
        assert!(pending.as_ref().unwrap().finished());

        let changed = CastReceiverStatus { position: Some(48.0), ..reset };
        assert!(DlnaAutoplayAttempt::observe(&mut pending, None, 13, stop_at, |evidence| {
            matches_receiver(evidence, &changed)
        }).is_none());
    }

    #[test]
    fn dlna_pending_stop_expires_when_confirmation_does_not_recover() {
        let start = Instant::now();
        let sample = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::PositionUnavailable);
        let mut attempt = DlnaAutoplayAttempt {
            evidence: CastEndEvidence::DlnaFinished(51.0), generation: 1, attempts_left: 2, retry_at: start,
        };
        assert!(attempt.retain_unavailable_confirmation(&sample, start, || None));
        assert!(!attempt.finished());
        assert!(attempt.retain_unavailable_confirmation(&sample, start + DLNA_AUTOPLAY_CONFIRMATION_GRACE, || None));
        assert!(attempt.finished());
    }

    #[test]
    fn dlna_end_can_reset_reported_position_and_duration_between_polls() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let missing = status(CastPhaseDto::Playing, 0.0, 0.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let finish = Some(60.0);

        assert_eq!(detector.observe(&playing, Some(59.0), start), None);
        assert_eq!(detector.observe(&playing, Some(59.0), start + Duration::from_millis(750)), None);
        assert_eq!(detector.observe(&missing, None, start + Duration::from_millis(1500)), None);
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(2250)), finish);
        assert_eq!(detector.observe(&stopped, Some(0.0), start + Duration::from_millis(3000)), finish);
    }

    #[test]
    fn dlna_end_can_reset_position_and_keep_the_same_duration() {
        let start = Instant::now();
        let ended_at = start + Duration::from_millis(1250);
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let mut detector = DlnaEndDetector::default();
        detector.observe(&playing, Some(59.0), start);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 60.0);
        assert_eq!(
            detector.observe(&stopped, Some(0.0), ended_at),
            Some(60.0),
        );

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
    fn dlna_manual_stop_near_end_does_not_age_into_a_natural_end() {
        let start = Instant::now();
        let tick = start + DLNA_END_POLL_INTERVAL;
        let previous = status(CastPhaseDto::Playing, 91.0, 93.0);
        let playing = status(CastPhaseDto::Playing, 92.0, 93.0);
        for position in [Some(92.0), Some(0.0), None] {
            let mut detector = DlnaEndDetector::default();
            detector.observe(&previous, Some(91.0), start);
            detector.observe(&playing, Some(92.0), tick);
            let stopped = status(CastPhaseDto::Stopped, position.unwrap_or_default(), 93.0);
            assert_eq!(detector.observe(&stopped, position, tick + Duration::from_millis(800)), None);
            assert_eq!(detector.observe(&stopped, position, tick + Duration::from_secs(2)), None);
        }
    }

    #[test]
    fn dlna_position_retained_below_duration_cannot_confirm_an_inferred_reset() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let tick = start + DLNA_END_POLL_INTERVAL;
        let end = tick + Duration::from_millis(1250);
        let previous = status(CastPhaseDto::Playing, 91.0, 93.0);
        let playing = status(CastPhaseDto::Playing, 92.0, 93.0);
        let reset = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let retained = status(CastPhaseDto::Stopped, 92.0, 93.0);
        detector.observe(&previous, Some(91.0), start);
        detector.observe(&playing, Some(92.0), tick);
        assert_eq!(detector.observe(&reset, Some(0.0), end), Some(93.0));
        assert_eq!(detector.observe(&retained, Some(92.0), end + DLNA_END_POLL_INTERVAL), None);
        assert_eq!(detector.observe(&reset, Some(0.0), end + DLNA_END_POLL_INTERVAL * 2), None);
    }

    #[test]
    fn dlna_nonzero_stop_below_duration_remains_ambiguous() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let previous = status(CastPhaseDto::Playing, 91.0, 93.0);
        let playing = status(CastPhaseDto::Playing, 92.0, 93.0);
        let paused = status(CastPhaseDto::Paused, 92.0, 93.0);
        let stopped = status(CastPhaseDto::Stopped, 92.0, 93.0);

        detector.observe(&playing, Some(92.0), start);
        assert_eq!(detector.observe(&stopped, Some(92.0), start + Duration::from_secs(2)), None);

        detector.observe(&previous, Some(91.0), start);
        detector.observe(&playing, Some(92.0), start + DLNA_END_POLL_INTERVAL);
        detector.observe(&paused, Some(92.0), start + Duration::from_millis(500));
        assert_eq!(detector.observe(&stopped, Some(92.0), start + Duration::from_secs(2)), None);

        detector.observe(&previous, Some(91.0), start);
        detector.observe(&playing, Some(92.0), start + DLNA_END_POLL_INTERVAL);
        assert_eq!(detector.observe(&stopped, Some(92.0), start + Duration::from_secs(2)), None);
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
