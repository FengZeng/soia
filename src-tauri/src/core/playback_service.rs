use super::cast_history::{CastHistory, SaveReason};
use super::state::{CastMirror, PlaybackSnapshot, PlaybackStatePublisher};
use crate::casting::CastProtocolCommand;
use crate::protocol::{
    CastPhaseDto, CastSnapshotDto, CommandEnvelopeDto, CommandResultDto, CoreErrorDto,
    PlaybackCommandDto,
};
use crate::{mpv_command_checked, AppState};
use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const COMMAND_RESULT_CACHE_CAPACITY: usize = 256;
const SNAPSHOT_UPDATE_TIMEOUT: Duration = Duration::from_secs(2);

/// The receiver currently authoritative for playback controls. This stays inside Core so clients
/// keep sending the same `PlaybackCommandDto` regardless of whether output is local or remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlaybackOutputTarget {
    LocalMpv,
    Cast { session_id: String },
}

impl PlaybackOutputTarget {
    pub(crate) fn from_cast_snapshot(snapshot: &CastSnapshotDto) -> Self {
        let Some(session_id) = snapshot.session_id.as_ref() else {
            return Self::LocalMpv;
        };
        if matches!(
            snapshot.phase,
            CastPhaseDto::Playing
                | CastPhaseDto::Paused
                | CastPhaseDto::Buffering
                | CastPhaseDto::Stopped
        ) {
            return Self::Cast {
                session_id: session_id.clone(),
            };
        }
        Self::LocalMpv
    }
}

pub(crate) struct PlaybackService {
    sender: mpsc::Sender<QueuedCommand>,
    recent_results: Mutex<VecDeque<CachedCommandResult>>,
    local_presentation_before_cast: Mutex<Option<LocalPlaybackPresentation>>,
    cast_history: CastHistory,
    commands_in_flight: super::playback_loading::CommandResultFlights,
}

struct QueuedCommand {
    command: PlaybackCommandDto,
    response: mpsc::SyncSender<Result<(), CoreErrorDto>>,
}

struct CachedCommandResult {
    client_id: String,
    command_id: String,
    result: Result<CommandResultDto, CoreErrorDto>,
}

#[derive(Clone, Copy)]
struct LocalPlaybackPresentation {
    volume: f64,
    muted: bool,
}

impl PlaybackService {
    pub(crate) fn new(mpv_player: Arc<Mutex<crate::mpv::MpvHandle>>) -> Self {
        let (sender, receiver) = mpsc::channel::<QueuedCommand>();
        std::thread::Builder::new()
            .name("soia-playback-command-queue".to_string())
            .spawn(move || {
                while let Ok(queued) = receiver.recv() {
                    let result = mpv_player
                        .lock()
                        .map_err(|error| CoreErrorDto::ExecutionFailed { message: error.to_string() })
                        .and_then(|mpv| execute_command(&mpv, queued.command));
                    let _ = queued.response.send(result);
                }
            })
            .expect("failed to start playback command queue");
        Self {
            sender,
            recent_results: Mutex::new(VecDeque::with_capacity(COMMAND_RESULT_CACHE_CAPACITY)),
            local_presentation_before_cast: Mutex::new(None),
            cast_history: Default::default(),
            commands_in_flight: Default::default(),
        }
    }

    pub(crate) fn is_navigation_command(command: &PlaybackCommandDto) -> bool {
        matches!(
            command,
            PlaybackCommandDto::Previous
                | PlaybackCommandDto::Next
                | PlaybackCommandDto::PlaySource { .. }
        )
    }

    /// Resolves the active output without exposing protocol details to Tauri or WebSocket clients.
    /// A receiver becomes authoritative only after its load completed; connecting and loading keep
    /// local mpv active so a failed handoff cannot interrupt local playback.
    pub(crate) fn current_output_target(state: &AppState) -> PlaybackOutputTarget {
        PlaybackOutputTarget::from_cast_snapshot(&state.casting_service.current_snapshot())
    }

    /// The remote receiver is only made authoritative after it accepted the media. Keep this
    /// synchronous with the existing mpv command queue so a successful handoff cannot leave
    /// both outputs playing.
    pub(crate) fn pause_local_for_cast_handoff(&self) -> Result<(), CoreErrorDto> {
        self.execute_local_queued(PlaybackCommandDto::SetPaused { paused: true })
    }

    /// Restore the receiver's final position when there is a local copy to seek.
    pub(crate) fn restore_local_after_cast(&self, state: &AppState, position: f64) -> Result<(), CoreErrorDto> {
        restore_cast_position(&state.playback_state, position, |command| self.execute_local_queued(command))
    }

    /// Replaces the presentation portion of the shared playback snapshot while a receiver owns
    /// output. The loaded source and local mpv settings remain available for restoration.
    pub(crate) fn activate_cast_output(
        &self,
        state: &AppState,
    ) -> Option<crate::protocol::PlaybackSnapshotDto> {
        let local_snapshot = state.playback_state.current();
        if let Ok(mut presentation) = self.local_presentation_before_cast.lock() {
            // Overwrite unconditionally: a previous cast that ended via error or failed disconnect
            // may have left a stale entry, and this activation's local values are the fresh truth.
            *presentation = Some(LocalPlaybackPresentation {
                volume: local_snapshot.volume,
                muted: local_snapshot.muted,
            });
        }
        self.sync_cast_output(state)
    }

    pub(crate) fn sync_cast_output(
        &self,
        state: &AppState,
    ) -> Option<crate::protocol::PlaybackSnapshotDto> {
        let (cast, position) = state.casting_service.current_snapshot_with_position();
        if !matches!(PlaybackOutputTarget::from_cast_snapshot(&cast), PlaybackOutputTarget::Cast { .. }) {
            return None;
        }
        Some(state.playback_state.update(|snapshot| {
            Self::apply_cast_presentation(snapshot, &cast, position, false);
        }))
    }

    pub(crate) fn apply_cast_presentation(
        snapshot: &mut PlaybackSnapshot,
        cast: &CastSnapshotDto,
        position: Option<f64>,
        new_media: bool,
    ) {
        if new_media || matches!(snapshot.cast_mirror, CastMirror::Returning { .. }) {
            snapshot.cast_mirror = CastMirror::Opening;
        } else if snapshot.cast_mirror == CastMirror::Inactive {
            snapshot.cast_mirror = CastMirror::Active;
        }
        // A successful handoff leaves mpv paused even when the receiver plays.
        snapshot.observe_local_pause(true);
        snapshot.is_playing = matches!(cast.phase, CastPhaseDto::Playing);
        snapshot.is_buffering = matches!(cast.phase, CastPhaseDto::Buffering);
        snapshot.download_speed_bps = 0.0;
        // Without a receiver duration, the last known duration belongs only to the current media.
        if cast.duration > 0.0 {
            snapshot.duration = cast.duration;
        } else if new_media {
            snapshot.duration = 0.0;
        }
        let position = Self::cast_timeline_position(cast, position).or(new_media.then_some(0.0));
        if let Some(position) = position {
            snapshot.position = position.max(0.0);
            snapshot.buffered_position = snapshot.position;
        }
        if cast.volume.is_finite() {
            snapshot.volume = cast.volume.clamp(0.0, 100.0);
        }
        snapshot.muted = cast.muted;
    }

