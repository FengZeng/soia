use crate::protocol::{MediaTrackDto, PlaybackSnapshotDto, PROTOCOL_VERSION};
use crate::ytdlp::storyboard::{PreviewLayout, PreviewSource, PreviewTier, Storyboard};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum CastMirror {
    #[default]
    Inactive,
    Opening,
    Active,
    Failed,
    // The receiver ended before mpv reported the outcome of this load.
    Returning { interrupted: bool },
}

pub(crate) fn cast_recovery_error(interrupted: bool) -> &'static str {
    if interrupted {
        "The cast stream was interrupted and local playback is unavailable. Retry to play on this device."
    } else {
        "Casting ended and local playback is unavailable. Retry to play on this device."
    }
}

// mpv may pause itself at a denied seek and becomes idle during extraction.
// Neither event changes the user's play/pause intent for this local load.
#[derive(Clone, Copy)]
pub(crate) struct YoutubeControls {
    pub auto_play: bool,
    pub seek_target: Option<f64>,
}

#[derive(Clone)]
pub(crate) struct PreviewSession {
    source: PreviewSource,
    // Dropping the session closes the channel. Readers hold just one URL
    // and a receiver, so a pending download cannot keep the board alive.
    lifetime: watch::Sender<()>,
}

impl PreviewSession {
    pub(crate) fn new(source: PreviewSource) -> Self {
        Self { source, lifetime: watch::channel(()).0 }
    }

