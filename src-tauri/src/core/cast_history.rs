//! A cast can keep playing while the local player is paused. Save its accepted
//! clock independently of mpv events and the lifetime of the webview.
use crate::protocol::PlaybackSnapshotDto;
use crate::store::{media_db, play_history::PlayHistoryEntry, playback_store};
use crate::AppState;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SaveReason {
    Sample,
    Seek,
    Flush,
}

#[derive(Default)]
pub(super) struct CastHistory(Mutex<Option<Checkpoint>>);

struct Checkpoint {
    session: String,
    key: String,
    position: f64,
    duration: f64,
    saved_at: Instant,
    started_at: i64,
}

impl Checkpoint {
    fn next(
        previous: Option<&Self>,
        playback: &PlaybackSnapshotDto,
        reason: SaveReason,
        now: Instant,
    ) -> Option<Self> {
        let session = playback.playback_session_id.as_ref()?;
        let key = playback.playback_key.as_deref().filter(|key| !key.is_empty())?;
        let key = crate::store::play_history::history_key(key);
        let position = playback.position;
        if !position.is_finite() || position < 0.0 {
            return None;
        }
        let previous = previous.filter(|last| last.session == *session && last.key == key);
        if let Some(last) = previous {
            if position == last.position && playback.duration == last.duration {
                return None;
            }
            if reason == SaveReason::Sample && (playback.is_playing || playback.is_buffering)
                && position >= last.position && now.duration_since(last.saved_at) < CHECKPOINT_INTERVAL
            {
                return None;
            }
        } else if position == 0.0 && reason != SaveReason::Seek {
            // A new LOAD at zero alone does not erase an earlier viewing.
            return None;
        }
        Some(Self {
            session: session.clone(),
            key: key.into_owned(),
            position,
            duration: playback.duration,
            saved_at: now,
            started_at: previous.map(|last| last.started_at).unwrap_or_else(media_db::now_millis),
        })
    }

    fn entry(&self, title: Option<&str>, pending: Option<&PlayHistoryEntry>) -> PlayHistoryEntry {
        let mut entry = pending.filter(|entry| entry.path == self.key).cloned().unwrap_or_default();
        entry.path = self.key.clone();
        if entry.title.trim().is_empty() {
            entry.title = title.unwrap_or_default().to_owned();
        }
        entry.last_position = self.position;
        if self.duration.is_finite() && self.duration > 0.0 {
            entry.duration = self.duration;
        }
        entry.last_played_at = self.started_at;
        entry
    }
}

impl CastHistory {
    pub(super) fn save(
        &self,
        app: &tauri::AppHandle,
        state: &AppState,
        playback: &PlaybackSnapshotDto,
        reason: SaveReason,
    ) {
        let mut saved = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(next) = Checkpoint::next(saved.as_ref(), playback, reason, Instant::now()) else { return; };
        let mut pending = state.pending_play_history_entry.lock().unwrap_or_else(|p| p.into_inner());
        let entry = next.entry(playback.title.as_deref(), pending.as_ref());
        if let Err(error) = playback_store::save_play_history_progress_entry(app, &entry, true) {
            // Leave a retry for the ordinary shutdown/load flush even after disconnection.
            if pending.as_ref().is_none_or(|prior| prior.path == next.key) {
                *pending = Some(entry);
            }
            log::warn!("Could not save cast progress: {error}");
            return;
        }
        if pending.as_ref().is_some_and(|entry| entry.path == next.key) {
            *pending = None;
        }
        *saved = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_periodically_and_immediately_on_pause_seek_rewind_or_exit() {
        let now = Instant::now();
        let mut playback = PlaybackSnapshotDto {
            playback_key: Some("A".into()), playback_session_id: Some("session".into()), is_playing: true, position: 100.0, ..Default::default()
        };
        let first = Checkpoint::next(None, &playback, SaveReason::Sample, now).unwrap();
        let next = |snapshot: &PlaybackSnapshotDto, reason, time| Checkpoint::next(Some(&first), snapshot, reason, time);
        assert!(next(&playback, SaveReason::Flush, now).is_none());
        playback.position = 101.0;
        assert!(next(&playback, SaveReason::Sample, now).is_none());
        assert!(next(&playback, SaveReason::Sample, now + CHECKPOINT_INTERVAL).is_some());
        assert!(next(&playback, SaveReason::Flush, now).is_some());
        assert!(next(&playback, SaveReason::Seek, now).is_some());
        playback.is_playing = false;
        assert!(next(&playback, SaveReason::Sample, now).is_some());
        playback.is_playing = true;
        playback.position = 7.0;
        assert!(next(&playback, SaveReason::Sample, now).is_some());
    }

    #[test]
    fn untitled_cast_episode_never_saves_the_previous_episodes_title() {
        let state = crate::core::state::PlaybackStatePublisher::new();
        let first = state.update(|snapshot| {
            snapshot.set_source("A.mp4", Some("Episode A"));
            snapshot.playback_session_id = Some("first".into());
            snapshot.position = 100.0;
        });
        let now = Instant::now();
        let prior = Checkpoint::next(None, &first, SaveReason::Sample, now).unwrap();
        let pending = prior.entry(first.title.as_deref(), None);
        let second = state.update(|snapshot| {
            snapshot.set_source("B.mp4", None);
            snapshot.playback_session_id = Some("second".into());
            snapshot.position = 5.0;
        });
        let next = Checkpoint::next(Some(&prior), &second, SaveReason::Sample, now).unwrap();
        let entry = next.entry(second.title.as_deref(), Some(&pending));
        assert_eq!((entry.path.as_str(), entry.title.as_str()), ("B.mp4", ""));

        state.update(|snapshot| snapshot.set_source("B.mp4", Some("Episode B")));
        let continued = state.update(|snapshot| snapshot.set_source("B.mp4", None));
        assert_eq!(continued.title.as_deref(), Some("Episode B"));
    }

    #[test]
    fn new_load_does_not_erase_history_or_copy_another_medias_metadata() {
        let mut playback = PlaybackSnapshotDto {
            playback_key: Some("A".into()), playback_session_id: Some("session".into()), position: 461.0, ..Default::default()
        };
        let now = Instant::now();
        let prior = Checkpoint::next(None, &playback, SaveReason::Sample, now).unwrap();
        let pending = prior.entry(Some("previous"), None);
        playback.playback_key = Some("B".into());
        playback.position = 0.0;
        assert!(Checkpoint::next(Some(&prior), &playback, SaveReason::Flush, now).is_none());
        let seek = Checkpoint::next(Some(&prior), &playback, SaveReason::Seek, now).unwrap();
        let entry = seek.entry(Some("next"), Some(&pending));
        assert_eq!((entry.path.as_str(), entry.title.as_str(), entry.last_position), ("B", "next", 0.0));
    }
}