    pub(crate) fn cast_timeline_position(cast: &CastSnapshotDto, position: Option<f64>) -> Option<f64> {
        // Some receivers clear the position at STOPPED while retaining the duration.
        position.filter(|position| cast.phase != CastPhaseDto::Stopped || *position > 0.0)
    }

    pub(crate) fn save_cast_progress(&self, app: &tauri::AppHandle, state: &AppState) {
        let playback = state.playback_state.current();
        self.cast_history.save(app, state, &playback, SaveReason::Flush);
    }

    pub(crate) fn poll_cast_progress(&self, app: &tauri::AppHandle, state: &AppState, snapshot: &crate::protocol::PlaybackSnapshotDto) {
        self.cast_history.save(app, state, snapshot, SaveReason::Sample);
    }

    pub(crate) fn finish_cast_output(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        position: f64,
    ) -> crate::protocol::PlaybackSnapshotDto {
        self.end_cast_output(app, state, position, true)
    }

    fn end_cast_output(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        position: f64,
        returning_to_local: bool,
    ) -> crate::protocol::PlaybackSnapshotDto {
        let interrupted = state.casting_service.current_snapshot().last_error
            .is_some_and(|error| error.code == crate::protocol::CastErrorCodeDto::MediaUnavailable);
        let local_presentation = self
            .local_presentation_before_cast
            .lock()
            .ok()
            .and_then(|mut presentation| presentation.take());
        let playback = state.playback_load_coordinator.with_mpv_event_generation(|generation| {
            state.playback_state.update(|snapshot| {
                Self::release_cast_mirror(snapshot, returning_to_local.then_some(generation), interrupted);
                snapshot.position = position.max(0.0);
                snapshot.buffered_position = snapshot.position;
                snapshot.is_playing = false;
                snapshot.is_buffering = false;
                snapshot.download_speed_bps = 0.0;
                if let Some(local_presentation) = local_presentation {
                    snapshot.volume = local_presentation.volume;
                    snapshot.muted = local_presentation.muted;
                }
            })
        });
        self.cast_history.save(app, state, &playback, SaveReason::Flush);
        playback
    }

    fn release_cast_mirror(snapshot: &mut PlaybackSnapshot, returning_generation: Option<u64>, interrupted: bool) {
        let mirror = std::mem::take(&mut snapshot.cast_mirror);
        // Stop and desktop opens retire this identity, even for the same URL.
        if returning_generation != Some(snapshot.mpv_generation) {
            snapshot.retire_local_media();
            return;
        }
        // A reserved receiver navigation cannot commit after disconnect.
        // Drop its loading flag and recover the previous file in one snapshot.
        if snapshot.source_loading {
            snapshot.source_loading = false;
            snapshot.source_loading_key = None;
        }
        match mirror {
            CastMirror::Opening => snapshot.cast_mirror = CastMirror::Returning { interrupted },
            CastMirror::Failed => {
                snapshot.source_loading_key = snapshot.playback_key.clone();
                snapshot.source_load_error = Some(super::state::cast_recovery_error(interrupted).to_owned());
            }
            _ => {}
        }
    }

    pub(crate) fn execute_local_queued(&self, command: PlaybackCommandDto) -> Result<(), CoreErrorDto> {
        let (response_sender, response_receiver) = mpsc::sync_channel(1);
        self.sender
            .send(QueuedCommand {
                command,
                response: response_sender,
            })
            .map_err(|error| CoreErrorDto::ExecutionFailed { message: error.to_string() })?;
        response_receiver
            .recv()
            .map_err(|error| CoreErrorDto::ExecutionFailed { message: error.to_string() })?
    }

    pub(crate) async fn execute(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        envelope: CommandEnvelopeDto,
    ) -> Result<CommandResultDto, CoreErrorDto> {
        self.commands_in_flight.run(&envelope.client_id, &envelope.command_id, async {
            let stamp = state.diagnostics.command(&envelope, None, state.playback_state.current().position);
            let result = self.execute_once(app, state, envelope.clone(), stamp).await;
            state.diagnostics.command_result(&envelope.client_id, &envelope.command_id, &result);
            result
        }).await
    }