    pub(crate) fn layout(&self) -> Option<PreviewLayout> {
        match &self.source {
            PreviewSource::Ready(board) => Some(board.layout()),
            PreviewSource::Bilibili { .. } => None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct YoutubePlayback {
    controls: YoutubeControls,
    pub(crate) attempt: Arc<crate::ytdlp::resolver::Attempt>,
    refreshing: bool,
}

impl YoutubePlayback {
    pub(crate) fn new(attempt: Arc<crate::ytdlp::resolver::Attempt>, auto_play: bool) -> Self {
        Self { controls: YoutubeControls { auto_play, seek_target: None }, attempt, refreshing: false }
    }

    pub(crate) fn from_retry(retry: &crate::ytdlp::resolver::Retry, auto_play: bool) -> Option<Self> {
        Some(Self::new(retry.youtube_attempt()?, auto_play))
    }

    fn denied(&self) -> bool {
        self.refreshing || self.attempt.denial_status().is_some()
    }
}

/// Internal Core state. It intentionally remains separate from the protocol DTO so
/// implementation details can evolve without becoming client contract.
#[derive(Clone)]
pub(crate) struct PlaybackSnapshot {
    pub playback_session_id: Option<String>,
    pub playback_key: Option<String>,
    pub receiver_navigation: Option<crate::cast_receiver::ReceiverNavigation>,
    pub playback_playlist_id: Option<String>,
    // Do not offer a failed local copy to the receiver while mpv retries online.
    pub download_failed: bool,
    // The paused mpv copy belongs to this committed load, even while a
    // subsequent navigation is still resolving the next source.
    pub mpv_generation: u64,
    pub youtube: Option<YoutubePlayback>,
    pub preview: Option<PreviewSession>,
    pub cast_mirror: CastMirror,
    pub title: Option<String>,
    pub duration: f64,
    pub position: f64,
    pub buffered_position: f64,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub download_speed_bps: f64,
    pub source_loading: bool,
    pub source_loading_key: Option<String>,
    pub source_load_error: Option<String>,
    pub speed: f64,
    pub volume: f64,
    pub muted: bool,
    pub tracks: Vec<MediaTrackDto>,
    pub playlist_position: i64,
    pub playlist_count: i64,
}

impl Default for PlaybackSnapshot {
    fn default() -> Self {
        Self {
            playback_session_id: None,
            playback_key: None,
            receiver_navigation: None,
            playback_playlist_id: None,
            download_failed: false,
            mpv_generation: 0,
            youtube: None,
            preview: None,
            cast_mirror: CastMirror::Inactive,
            title: None,
            duration: 0.0,
            position: 0.0,
            buffered_position: 0.0,
            is_playing: false,
            is_buffering: false,
            download_speed_bps: 0.0,
            source_loading: false,
            source_loading_key: None,
            source_load_error: None,
            speed: 1.0,
            volume: 100.0,
            muted: false,
            tracks: Vec::new(),
            playlist_position: -1,
            playlist_count: 0,
        }
    }
}

impl PlaybackSnapshot {
    pub(crate) fn retire_local_media(&mut self) {
        self.youtube = None;
        self.preview = None;
    }

    pub(crate) fn observe_local_pause(&mut self, paused: bool) {
        if let Some(playback) = &mut self.youtube {
            playback.controls.auto_play = !paused;
        }
    }

    pub(crate) fn refreshing_youtube(&self) -> bool {
        self.youtube.as_ref().is_some_and(|playback| playback.refreshing)
    }

    pub(crate) fn set_youtube_refresh(&mut self, continuation_of: Option<u64>) {
        if continuation_of.is_none() && self.refreshing_youtube() {
            // A failed, cancelled or superseded recovery has no remaining entry.
            self.retire_local_media();
            return;
        }
        if let Some(playback) = &mut self.youtube {
            playback.refreshing = continuation_of == Some(self.mpv_generation);
            if playback.refreshing && self.cast_mirror == CastMirror::Inactive {
                // The retired player cannot report a meaningful playing state
                // on failure or cancellation. Keep its last position for the UI.
                self.is_playing = false;
                self.is_buffering = false;
                self.download_speed_bps = 0.0;
                if let Some(target) = playback.controls.seek_target {
                    self.position = target;
                    self.buffered_position = target;
                }
            }
        }
    }

    pub(crate) fn set_source(&mut self, key: &str, title: Option<&str>) {
        // A paused local mirror may never publish a title for the new cast item.
        if self.playback_key.as_deref() != Some(key) || title.is_some() {
            self.title = title.map(str::to_owned);
        }
        self.receiver_navigation = None;
        self.playback_key = Some(key.to_owned());
    }

    fn to_dto(&self, revision: u64) -> PlaybackSnapshotDto {
        PlaybackSnapshotDto {
            protocol_version: PROTOCOL_VERSION,
            revision,
            playback_session_id: self.playback_session_id.clone(),
            playback_key: self.playback_key.clone(),
            receiver_can_next: self.receiver_navigation.as_ref()
                .is_some_and(|nav| nav.can_advance(self.duration, self.source_loading)),
            playback_playlist_id: self.playback_playlist_id.clone(),
            title: self.title.clone(),
            duration: self.duration,
            position: self.position,
            buffered_position: self.buffered_position,
            is_playing: self.youtube.as_ref()
                .filter(|playback| playback.refreshing && self.cast_mirror == CastMirror::Inactive)
                .map_or(self.is_playing, |playback| playback.controls.auto_play),
            is_buffering: self.is_buffering,
            download_speed_bps: self.download_speed_bps,
            source_loading: self.source_loading,
            source_loading_key: self.source_loading_key.clone(),
            source_load_error: self.source_load_error.clone(),
            speed: self.speed,
            volume: self.volume,
            muted: self.muted,
            tracks: self.tracks.clone(),
            playlist_position: self.playlist_position,
            playlist_count: self.playlist_count,
        }
    }
}

pub(crate) struct PlaybackStatePublisher {
    state: Mutex<(u64, PlaybackSnapshot)>,
    changed: Condvar,
    sender: watch::Sender<PlaybackSnapshotDto>,
}

impl PlaybackStatePublisher {
    pub(crate) fn new() -> Self {
        let initial = PlaybackSnapshot::default().to_dto(0);
        let (sender, _) = watch::channel(initial);
        Self {
            state: Mutex::new((0, PlaybackSnapshot::default())),
            changed: Condvar::new(),
            sender,
        }
    }

    pub(crate) fn update(&self, update: impl FnOnce(&mut PlaybackSnapshot)) -> PlaybackSnapshotDto {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut state.1);
        self.publish_locked(&mut state)
    }

    fn publish_locked(&self, state: &mut (u64, PlaybackSnapshot)) -> PlaybackSnapshotDto {
        state.0 = state.0.saturating_add(1);
        let snapshot = state.1.to_dto(state.0);
        self.sender.send_replace(snapshot.clone());
        self.changed.notify_all();
        snapshot
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<PlaybackSnapshotDto> {
        self.sender.subscribe()
    }

    pub(crate) fn current(&self) -> PlaybackSnapshotDto {
        self.sender.borrow().clone()
    }

    pub(crate) fn youtube_controls(&self, generation: u64) -> Option<YoutubeControls> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.1.mpv_generation != generation { return None; }
        Some(state.1.youtube.as_ref()?.controls)
    }

    pub(crate) fn pending_preview(&self, generation: u64) -> Option<(String, u32, watch::Receiver<()>)> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.1.mpv_generation != generation { return None; }
        let preview = state.1.preview.as_ref()?;
        let PreviewSource::Bilibili { bvid, part } = &preview.source else { return None; };
        Some((bvid.clone(), *part, preview.lifetime.subscribe()))
    }

    pub(crate) fn finish_preview(&self, generation: u64, board: Storyboard) -> Option<PreviewLayout> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.1.mpv_generation != generation { return None; }
        let preview = state.1.preview.as_mut()?;
        if !matches!(preview.source, PreviewSource::Bilibili { .. }) { return None; }
        preview.source = PreviewSource::Ready(Arc::new(board));
        preview.layout()
    }