    async fn execute_once(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        envelope: CommandEnvelopeDto,
        stamp: crate::diagnostics::CommandStamp,
    ) -> Result<CommandResultDto, CoreErrorDto> {
        if envelope.command_id.trim().is_empty() || envelope.client_id.trim().is_empty() {
            return Err(CoreErrorDto::InvalidCommand { message: "commandId and clientId are required".into() });
        }
        if Self::is_navigation_command(&envelope.command) {
            return Err(CoreErrorDto::InvalidCommand {
                message: "navigation commands must be dispatched through the navigation service".into(),
            });
        }
        if let Some(result) = self.cached_result(&envelope.client_id, &envelope.command_id) {
            return result;
        }
        let stop_generation = if matches!(&envelope.command, PlaybackCommandDto::Stop) {
            let (generation, cancelled) = state.playback_load_coordinator.cancel();
            state.diagnostics.cancel_pending(cancelled.generation);
            state.playback_load_coordinator.execute_if_current(generation, || {
                crate::commands::playback::publish_source_load_cancelled(app, cancelled);
                crate::commands::playback::publish_source_load_state(app, state, false, None, None);
            });
            Some(generation)
        } else {
            None
        };
        // Publish receiver controls before waiting behind a possible automatic cast load.
        let _cast_control_request = match Self::current_output_target(state) {
            PlaybackOutputTarget::Cast { session_id }
                if is_cast_playback_control_request(
                    &envelope,
                    state.playback_state.current().playback_session_id.as_deref(),
                ) => state.casting_service.begin_playback_control_request(&session_id),
            _ => None,
        };
        let _admission_lock = state.playback_command_lock.lock().await;
        if let Some(result) = self.cached_result(&envelope.client_id, &envelope.command_id) {
            return result;
        }
        if stop_generation.is_some_and(|generation| state.playback_load_coordinator.current() != generation) {
            let result = Ok(CommandResultDto {
                command_id: envelope.command_id.clone(),
                applied_snapshot_revision: state.playback_state.current().revision,
            });
            self.cache_result(&envelope.client_id, &envelope.command_id, result.clone());
            return result;
        }

        let output_target = Self::current_output_target(state);
        if matches!(output_target, PlaybackOutputTarget::Cast { .. }) {
            validate_playback_session(
                &envelope.command,
                envelope.playback_session_id.as_deref(),
                state
                    .playback_state
                    .current()
                    .playback_session_id
                    .as_deref(),
            )?;
            let result = self.execute_cast_command(app, state, &envelope);
            let result = result.await;
            self.cache_result(&envelope.client_id, &envelope.command_id, result.clone());
            return result;
        }

        validate_playback_session(
            &envelope.command,
            envelope.playback_session_id.as_deref(),
            state
                .playback_state
                .current()
                .playback_session_id
                .as_deref(),
        )?;
        validate_track_selection(&envelope.command, &state.playback_state.current())?;

        let command = envelope.command.clone();
        let selection_snapshot = state.playback_state.current();
        let selection = super::track_selection::selection_command(&command);
        if let (Some((kind, _)), Some(key)) = (selection, selection_snapshot.playback_key.as_deref()) {
            state.track_selection.cancel_restore(key, kind);
        }
        let applied = match dispatch_local_command(&state.playback_state, &command, || {
            state.diagnostics.dispatch_seek(&command, &envelope.client_id, &envelope.command_id, selection_snapshot.position, stamp);
            self.execute_local_queued(envelope.command)
        }) {
            Ok(Some((generation, snapshot))) => {
                crate::commands::playback::emit_playback_snapshot(app, &snapshot);
                // A deferred seek has no mpv restart to finish the UI's seek
                // indicator. During extraction the replacement load will do it.
                if !snapshot.source_loading && !matches!(command, PlaybackCommandDto::SetPaused { .. }) {
                    if let Some(key) = snapshot.playback_key.as_deref() {
                        crate::mpv::notify_deferred_seek(app, generation, key);
                    }
                }
                let result = Ok(CommandResultDto {
                    command_id: envelope.command_id.clone(),
                    applied_snapshot_revision: snapshot.revision,
                });
                self.cache_result(&envelope.client_id, &envelope.command_id, result.clone());
                return result;
            }
            result => result.map(|_| ()),
        };
        if applied.is_ok() {
            if let Some((kind, track_id)) = selection {
                let external_path = selection_snapshot.tracks.iter()
                    .find(|track| track.track_type == kind.mpv_type() && track.id == track_id)
                    .and_then(|track| track.external_filename.as_deref());
                let saved = external_path.map(|url| state.track_selection.external_source(
                    selection_snapshot.playback_key.as_deref().unwrap_or(""), kind, url,
                )).transpose().and_then(|source| crate::store::track_preferences::save(
                    app, &selection_snapshot, kind, track_id, source.as_deref(),
                ));
                if let Err(error) = saved {
                    log::warn!("failed to save track selection: {error}");
                }
            }
        }
        let result = applied.and_then(|()| {
                if matches!(&command, PlaybackCommandDto::SetPaused { paused: true }
                    | PlaybackCommandDto::SeekAbsolute { .. } | PlaybackCommandDto::SeekRelative { .. })
                    && selection_snapshot.playback_key.as_deref().is_some_and(crate::cast_receiver::is_receiver_key) {
                    state.cast_receiver.cancel_next();
                }
                if matches!(&command, PlaybackCommandDto::Stop) {
                    if let Some(generation) = stop_generation {
                        crate::cast_receiver::stopped_locally(app, state);
                        state.playback_load_coordinator.execute_if_current(generation, || {
                            let snapshot = state.playback_state.update(|snapshot| {
                                snapshot.retire_local_media();
                                snapshot.is_playing = false;
                                snapshot.is_buffering = false;
                                snapshot.download_speed_bps = 0.0;
                            });
                            crate::commands::playback::emit_playback_snapshot(app, &snapshot);
                        });
                    }
                    return Ok(CommandResultDto {
                        command_id: envelope.command_id.clone(),
                        applied_snapshot_revision: state.playback_state.current().revision,
                    });
                }
                let observed_snapshot = state.playback_state.current();
                if command_is_already_reflected(&command, &observed_snapshot) {
                    return Ok(CommandResultDto {
                        command_id: envelope.command_id.clone(),
                        applied_snapshot_revision: observed_snapshot.revision,
                    });
                }
                let snapshot = state
                    .playback_state
                    .wait_for_revision_after(observed_snapshot.revision, SNAPSHOT_UPDATE_TIMEOUT)
                    .ok_or_else(|| CoreErrorDto::ExecutionFailed {
                        message: "timed out waiting for mpv playback state update".into(),
                    })?;
                Ok(CommandResultDto {
                    command_id: envelope.command_id.clone(),
                    applied_snapshot_revision: snapshot.revision,
                })
            });
        self.cache_result(&envelope.client_id, &envelope.command_id, result.clone());
        result
    }

    async fn execute_cast_command(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        envelope: &CommandEnvelopeDto,
    ) -> Result<CommandResultDto, CoreErrorDto> {
        if matches!(&envelope.command, PlaybackCommandDto::Stop) {
            return self.stop_cast_output(app, state, &envelope.command_id).await;
        }
        let command = if let Some(command) = cast_playback_control(&envelope.command)? {
            command
        } else if let PlaybackCommandDto::SetVolume { volume } = &envelope.command {
            if !volume.is_finite() {
                return Err(CoreErrorDto::InvalidCommand {
                    message: "volume must be finite".into(),
                });
            }
            CastProtocolCommand::SetVolume { volume: *volume }
        } else {
            return Err(CoreErrorDto::InvalidCommand {
                message: "this control is not supported by the active cast output".into(),
            });
        };
        let seek = matches!(command, CastProtocolCommand::SeekAbsolute { .. } | CastProtocolCommand::SeekRelative { .. });
        let previous = state.playback_state.current();
        if let Err(error) = state.casting_service.command(command).await {
            // A failed control relinquishes the receiver, just like a failed poll.
            if let Err(restore) = self.restore_local_after_cast(state, previous.position) {
                log::warn!("Could not restore local playback after cast control failed: {restore:?}");
            }
            let snapshot = self.finish_cast_output(app, state, previous.position);
            crate::commands::playback::emit_playback_snapshot(app, &snapshot);
            crate::commands::casting::emit_cast_snapshot(app, &state.casting_service.current_snapshot());
            return Err(casting_error(error));
        }
        let snapshot = self.sync_cast_output(state).ok_or_else(|| CoreErrorDto::ExecutionFailed {
            message: "cast output ended before the command completed".to_string(),
        })?;
        self.cast_history.save(app, state, &snapshot, if seek { SaveReason::Seek } else { SaveReason::Sample });
        Ok(CommandResultDto {
            command_id: envelope.command_id.clone(),
            applied_snapshot_revision: snapshot.revision,
        })
    }

    async fn stop_cast_output(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        command_id: &str,
    ) -> Result<CommandResultDto, CoreErrorDto> {
        let last_position = state.playback_state.current().position;
        let _ = state.casting_service.refresh_status().await;
        let (cast, position) = state.casting_service.current_snapshot_with_position();
        let position = Self::cast_timeline_position(&cast, position).unwrap_or(last_position);
        if let Err(error) = state.casting_service.command(CastProtocolCommand::Stop).await {
            log::debug!("casting: remote stop from playback command failed: {}", error.message);
        }
        let disconnected = state.casting_service.disconnect().await;
        let restored = self.restore_local_after_cast(state, position);
        let snapshot = self.end_cast_output(app, state, position, false);
        if disconnected.is_err() || restored.is_err() {
            crate::commands::playback::emit_playback_snapshot(app, &snapshot);
            crate::commands::casting::emit_cast_snapshot(app, &state.casting_service.current_snapshot());
        }
        disconnected.map_err(casting_error)?;
        restored?;
        Ok(CommandResultDto {
            command_id: command_id.to_string(),
            applied_snapshot_revision: snapshot.revision,
        })
    }

    fn cached_result(&self, client_id: &str, command_id: &str) -> Option<Result<CommandResultDto, CoreErrorDto>> {
        self.recent_results
            .lock()
            .ok()?
            .iter()
            .find(|entry| entry.client_id == client_id && entry.command_id == command_id)
            .map(|entry| entry.result.clone())
    }

    fn cache_result(
        &self,
        client_id: &str,
        command_id: &str,
        result: Result<CommandResultDto, CoreErrorDto>,
    ) {
        let Ok(mut cache) = self.recent_results.lock() else {
            return;
        };
        if cache.len() == COMMAND_RESULT_CACHE_CAPACITY {
            cache.pop_front();
        }
        cache.push_back(CachedCommandResult {
            client_id: client_id.to_string(),
            command_id: command_id.to_string(),
            result,
        });
    }
}

fn restore_cast_position(
    playback: &PlaybackStatePublisher, position: f64,
    mut dispatch: impl FnMut(PlaybackCommandDto) -> Result<(), CoreErrorDto>,
) -> Result<(), CoreErrorDto> {
    if !playback.needs_cast_restore(position) { return Ok(()); }
    // The restore seek may itself be denied. Record the local pause before
    // dispatch, and avoid commanding an idle mirror if it already expired.
    playback.observe_local_pause(true);
    let seek = PlaybackCommandDto::SeekAbsolute { position };
    if dispatch_local_command(playback, &seek, || dispatch(seek.clone()))?.is_none() {
        dispatch(PlaybackCommandDto::SetPaused { paused: true })?;
    }
    Ok(())
}

fn validate_seek(command: &PlaybackCommandDto) -> Result<(), CoreErrorDto> {
    match command {
        PlaybackCommandDto::SeekAbsolute { position } if !position.is_finite() || *position < 0.0 =>
            Err(CoreErrorDto::InvalidCommand { message: "seek position must be a non-negative finite number".into() }),
        PlaybackCommandDto::SeekRelative { seconds } if !(-600.0..=600.0).contains(seconds) =>
            Err(CoreErrorDto::InvalidCommand { message: "relative seek must be finite and within 600 seconds".into() }),
        _ => Ok(()),
    }
}

fn dispatch_local_command(
    playback: &PlaybackStatePublisher,
    command: &PlaybackCommandDto,
    dispatch: impl FnOnce() -> Result<(), CoreErrorDto>,
) -> Result<Option<(u64, crate::protocol::PlaybackSnapshotDto)>, CoreErrorDto> {
    validate_seek(command)?;
    match *command {
        PlaybackCommandDto::SetPaused { paused } => {
            if let Some((generation, snapshot)) = playback.set_refresh_paused(paused) {
                // Before extraction starts a denied video may still have audio
                // in its cache. Pause it, but never restart a retired entry.
                if paused && !snapshot.source_loading {
                    let _ = dispatch();
                }
                return Ok(Some((generation, snapshot)));
            }
            dispatch()?;
            playback.observe_local_pause(paused);
            // A denial may have arrived while mpv was handling this command.
            Ok(playback.set_refresh_paused(paused))
        }
        PlaybackCommandDto::SeekAbsolute { position } => playback.dispatch_local_seek(|_| position, dispatch),
        PlaybackCommandDto::SeekRelative { seconds } => playback.dispatch_local_seek(|base| base + seconds, dispatch),
        _ => dispatch().map(|()| None),
    }
}

fn cast_playback_control(command: &PlaybackCommandDto) -> Result<Option<CastProtocolCommand>, CoreErrorDto> {
    validate_seek(command)?;
    let command = match command {
        PlaybackCommandDto::SetPaused { paused: true } => CastProtocolCommand::Pause,
        PlaybackCommandDto::SetPaused { paused: false } => CastProtocolCommand::Play,
        PlaybackCommandDto::SeekAbsolute { position } => CastProtocolCommand::SeekAbsolute { position: *position },
        PlaybackCommandDto::SeekRelative { seconds } => CastProtocolCommand::SeekRelative { seconds: *seconds },
        _ => return Ok(None),
    };
    Ok(Some(command))
}

fn is_cast_playback_control_request(
    envelope: &CommandEnvelopeDto,
    current_playback_session_id: Option<&str>,
) -> bool {
    matches!(cast_playback_control(&envelope.command), Ok(Some(_)))
        && validate_playback_session(
            &envelope.command,
            envelope.playback_session_id.as_deref(),
            current_playback_session_id,
        ).is_ok()
}

fn command_requires_playback_session(command: &PlaybackCommandDto) -> bool {
    matches!(
        command,
        PlaybackCommandDto::SeekAbsolute { .. }
            | PlaybackCommandDto::SeekRelative { .. }
            | PlaybackCommandDto::SelectAudioTrack { .. }
            | PlaybackCommandDto::SelectSubtitleTrack { .. }
            | PlaybackCommandDto::DisableSubtitles
    )
}

fn casting_error(error: crate::protocol::CastErrorDto) -> CoreErrorDto {
    CoreErrorDto::ExecutionFailed {
        message: error.message,
    }
}

fn validate_track_selection(
    command: &PlaybackCommandDto,
    snapshot: &crate::protocol::PlaybackSnapshotDto,
) -> Result<(), CoreErrorDto> {
    let (track_id, expected_type) = match command {
        PlaybackCommandDto::SelectAudioTrack { track_id } => (*track_id, "audio"),
        PlaybackCommandDto::SelectSubtitleTrack { track_id } => (*track_id, "sub"),
        _ => return Ok(()),
    };
    if track_id <= 0 {
        return Err(CoreErrorDto::InvalidCommand {
            message: "trackId must be a positive integer".into(),
        });
    }
    if snapshot
        .tracks
        .iter()
        .any(|track| track.id == track_id && track.track_type == expected_type)
    {
        return Ok(());
    }
    Err(CoreErrorDto::InvalidCommand {
        message: format!(
            "{expected_type} track {track_id} is not available for the current media"
        ),
    })
}

fn validate_playback_session(
    command: &PlaybackCommandDto,
    requested_playback_session_id: Option<&str>,
    current_playback_session_id: Option<&str>,
) -> Result<(), CoreErrorDto> {
    if !command_requires_playback_session(command)
        || requested_playback_session_id == current_playback_session_id
    {
        return Ok(());
    }

    Err(CoreErrorDto::StalePlaybackSession {
        message: "playback session has changed".to_string(),
        requested_playback_session_id: requested_playback_session_id.map(str::to_string),
        current_playback_session_id: current_playback_session_id.map(str::to_string),
    })
}

fn command_is_already_reflected(command: &PlaybackCommandDto, snapshot: &crate::protocol::PlaybackSnapshotDto) -> bool {
    match command {
        PlaybackCommandDto::SetPaused { paused } => snapshot.is_playing == !paused,
        PlaybackCommandDto::SeekAbsolute { position } => {
            (snapshot.position - position).abs() < 0.25
        }
        PlaybackCommandDto::SetVolume { volume } => (snapshot.volume - volume.clamp(0.0, 130.0)).abs() < 0.25,
        PlaybackCommandDto::SetMuted { muted } => snapshot.muted == *muted,
        PlaybackCommandDto::SetSpeed { speed } => (snapshot.speed - speed).abs() < 0.001,
        PlaybackCommandDto::SelectAudioTrack { track_id } => snapshot
            .tracks
            .iter()
            .any(|track| track.track_type == "audio" && track.id == *track_id && track.selected),
        PlaybackCommandDto::SelectSubtitleTrack { track_id } => snapshot
            .tracks
            .iter()
            .any(|track| track.track_type == "sub" && track.id == *track_id && track.selected),
        PlaybackCommandDto::DisableSubtitles => !snapshot
            .tracks
            .iter()
            .any(|track| track.track_type == "sub" && track.selected),
        PlaybackCommandDto::SeekRelative { .. }
        | PlaybackCommandDto::Stop
        | PlaybackCommandDto::Previous
        | PlaybackCommandDto::Next
        | PlaybackCommandDto::PlaySource { .. } => false,
    }
}