    pub(crate) fn preview_sheet(
        &self, generation: u64, tier: PreviewTier, index: usize,
    ) -> Option<(url::Url, watch::Receiver<()>)> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.1.mpv_generation != generation { return None; }
        let preview = state.1.preview.as_ref()?;
        let PreviewSource::Ready(board) = &preview.source else { return None; };
        Some((board.sheet(tier, index)?, preview.lifetime.subscribe()))
    }

    // Internal stops can leave the controls in use by a pending stream retry.
    pub(crate) fn clear_seek_preview(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.1.preview = None;
    }

    pub(crate) fn observe_local_pause(&self, paused: bool) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.1.observe_local_pause(paused);
    }

    pub(crate) fn set_refresh_paused(&self, paused: bool) -> Option<(u64, PlaybackSnapshotDto)> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.1.youtube.as_mut().filter(|p| p.refreshing)?.controls.auto_play = !paused;
        Some((state.1.mpv_generation, self.publish_locked(&mut state)))
    }

    // Record the request before dispatch. After a denied range mpv may only
    // report the end of the file, even for a seek far from the end.
    pub(crate) fn dispatch_local_seek<E>(
        &self, target: impl FnOnce(f64) -> f64, dispatch: impl FnOnce() -> Result<(), E>,
    ) -> Result<Option<(u64, PlaybackSnapshotDto)>, E> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let snapshot = &mut state.1;
        let Some(playback) = snapshot.youtube.as_mut() else {
            drop(state);
            return dispatch().map(|()| None);
        };
        let previous = playback.controls.seek_target;
        let position = target(previous.unwrap_or(snapshot.position)).max(0.0);
        playback.controls.seek_target = Some(if snapshot.duration > 0.0 {
            position.min(snapshot.duration)
        } else { position });
        let generation = snapshot.mpv_generation;
        if !playback.denied() {
            drop(state);
            let Err(error) = dispatch() else { return Ok(None); };
            state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.1.mpv_generation != generation { return Err(error); }
            let Some(playback) = &mut state.1.youtube else { return Err(error); };
            // mpv can reject the seek itself if the gateway just failed.
            if !playback.denied() {
                playback.controls.seek_target = previous;
                return Err(error);
            }
        }
        // No mpv command can move the denied entry. Publish the requested
        // timeline immediately and let the next load perform the actual seek.
        state.1.set_youtube_refresh(Some(generation));
        Ok(Some((generation, self.publish_locked(&mut state))))
    }

    pub(crate) fn finish_youtube_seek(&self, generation: u64, target: f64) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.1.mpv_generation != generation { return; }
        if let Some(playback) = &mut state.1.youtube {
            if !playback.denied() && playback.controls.seek_target == Some(target) {
                playback.controls.seek_target = None;
            }
        }
    }

    pub(crate) fn current_for_cast(&self) -> (PlaybackSnapshotDto, bool) {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.1.to_dto(state.0), state.1.download_failed)
    }

    pub(crate) fn mark_download_failed(&self, key: &str) {
        // Internal to this session. The published snapshot is unchanged.
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.1.playback_key.as_deref() == Some(key) {
            state.1.download_failed = true;
        }
    }

    /// Mirror state is private. A failure must not replace receiver progress
    /// or publish a load error until this playback returns to local output.
    pub(crate) fn observe_cast_mirror(&self, generation: u64, key: &str, failed: bool) -> CastMirror {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let playback = &mut state.1;
        if playback.mpv_generation != generation || playback.playback_key.as_deref() != Some(key) {
            return CastMirror::Inactive;
        }
        let previous = playback.cast_mirror;
        playback.cast_mirror = match previous {
            CastMirror::Inactive | CastMirror::Returning { .. } => CastMirror::Inactive,
            _ if failed => CastMirror::Failed,
            _ => CastMirror::Active,
        };
        previous
    }

    pub(crate) fn needs_cast_restore(&self, position: f64) -> bool {
        match self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).1.cast_mirror {
            CastMirror::Failed => false,
            // The new mirror already starts paused. A seek to zero before
            // mpv has opened it fails, and there is no progress to restore.
            CastMirror::Opening => position > 0.0,
            _ => true,
        }
    }

    pub(crate) fn wait_for_revision_after(
        &self,
        revision: u64,
        timeout: Duration,
    ) -> Option<PlaybackSnapshotDto> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.0 <= revision {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let (next_state, result) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
            if result.timed_out() && state.0 <= revision {
                return None;
            }
        }
        Some(state.1.to_dto(state.0))
    }
}

#[cfg(test)]
mod tests {
    use super::PlaybackStatePublisher;
    use crate::protocol::PROTOCOL_VERSION;

    #[test]
    fn publishes_playback_session_identity_in_snapshot() {
        let publisher = PlaybackStatePublisher::new();
        let published = publisher.update(|snapshot| {
            snapshot.playback_session_id = Some("session-b".to_string());
        });

        assert_eq!(published.protocol_version, PROTOCOL_VERSION);
        assert_eq!(published.playback_session_id.as_deref(), Some("session-b"));
        assert_eq!(
            publisher.current().playback_session_id.as_deref(),
            Some("session-b")
        );
    }
}