fn execute_command(
    mpv: &crate::mpv::MpvHandle,
    command: PlaybackCommandDto,
) -> Result<(), CoreErrorDto> {
    let command_error = |error: String| CoreErrorDto::ExecutionFailed { message: error };
    validate_seek(&command)?;
    match command {
        PlaybackCommandDto::SetPaused { paused } => {
            if !paused && mpv.eof_reached() {
                mpv_command_checked(mpv, &["seek", "0", "absolute", "exact"]).map_err(command_error)?;
            }
            mpv_command_checked(mpv, &["set", "pause", if paused { "yes" } else { "no" }]).map_err(command_error)
        }
        PlaybackCommandDto::SeekAbsolute { position } => {
            let position = position.to_string();
            mpv_command_checked(mpv, &["seek", &position, "absolute"]).map_err(command_error)?;
            if mpv.eof_reached() {
                mpv_command_checked(mpv, &["set", "pause", "no"]).map_err(command_error)?;
            }
            Ok(())
        }
        PlaybackCommandDto::SeekRelative { seconds } => {
            let seconds = seconds.to_string();
            mpv_command_checked(mpv, &["seek", &seconds, "relative"]).map_err(command_error)
        }
        PlaybackCommandDto::SetVolume { volume } => {
            if !volume.is_finite() {
                return Err(CoreErrorDto::InvalidCommand { message: "volume must be finite".into() });
            }
            let volume = volume.clamp(0.0, 130.0).to_string();
            mpv_command_checked(mpv, &["set", "volume", &volume]).map_err(command_error)
        }
        PlaybackCommandDto::SetMuted { muted } => {
            mpv_command_checked(mpv, &["set", "mute", if muted { "yes" } else { "no" }]).map_err(command_error)
        }
        PlaybackCommandDto::SetSpeed { speed } => {
            if !speed.is_finite() || !(0.01..=100.0).contains(&speed) {
                return Err(CoreErrorDto::InvalidCommand { message: "playback speed must be finite and between 0.01 and 100".into() });
            }
            let speed = speed.to_string();
            mpv_command_checked(mpv, &["set", "speed", &speed]).map_err(command_error)
        }
        PlaybackCommandDto::SelectAudioTrack { track_id } => {
            let track_id = track_id.to_string();
            mpv_command_checked(mpv, &["set", "aid", &track_id]).map_err(command_error)
        }
        PlaybackCommandDto::SelectSubtitleTrack { track_id } => {
            let track_id = track_id.to_string();
            mpv_command_checked(mpv, &["set", "sid", &track_id]).map_err(command_error)
        }
        PlaybackCommandDto::DisableSubtitles => {
            mpv_command_checked(mpv, &["set", "sid", "no"]).map_err(command_error)
        }
        PlaybackCommandDto::Stop => mpv_command_checked(mpv, &["stop"]).map_err(command_error),
        PlaybackCommandDto::Previous | PlaybackCommandDto::Next | PlaybackCommandDto::PlaySource { .. } => {
            Err(CoreErrorDto::InvalidCommand {
                message: "navigation commands must be handled by the navigation service".into(),
            })
        }
    }
}

#[cfg(test)]
mod playback_session_tests {
    use super::{
        cast_playback_control, is_cast_playback_control_request, validate_playback_session, CastMirror,
        validate_track_selection, PlaybackOutputTarget, PlaybackService, PlaybackSnapshot,
    };
    use crate::casting::CastProtocolCommand;
    use crate::core::state::{PlaybackStatePublisher, YoutubePlayback};
    use crate::protocol::{
        CastPhaseDto, CastSnapshotDto, CommandEnvelopeDto, CoreErrorDto, MediaTrackDto, PlaybackCommandDto,
        PlaybackSnapshotDto,
    };

    fn youtube_session() -> (PlaybackStatePublisher, crate::ytdlp::ResolvedMedia) {
        let playback = PlaybackStatePublisher::new();
        let media = crate::ytdlp::youtube_test_media("https://example.org/v", "https://example.org/a", false);
        let attempt = media.retry.as_ref().unwrap().youtube_attempt().unwrap();
        playback.update(|snapshot| {
            snapshot.mpv_generation = 7;
            snapshot.set_source("https://youtu.be/X0-3a2B_yZ1", None);
            snapshot.youtube = Some(YoutubePlayback::new(attempt, true));
            snapshot.position = 15.0;
            snapshot.duration = 180.0;
            snapshot.is_playing = true;
        });
        (playback, media)
    }

    #[test]
    fn youtube_paused_seeks_after_false_eof_use_the_requested_timeline() {
        use PlaybackCommandDto::{SeekAbsolute, SeekRelative};
        let (playback, media) = youtube_session();
        playback.observe_local_pause(true);
        media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
        // The gateway may know about the denial before the event loop sees EOF.
        let seek = |command| super::dispatch_local_command(&playback, &command, || panic!("expired mpv entry"));
        let (generation, absolute) = seek(SeekAbsolute { position: 90.0 }).unwrap().unwrap();
        assert_eq!((generation, absolute.position, absolute.buffered_position), (7, 90.0, 90.0));
        playback.update(|snapshot| snapshot.set_youtube_refresh(Some(7)));
        let (_, back) = seek(SeekRelative { seconds: -5.0 }).unwrap().unwrap();
        assert_eq!((back.position, back.buffered_position), (85.0, 85.0));
        assert!(back.revision > absolute.revision && !back.is_playing && !back.source_loading);
        for invalid in [
            SeekAbsolute { position: -1.0 }, SeekAbsolute { position: f64::NAN },
            SeekRelative { seconds: 601.0 }, SeekRelative { seconds: f64::INFINITY },
        ] {
            assert!(matches!(seek(invalid), Err(CoreErrorDto::InvalidCommand { .. })));
        }
        assert_eq!(playback.youtube_controls(7).unwrap().seek_target, Some(85.0));
        for (seconds, expected) in [(10.0, 95.0), (600.0, 180.0), (-600.0, 0.0)] {
            let (_, moved) = seek(SeekRelative { seconds }).unwrap().unwrap();
            assert_eq!((moved.position, moved.buffered_position), (expected, expected));
        }
        assert_eq!(playback.set_refresh_paused(false).unwrap().1.position, 0.0);
    }

    #[test]
    fn youtube_denial_racing_a_seek_preserves_target_and_pauses_remaining_audio() {
        use PlaybackCommandDto::{SeekAbsolute, SetPaused};
        let (playback, media) = youtube_session();
        let (_, waiting) = super::dispatch_local_command(&playback, &SeekAbsolute { position: 64.0 }, || {
            media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
            Err(CoreErrorDto::ExecutionFailed { message: "file ended".into() })
        }).unwrap().unwrap();
        assert_eq!(waiting.position, 64.0);
        let mut sent_pause = false;
        let (_, paused) = super::dispatch_local_command(&playback, &SetPaused { paused: true }, || {
            sent_pause = true;
            Ok(())
        }).unwrap().unwrap();
        assert!(sent_pause && !paused.is_playing);
        let no_mpv = || panic!("command sent to retired mpv entry");
        let (_, playing) = super::dispatch_local_command(&playback, &SetPaused { paused: false }, no_mpv).unwrap().unwrap();
        assert!(playing.is_playing && playing.position == 64.0);
        playback.update(|snapshot| snapshot.source_loading = true);
        let (_, paused) = super::dispatch_local_command(&playback, &SetPaused { paused: true }, no_mpv).unwrap().unwrap();
        assert!(!paused.is_playing && paused.position == 64.0);
    }

    #[test]
    fn youtube_healthy_or_rejected_seek_does_not_rewind_a_later_refresh() {
        use PlaybackCommandDto::{SeekAbsolute, SeekRelative};
        let (playback, media) = youtube_session();
        let result = super::dispatch_local_command(&playback, &SeekRelative { seconds: 5.0 }, || Ok(()));
        assert!(result.unwrap().is_none());
        playback.finish_youtube_seek(6, 20.0);
        playback.finish_youtube_seek(7, 18.0);
        assert_eq!(playback.youtube_controls(7).unwrap().seek_target, Some(20.0));
        playback.finish_youtube_seek(7, 20.0);
        playback.update(|snapshot| snapshot.position = 63.5);
        let failed = super::dispatch_local_command(&playback, &SeekAbsolute { position: 90.0 }, || {
            Err(CoreErrorDto::ExecutionFailed { message: "seek failed".into() })
        });
        assert!(failed.is_err());
        media.streams[1].resolver_track.as_ref().unwrap().final_status(410);
        let current = playback.update(|snapshot| snapshot.set_youtube_refresh(Some(7)));
        assert_eq!(current.position, 63.5);
        assert!(playback.youtube_controls(7).unwrap().seek_target.is_none());
    }

    #[test]
    fn youtube_denied_during_cast_or_restore_keeps_receiver_position_paused() {
        for denied_while_casting in [false, true] {
            let (playback, media) = youtube_session();
            let cast = CastSnapshotDto { phase: CastPhaseDto::Playing, duration: 180.0, ..Default::default() };
            let deny = || media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
            let handoff = playback.update(|snapshot| {
                PlaybackService::apply_cast_presentation(snapshot, &cast, Some(42.0), false);
            });
            assert!(handoff.is_playing && !playback.youtube_controls(7).unwrap().auto_play);
            if denied_while_casting {
                deny();
                let playing = playback.update(|snapshot| snapshot.set_youtube_refresh(Some(7)));
                assert!(playing.is_playing && !playing.source_loading);
                assert_eq!(playing.position, 42.0);
            }
            playback.update(|snapshot| PlaybackService::apply_cast_presentation(snapshot, &cast, Some(91.5), false));
            let mut dispatched = Vec::new();
            super::restore_cast_position(&playback, 91.5, |command| {
                assert!(!denied_while_casting, "command sent to retired mirror");
                if matches!(command, PlaybackCommandDto::SeekAbsolute { .. }) {
                    let controls = playback.youtube_controls(7).unwrap();
                    assert!(!controls.auto_play);
                    assert_eq!(controls.seek_target, Some(91.5));
                    deny();
                }
                dispatched.push(command);
                Ok(())
            }).unwrap();
            assert_eq!(dispatched.len(), if denied_while_casting { 0 } else { 2 });
            let local = playback.update(|snapshot| {
                PlaybackService::release_cast_mirror(snapshot, Some(7), false);
                snapshot.set_youtube_refresh(Some(7));
            });
            assert!(!local.is_playing && !local.source_loading);
            assert_eq!((local.position, local.buffered_position), (91.5, 91.5));
            assert!(!playback.youtube_controls(7).unwrap().auto_play);
            let (_, resumed) = playback.set_refresh_paused(false).unwrap();
            assert!(resumed.is_playing && resumed.position == 91.5);
        }
    }

    #[test]
    fn failed_cast_mirror_keeps_receiver_progress_until_local_retry_is_needed() {
        let publisher = crate::core::state::PlaybackStatePublisher::new();
        let cast = CastSnapshotDto {
            phase: CastPhaseDto::Playing, position: 12.0, duration: 180.0,
            ..Default::default()
        };
        publisher.update(|snapshot| {
            snapshot.set_source("part-4", None);
            snapshot.mpv_generation = 4;
        });
        // A local error follows the normal open-error path.
        assert_eq!(publisher.observe_cast_mirror(4, "part-4", true), CastMirror::Inactive);
        publisher.update(|snapshot| PlaybackService::apply_cast_presentation(snapshot, &cast, Some(12.0), true));
        assert_eq!(publisher.observe_cast_mirror(3, "part-4", true), CastMirror::Inactive);
        assert_eq!(publisher.observe_cast_mirror(4, "part-3", true), CastMirror::Inactive);
        assert!(publisher.needs_cast_restore(12.0));
        assert_eq!(publisher.observe_cast_mirror(4, "part-4", true), CastMirror::Opening);
        let playing = publisher.update(|snapshot| {
            PlaybackService::apply_cast_presentation(snapshot, &cast, Some(32.0), false);
        });
        assert!(playing.is_playing && playing.source_load_error.is_none());
        assert_eq!(playing.position, 32.0);
        assert!(!publisher.needs_cast_restore(32.0));
        let returned = publisher.update(|snapshot| PlaybackService::release_cast_mirror(snapshot, Some(4), true));
        assert_eq!(returned.source_loading_key.as_deref(), Some("part-4"));
        assert!(returned.source_load_error.unwrap().contains("cast stream was interrupted"));
        assert_eq!(returned.position, 32.0);
        assert_eq!(publisher.observe_cast_mirror(4, "part-4", true), CastMirror::Inactive);
    }

    #[test]
    fn disconnect_during_cast_navigation_recovers_the_original_mirror_in_either_error_order() {
        use crate::core::playback_loading::PlaybackLoadCoordinator;
        use crate::core::state::PlaybackStatePublisher;
        for failed_first in [false, true] {
            let coordinator = PlaybackLoadCoordinator::new();
            let publisher = PlaybackStatePublisher::new();
            let original = coordinator.begin_target("part-4".into());
            publisher.update(|snapshot| {
                snapshot.set_source("part-4", None);
                snapshot.mpv_generation = original;
                PlaybackService::apply_cast_presentation(snapshot, &Default::default(), Some(12.0), true);
            });
            if failed_first {
                assert_eq!(publisher.observe_cast_mirror(original, "part-4", true), CastMirror::Opening);
            }
            let (next, _) = coordinator.begin_navigation_if_not_cancelled(0, true).unwrap();
            publisher.update(|snapshot| {
                snapshot.source_loading = true;
                snapshot.source_loading_key = Some("part-5".into());
            });
            coordinator.reset_direction_target(Some("part-4".into()));
            let returned = coordinator.with_mpv_event_generation(|generation| {
                publisher.update(|snapshot| PlaybackService::release_cast_mirror(snapshot, Some(generation), false))
            });
            assert_eq!(returned.playback_key.as_deref(), Some("part-4"));
            assert!(!returned.source_loading);
            assert_eq!(returned.position, 12.0);
            assert_eq!(coordinator.current(), next);
            if failed_first {
                assert_eq!(returned.source_loading_key.as_deref(), Some("part-4"));
                assert!(returned.source_load_error.unwrap().contains("Casting ended"));
            } else {
                assert!(returned.source_loading_key.is_none() && returned.source_load_error.is_none());
                let mirror = publisher.observe_cast_mirror(original, "part-4", true);
                assert_eq!(mirror, CastMirror::Returning { interrupted: false });
                assert!(coordinator.execute_if_mpv_current(original, || ()).is_some());
            }
        }
    }

    #[test]
    fn cast_mirror_opening_when_receiver_ends_keeps_the_reason_for_late_mpv_errors() {
        for interrupted in [false, true] {
            let publisher = crate::core::state::PlaybackStatePublisher::new();
            publisher.update(|snapshot| {
                snapshot.set_source("part-4", None);
                snapshot.mpv_generation = 4;
                PlaybackService::apply_cast_presentation(snapshot, &Default::default(), None, true);
            });
            assert!(!publisher.needs_cast_restore(0.0));
            assert!(publisher.needs_cast_restore(12.0));
            let returned = publisher.update(|snapshot| PlaybackService::release_cast_mirror(snapshot, Some(4), interrupted));
            assert!(returned.source_load_error.is_none());
            assert_eq!(publisher.observe_cast_mirror(3, "part-4", true), CastMirror::Inactive);
            assert_eq!(publisher.observe_cast_mirror(4, "part-4", true), CastMirror::Returning { interrupted });
            // A subsequent local load at this same key has its normal errors.
            publisher.update(|snapshot| snapshot.mpv_generation = 5);
            assert_eq!(publisher.observe_cast_mirror(5, "part-4", true), CastMirror::Inactive);
        }
    }

    #[test]
    fn recovered_replaced_or_stopped_cast_mirrors_do_not_leave_a_retry() {
        for case in ["loaded", "next", "stop", "loading", "return"] {
            let publisher = crate::core::state::PlaybackStatePublisher::new();
            publisher.update(|snapshot| {
                snapshot.set_source("part-4", None);
                snapshot.mpv_generation = 4;
                PlaybackService::apply_cast_presentation(snapshot, &Default::default(), None, true);
            });
            assert_eq!(publisher.observe_cast_mirror(4, "part-4", true), CastMirror::Opening);
            if case == "loaded" {
                assert_eq!(publisher.observe_cast_mirror(4, "part-4", false), CastMirror::Failed);
            }
            let returned = publisher.update(|snapshot| {
                if case == "next" {
                    snapshot.set_source("part-5", None);
                    PlaybackService::apply_cast_presentation(snapshot, &Default::default(), None, true);
                }
                snapshot.source_loading = case == "loading";
                let returning = match case { "stop" => None, "loading" => Some(5), _ => Some(4) };
                PlaybackService::release_cast_mirror(snapshot, returning, false);
            });
            assert_eq!(returned.source_load_error.is_some(), case == "return", "{case}");
            assert!(publisher.needs_cast_restore(32.0));
        }
    }

    #[test]
    fn cast_navigation_clears_the_previous_media_duration() {
        let mut snapshot = PlaybackSnapshot {
            position: 90.0,
            buffered_position: 90.0,
            duration: 90.0,
            ..Default::default()
        };
        let cast = CastSnapshotDto {
            phase: CastPhaseDto::Playing,
            ..Default::default()
        };

        PlaybackService::apply_cast_presentation(&mut snapshot, &cast, None, true);
        assert!(snapshot.is_playing);
        assert_eq!(snapshot.duration, 0.0);
        assert_eq!(snapshot.position, 0.0);
        assert_eq!(snapshot.buffered_position, 0.0);

        PlaybackService::apply_cast_presentation(&mut snapshot, &cast, Some(3.0), false);
        assert_eq!(snapshot.duration, 0.0);
        assert_eq!(snapshot.position, 3.0);
        assert_eq!(snapshot.buffered_position, 3.0);
    }

    #[test]
    fn cast_stop_without_a_timeline_keeps_the_last_known_position() {
        let mut snapshot = PlaybackSnapshot {
            position: 42.0,
            buffered_position: 42.0,
            duration: 60.0,
            is_playing: true,
            ..Default::default()
        };
        let cast = CastSnapshotDto {
            phase: CastPhaseDto::Stopped,
            ..Default::default()
        };

        PlaybackService::apply_cast_presentation(&mut snapshot, &cast, Some(0.0), false);
        assert!(!snapshot.is_playing);
        assert_eq!(snapshot.duration, 60.0);
        assert_eq!(snapshot.position, 42.0);
        assert_eq!(snapshot.buffered_position, 42.0);
    }

    #[test]
    fn cast_progress_distinguishes_unknown_position_from_zero() {
        let mut snapshot = PlaybackSnapshot {
            position: 42.0,
            buffered_position: 42.0,
            duration: 60.0,
            ..Default::default()
        };
        let cast = CastSnapshotDto {
            phase: CastPhaseDto::Playing,
            ..Default::default()
        };

        PlaybackService::apply_cast_presentation(&mut snapshot, &cast, None, false);
        assert!(snapshot.is_playing);
        assert_eq!(snapshot.position, 42.0);
        assert_eq!(snapshot.buffered_position, 42.0);

        PlaybackService::apply_cast_presentation(&mut snapshot, &cast, Some(0.0), false);
        assert_eq!(snapshot.position, 0.0);
        assert_eq!(snapshot.buffered_position, 0.0);
    }

    #[test]
    fn accepts_seek_for_current_playback_session() {
        let result = validate_playback_session(
            &PlaybackCommandDto::SeekAbsolute { position: 42.0 },
            Some("session-b"),
            Some("session-b"),
        );

        assert!(result.is_ok());
    }

    #[test]
    fn rejects_delayed_seek_for_replaced_playback_session() {
        let result = validate_playback_session(
            &PlaybackCommandDto::SeekRelative { seconds: 5.0 },
            Some("session-a"),
            Some("session-b"),
        );

        match result {
            Err(CoreErrorDto::StalePlaybackSession {
                message,
                requested_playback_session_id,
                current_playback_session_id,
            }) => {
                assert_eq!(message, "playback session has changed");
                assert_eq!(requested_playback_session_id.as_deref(), Some("session-a"));
                assert_eq!(current_playback_session_id.as_deref(), Some("session-b"));
            }
            _ => panic!("expected stale playback session error"),
        }
    }

    #[test]
    fn rejects_seek_without_session_after_media_is_loaded() {
        let result = validate_playback_session(
            &PlaybackCommandDto::SeekAbsolute { position: 42.0 },
            None,
            Some("session-b"),
        );

        assert!(matches!(
            result,
            Err(CoreErrorDto::StalePlaybackSession { .. })
        ));
    }

    #[test]
    fn valid_cast_controls_announce_intent_and_route_to_the_receiver() {
        for (command, requested_session, current_session, expected) in [
            (PlaybackCommandDto::SetPaused { paused: true }, None, Some("current"), CastProtocolCommand::Pause),
            (PlaybackCommandDto::SetPaused { paused: false }, Some("previous"), Some("current"), CastProtocolCommand::Play),
            (
                PlaybackCommandDto::SeekAbsolute { position: 42.0 },
                Some("current"),
                Some("current"),
                CastProtocolCommand::SeekAbsolute { position: 42.0 },
            ),
            (
                PlaybackCommandDto::SeekRelative { seconds: -15.0 },
                None,
                None,
                CastProtocolCommand::SeekRelative { seconds: -15.0 },
            ),
        ] {
            let envelope = CommandEnvelopeDto {
                command_id: "command".to_string(),
                client_id: "client".to_string(),
                playback_session_id: requested_session.map(str::to_string),
                command,
            };
            assert!(is_cast_playback_control_request(&envelope, current_session));
            assert_eq!(cast_playback_control(&envelope.command).unwrap(), Some(expected));
        }
    }

    #[test]
    fn invalid_or_stale_cast_seeks_do_not_announce_intent() {
        for (command, requested_session, current_session) in [
            (PlaybackCommandDto::SeekAbsolute { position: 42.0 }, Some("previous"), Some("current")),
            (PlaybackCommandDto::SeekAbsolute { position: 42.0 }, None, Some("current")),
            (PlaybackCommandDto::SeekAbsolute { position: -1.0 }, Some("current"), Some("current")),
            (PlaybackCommandDto::SeekAbsolute { position: f64::NAN }, Some("current"), Some("current")),
            (PlaybackCommandDto::SeekRelative { seconds: 601.0 }, Some("current"), Some("current")),
            (PlaybackCommandDto::SetVolume { volume: 50.0 }, Some("current"), Some("current")),
        ] {
            let envelope = CommandEnvelopeDto {
                command_id: "command".to_string(),
                client_id: "client".to_string(),
                playback_session_id: requested_session.map(str::to_string),
                command,
            };
            assert!(!is_cast_playback_control_request(&envelope, current_session));
        }
    }

    #[test]
    fn does_not_require_session_for_last_write_wins_controls() {
        let result = validate_playback_session(
            &PlaybackCommandDto::SetVolume { volume: 80.0 },
            Some("session-a"),
            Some("session-b"),
        );

        assert!(result.is_ok());
    }

    #[test]
    fn rejects_track_selection_for_replaced_playback_session() {
        let result = validate_playback_session(
            &PlaybackCommandDto::SelectAudioTrack { track_id: 1 },
            Some("session-a"),
            Some("session-b"),
        );

        assert!(matches!(
            result,
            Err(CoreErrorDto::StalePlaybackSession { .. })
        ));
    }

    #[test]
    fn rejects_track_selection_without_a_playback_session() {
        let result = validate_playback_session(
            &PlaybackCommandDto::SelectSubtitleTrack { track_id: 1 },
            None,
            Some("session-b"),
        );

        assert!(matches!(
            result,
            Err(CoreErrorDto::StalePlaybackSession { .. })
        ));
    }

    #[test]
    fn rejects_track_selection_when_only_the_wrong_track_type_has_the_id() {
        let snapshot = PlaybackSnapshotDto {
            tracks: vec![MediaTrackDto {
                id: 4,
                track_type: "sub".to_string(),
                ..MediaTrackDto::default()
            }],
            ..PlaybackSnapshotDto::default()
        };

        let result = validate_track_selection(
            &PlaybackCommandDto::SelectAudioTrack { track_id: 4 },
            &snapshot,
        );

        assert!(matches!(result, Err(CoreErrorDto::InvalidCommand { .. })));
    }

    #[test]
    fn accepts_duplicate_track_ids_when_the_requested_type_exists() {
        let snapshot = PlaybackSnapshotDto {
            tracks: vec![
                MediaTrackDto {
                    id: 1,
                    track_type: "video".to_string(),
                    ..MediaTrackDto::default()
                },
                MediaTrackDto {
                    id: 1,
                    track_type: "audio".to_string(),
                    ..MediaTrackDto::default()
                },
                MediaTrackDto {
                    id: 1,
                    track_type: "sub".to_string(),
                    ..MediaTrackDto::default()
                },
            ],
            ..PlaybackSnapshotDto::default()
        };

        assert!(validate_track_selection(
            &PlaybackCommandDto::SelectAudioTrack { track_id: 1 },
            &snapshot,
        )
        .is_ok());
        assert!(validate_track_selection(
            &PlaybackCommandDto::SelectSubtitleTrack { track_id: 1 },
            &snapshot,
        )
        .is_ok());
    }

    #[test]
    fn accepts_available_track_of_the_requested_type() {
        let snapshot = PlaybackSnapshotDto {
            tracks: vec![MediaTrackDto {
                id: 4,
                track_type: "sub".to_string(),
                ..MediaTrackDto::default()
            }],
            ..PlaybackSnapshotDto::default()
        };

        assert!(validate_track_selection(
            &PlaybackCommandDto::SelectSubtitleTrack { track_id: 4 },
            &snapshot,
        )
        .is_ok());
    }

    #[test]
    fn rejects_a_track_that_is_not_in_the_current_snapshot() {
        let result = validate_track_selection(
            &PlaybackCommandDto::SelectSubtitleTrack { track_id: 99 },
            &PlaybackSnapshotDto::default(),
        );

        assert!(matches!(result, Err(CoreErrorDto::InvalidCommand { .. })));
    }

    #[test]
    fn output_target_keeps_mpv_authoritative_until_receiver_load_is_confirmed() {
        for phase in [
            CastPhaseDto::Idle,
            CastPhaseDto::Discovering,
            CastPhaseDto::Connecting,
            CastPhaseDto::Loading,
            CastPhaseDto::Disconnected,
            CastPhaseDto::Error,
        ] {
            let snapshot = CastSnapshotDto {
                phase,
                session_id: Some("cast-a".to_string()),
                ..Default::default()
            };
            assert_eq!(
                PlaybackOutputTarget::from_cast_snapshot(&snapshot),
                PlaybackOutputTarget::LocalMpv,
            );
        }
    }

    #[test]
    fn output_target_uses_confirmed_cast_session_as_identity() {
        for phase in [
            CastPhaseDto::Playing,
            CastPhaseDto::Paused,
            CastPhaseDto::Buffering,
            CastPhaseDto::Stopped,
        ] {
            let snapshot = CastSnapshotDto {
                phase,
                session_id: Some("cast-b".to_string()),
                ..Default::default()
            };
            assert_eq!(
                PlaybackOutputTarget::from_cast_snapshot(&snapshot),
                PlaybackOutputTarget::Cast {
                    session_id: "cast-b".to_string(),
                },
            );
        }
    }

    #[test]
    fn output_target_requires_a_cast_session_identity() {
        let snapshot = CastSnapshotDto {
            phase: CastPhaseDto::Playing,
            ..Default::default()
        };

        assert_eq!(
            PlaybackOutputTarget::from_cast_snapshot(&snapshot),
            PlaybackOutputTarget::LocalMpv,
        );
    }
}
