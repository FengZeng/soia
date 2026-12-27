use crate::{mpv_command_checked, mpv_command_direct_checked, mpv_set_option_string_checked};
use std::sync::Mutex;
use std::collections::HashMap;
use std::future::Future;

type CommandOutcome = Result<crate::protocol::CommandResultDto, crate::protocol::CoreErrorDto>;
type CommandKey = (String, String);

#[derive(Default)]
pub(crate) struct CommandResultFlights {
    pending: Mutex<HashMap<CommandKey, tokio::sync::watch::Receiver<Option<CommandOutcome>>>>,
}

impl CommandResultFlights {
    pub(crate) async fn run<F>(&self, client_id: &str, command_id: &str, work: F) -> CommandOutcome
    where F: Future<Output = CommandOutcome> {
        let key = (client_id.to_string(), command_id.to_string());
        let (mut receiver, sender) = {
            let mut pending = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(receiver) = pending.get(&key) {
                (receiver.clone(), None)
            } else {
                let (sender, receiver) = tokio::sync::watch::channel(None);
                pending.insert(key.clone(), receiver.clone());
                (receiver, Some(sender))
            }
        };
        if let Some(sender) = sender {
            let owner = CommandFlightOwner { flights: self, key, sender };
            let result = work.await;
            let _ = owner.sender.send(Some(result.clone()));
            return result;
        }
        loop {
            if let Some(result) = receiver.borrow().clone() {
                return result;
            }
            if receiver.changed().await.is_err() {
                return Err(crate::protocol::CoreErrorDto::ExecutionFailed {
                    message: "playback command was interrupted".to_string(),
                });
            }
        }
    }
}

struct CommandFlightOwner<'a> {
    flights: &'a CommandResultFlights,
    key: CommandKey,
    sender: tokio::sync::watch::Sender<Option<CommandOutcome>>,
}

impl Drop for CommandFlightOwner<'_> {
    fn drop(&mut self) {
        self.flights.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.key);
    }
}

pub(crate) struct PlaybackLoadCoordinator {
    attempt: Mutex<PlaybackLoadAttempt>,
    changed: tokio::sync::watch::Sender<u64>,
}

struct PlaybackLoadAttempt {
    generation: u64,
    // A receiver navigation can fail without replacing the paused mpv file.
    // Keep its event identity until the receiver accepts the new source.
    mpv_event_generation: u64,
    cancellation_revision: u64,
    resolution_error: Option<String>,
    target_key: Option<String>,
    navigation_epoch: Option<u64>,
    request_id: Option<String>,
    download_fallback: Option<DownloadedPlaybackFallback>,
}

impl PlaybackLoadAttempt {
    fn advance(&mut self, cast_navigation: bool) {
        self.generation = self.generation.saturating_add(1);
        if !cast_navigation {
            self.mpv_event_generation = self.generation;
        }
        self.resolution_error = None;
        self.download_fallback = None;
    }
}

pub(crate) struct PendingPlaybackLoad {
    pub entry_id: Option<i64>,
    pub generation: u64,
    pub key: String,
    pub deferred_start: Option<f64>,
    pub local_hls_live: Option<bool>,
    pub youtube_attempt: Option<std::sync::Arc<crate::ytdlp::resolver::Attempt>>,
    // The relay learns the live status only after mpv requests the stream.
    pub receiver_live: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

pub(crate) fn take_pending_load(
    pending: &mut std::collections::VecDeque<PendingPlaybackLoad>, entry_id: Option<i64>,
) -> Option<PendingPlaybackLoad> {
    // Replacing a queued load can skip START_FILE entirely. Never hand its
    // identity to an unrelated playlist entry just because it starts next.
    if let Some(id) = entry_id {
        if let Some(index) = pending.iter().position(|load| load.entry_id == Some(id)) {
            pending.drain(..index);
        } else if pending.front()?.entry_id.is_some() {
            return None;
        }
    }
    pending.pop_front()
}

pub(crate) struct DownloadedPlaybackFallback {
    pub resolver_retry: Option<crate::ytdlp::resolver::Retry>,
    pub playback_key: String,
    pub request_id: Option<String>,
    pub resume_position: f64,
    pub auto_play: bool,
    pub title: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CancelledPlaybackLoad {
    pub generation: u64,
    pub playback_key: Option<String>,
    pub request_id: Option<String>,
}

impl PlaybackLoadCoordinator {
    pub(crate) fn new() -> Self {
        let (changed, _) = tokio::sync::watch::channel(0);
        Self {
            changed,
            attempt: Mutex::new(PlaybackLoadAttempt {
                generation: 0,
                mpv_event_generation: 0,
                cancellation_revision: 0,
                resolution_error: None,
                target_key: None,
                navigation_epoch: None,
                request_id: None,
                download_fallback: None,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn begin(&self) -> u64 {
        self.cancel().0
    }

    pub(crate) fn cancel(&self) -> (u64, CancelledPlaybackLoad) {
        let mut attempt = self
            .attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cancelled = CancelledPlaybackLoad {
            generation: attempt.generation,
            playback_key: attempt.target_key.take(),
            request_id: attempt.request_id.take(),
        };
        attempt.advance(false);
        attempt.cancellation_revision = attempt.cancellation_revision.saturating_add(1);
        attempt.target_key = None;
        attempt.navigation_epoch = None;
        self.changed.send_replace(attempt.generation);
        (attempt.generation, cancelled)
    }

    #[cfg(test)]
    pub(crate) fn begin_target(&self, key: String) -> u64 {
        self.begin_request(key, None)
    }

    pub(crate) fn cancellation_revision(&self) -> u64 {
        self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).cancellation_revision
    }

    pub(crate) fn begin_request_if_not_cancelled(
        &self,
        cancellation_revision: u64,
        key: String,
        request_id: Option<String>,
        cast_navigation: bool,
    ) -> Option<u64> {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.cancellation_revision != cancellation_revision { return None; }
        attempt.advance(cast_navigation);
        attempt.target_key = Some(key);
        attempt.navigation_epoch = None;
        attempt.request_id = request_id;
        self.changed.send_replace(attempt.generation);
        Some(attempt.generation)
    }

    #[cfg(test)]
    pub(crate) fn begin_request(&self, key: String, request_id: Option<String>) -> u64 {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        attempt.advance(false);
        attempt.target_key = Some(key);
        attempt.navigation_epoch = None;
        attempt.request_id = request_id;
        self.changed.send_replace(attempt.generation);
        attempt.generation
    }

    #[cfg(test)]
    pub(crate) fn begin_navigation(&self) -> (u64, u64) {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        attempt.advance(false);
        attempt.request_id = None;
        let generation = attempt.generation;
        let epoch = *attempt.navigation_epoch.get_or_insert(generation);
        self.changed.send_replace(generation);
        (attempt.generation, epoch)
    }

    pub(crate) fn begin_navigation_if_not_cancelled(&self, cancellation_revision: u64, cast_navigation: bool) -> Option<(u64, u64)> {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.cancellation_revision != cancellation_revision { return None; }
        attempt.advance(cast_navigation);
        attempt.request_id = None;
        let generation = attempt.generation;
        let epoch = *attempt.navigation_epoch.get_or_insert(generation);
        self.changed.send_replace(generation);
        Some((generation, epoch))
    }

    pub(crate) fn begin_navigation_from_eof(&self, expected: u64, ended_key: &str, cast_navigation: bool) -> Option<(u64, u64)> {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != expected { return None; }
        attempt.advance(cast_navigation);
        attempt.request_id = None;
        let generation = attempt.generation;
        attempt.target_key = Some(ended_key.to_string());
        attempt.navigation_epoch = Some(generation);
        self.changed.send_replace(generation);
        Some((generation, generation))
    }

    pub(crate) async fn run_until_current<F>(&self, generation: u64, work: F) -> Option<F::Output>
    where F: Future {
        let mut changed = {
            let attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if attempt.generation != generation { return None; }
            self.changed.subscribe()
        };
        let canceled = async move {
            loop {
                if *changed.borrow_and_update() != generation { return; }
                if changed.changed().await.is_err() { return; }
            }
        };
        match futures_util::future::select(Box::pin(work), Box::pin(canceled)).await {
            futures_util::future::Either::Left((result, _)) => {
                (self.current() == generation).then_some(result)
            }
            futures_util::future::Either::Right(_) => None,
        }
    }

    pub(crate) fn navigation_target(&self, epoch: u64) -> Option<Option<String>> {
        let attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        (attempt.navigation_epoch == Some(epoch)).then(|| attempt.target_key.clone())
    }

    pub(crate) fn advance_navigation_target(&self, epoch: u64, key: String) -> bool {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.navigation_epoch != Some(epoch) {
            return false;
        }
        attempt.target_key = Some(key);
        true
    }

    pub(crate) fn reset_direction_target(&self, current_key: Option<String>) {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.navigation_epoch.take().is_some() {
            attempt.target_key = current_key;
        }
    }

    pub(crate) fn update_target(&self, generation: u64, key: String) -> bool {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != generation { return false; }
        attempt.target_key = Some(key);
        true
    }

    pub(crate) fn current(&self) -> u64 {
        self
            .attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .generation
    }

    pub(crate) fn record_resolution_error(&self, generation: u64, error: String) -> bool {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != generation {
            return false;
        }
        attempt.resolution_error = Some(error);
        true
    }

    pub(crate) fn resolution_error(&self, generation: u64) -> Option<String> {
        let attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation == generation { attempt.resolution_error.clone() } else { None }
    }

    pub(crate) fn clear_resolution_error(&self, generation: u64) -> bool {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != generation {
            return false;
        }
        attempt.resolution_error = None;
        true
    }

    pub(crate) fn commit_if_current<T>(
        &self,
        generation: u64,
        download_fallback: Option<DownloadedPlaybackFallback>,
        commit: impl FnOnce() -> Option<Result<T, String>>,
    ) -> Option<Result<T, String>> {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != generation {
            return None;
        }
        // A disconnect may veto the handoff even after the receiver replied.
        let result = commit()?;
        attempt.mpv_event_generation = generation;
        // mpv can report an open failure immediately after receiving the command.
        // Arm the retry under the same guard as the commit so the event sees it.
        attempt.download_fallback = if result.is_ok() { download_fallback } else { None };
        Some(result)
    }

    pub(crate) fn take_download_fallback(
        &self,
        generation: u64,
        playback_key: &str,
    ) -> Option<DownloadedPlaybackFallback> {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != generation
            || attempt.download_fallback.as_ref()?.playback_key != playback_key
        {
            return None;
        }
        attempt.download_fallback.take()
    }

    pub(crate) fn begin_download_retry(
        &self,
        generation: u64,
        playback_key: &str,
        on_started: impl FnOnce(u64),
    ) -> Option<u64> {
        let mut attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if attempt.generation != generation || attempt.target_key.as_deref() != Some(playback_key) {
            return None;
        }
        // The same playlist target and request remain active. Retire just the failed mpv load.
        attempt.advance(false);
        self.changed.send_replace(attempt.generation);
        on_started(attempt.generation);
        Some(attempt.generation)
    }

    /// For mpv notifications only. Preparation and command admission still use
    /// the latest request generation, even when a cast attempt is abandoned.
    pub(crate) fn execute_if_mpv_current<T>(&self, generation: u64, execute: impl FnOnce() -> T) -> Option<T> {
        self.with_mpv_event_generation(|current| (current == generation).then(execute))
    }

    /// Serialize release with navigation cancellation so its final loading
    /// snapshot cannot clear a recovery error published by the disconnect.
    pub(crate) fn with_mpv_event_generation<T>(&self, apply: impl FnOnce(u64) -> T) -> T {
        let attempt = self.attempt.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        apply(attempt.mpv_event_generation)
    }

    pub(crate) fn execute_if_current<T>(
        &self,
        generation: u64,
        execute: impl FnOnce() -> T,
    ) -> Option<T> {
        let current = self
            .attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if current.generation != generation {
            return None;
        }
        Some(execute())
    }
}

fn build_load_file_command_args(
    url: &str,
    resume_position: f64,
    load_options: &[String],
) -> Vec<String> {
    if resume_position <= 0.0 && load_options.is_empty() {
        return vec!["loadfile".to_string(), url.to_string()];
    }

    let mut options = Vec::new();
    if resume_position > 0.0 {
        options.push(format!("start={resume_position}"));
    }
    options.extend(load_options.iter().cloned());

    vec![
        "loadfile".to_string(),
        url.to_string(),
        "replace".to_string(),
        "0".to_string(),
        options.join(","),
    ]
}

#[derive(Clone, Copy)]
pub(crate) enum LoadCommandMode {
    Normal,
    Direct,
}

pub(crate) struct PlaybackLoadOptions {
    resume_position: f64,
    auto_play: bool,
    playback_speed: f64,
}

impl PlaybackLoadOptions {
    pub(crate) fn from_optional(
        resume_position: Option<f64>,
        auto_play: Option<bool>,
        playback_speed: Option<f64>,
    ) -> Result<Self, String> {
        let resume_position = resume_position.unwrap_or(0.0);
        if !resume_position.is_finite() || resume_position < 0.0 {
            return Err("resume position must be a non-negative finite number".to_string());
        }
        let playback_speed = playback_speed.unwrap_or(1.0);
        if !playback_speed.is_finite() || playback_speed <= 0.0 {
            return Err("playback speed must be a positive finite number".to_string());
        }
        Ok(Self {
            resume_position,
            auto_play: auto_play.unwrap_or(true),
            playback_speed,
        })
    }
}

pub(crate) fn load(
    mpv: &crate::mpv::MpvHandle,
    playback_url: &str,
    load_options: &[String],
    options: PlaybackLoadOptions,
    command_mode: LoadCommandMode,
    trace: crate::diagnostics::GatewayTrace,
) -> Result<Option<i64>, String> {
    if let Some((required_protocol, _)) = crate::media_gateway::network_disc_device(playback_url) {
        let protocols = mpv.get_property_string("protocol-list").unwrap_or_default();
        if !protocols.split(',').any(|protocol| protocol == required_protocol) {
            return Err("The current mpv runtime does not support network disc images. Install the updated Soia mpv runtime.".into());
        }
    }
    mpv_set_option_string_checked(mpv, "speed", &options.playback_speed.to_string())?;
    let command_args = build_load_file_command_args(
        playback_url,
        options.resume_position,
        load_options,
    );
    let command_refs: Vec<&str> = command_args.iter().map(String::as_str).collect();
    let entry_id = match command_mode {
        LoadCommandMode::Normal => crate::mpv_command_with_entry(mpv, &command_refs, Some(trace))?,
        LoadCommandMode::Direct => mpv_command_direct_checked(mpv, &command_refs, Some(trace))?,
    };
    mpv_command_checked(
        mpv,
        &["set", "pause", if options.auto_play { "no" } else { "yes" }],
    )?;
    Ok(entry_id)
}

#[cfg(test)]
mod tests {
    use super::{build_load_file_command_args, CommandResultFlights, DownloadedPlaybackFallback, PlaybackLoadCoordinator, PlaybackLoadOptions};
    use std::sync::Arc;

    #[test]
    fn cast_receiver_skipped_and_delayed_mpv_entries_never_consume_a_new_load() {
        let mut queue = (1..=3).map(|generation| super::PendingPlaybackLoad {
            generation, entry_id: Some(generation as i64 + 10), key: format!("soia-receiver://{generation}"),
            deferred_start: None, local_hls_live: None, youtube_attempt: None, receiver_live: Some(Default::default()),
        }).collect();
        assert!(super::take_pending_load(&mut queue, Some(9)).is_none());
        assert_eq!(super::take_pending_load(&mut queue, Some(13)).unwrap().generation, 3);
        assert!(super::take_pending_load(&mut queue, Some(11)).is_none());
        assert!(queue.is_empty());
    }

    #[test]
    fn load_options_apply_defaults() {
        let options = PlaybackLoadOptions::from_optional(None, None, None)
            .expect("default load options should be valid");

        assert_eq!(options.resume_position, 0.0);
        assert!(options.auto_play);
        assert_eq!(options.playback_speed, 1.0);
    }

    #[test]
    fn load_options_reject_invalid_numbers() {
        assert!(PlaybackLoadOptions::from_optional(Some(-1.0), None, None).is_err());
        assert!(PlaybackLoadOptions::from_optional(None, None, Some(0.0)).is_err());
        assert!(PlaybackLoadOptions::from_optional(None, None, Some(f64::NAN)).is_err());
    }

    #[test]
    fn load_command_combines_resume_and_mpv_options() {
        let command = build_load_file_command_args(
            "https://example.test/video",
            42.5,
            &["force-media-title=Example".to_string()],
        );

        assert_eq!(
            command,
            vec![
                "loadfile",
                "https://example.test/video",
                "replace",
                "0",
                "start=42.5,force-media-title=Example",
            ],
        );
    }

    fn download_fallback(playback_key: &str) -> DownloadedPlaybackFallback {
        DownloadedPlaybackFallback {
            resolver_retry: None,
            playback_key: playback_key.to_string(),
            request_id: Some("open-1".to_string()),
            resume_position: 12.5,
            auto_play: false,
            title: Some("Video".to_string()),
        }
    }

    #[test]
    fn downloaded_playback_retry_can_be_taken_once_for_the_committed_source() {
        let coordinator = PlaybackLoadCoordinator::new();
        let key = "https://www.youtube.com/watch?v=X0-3a2B_yZ1";
        let generation = coordinator.begin_target(key.to_string());
        coordinator.commit_if_current(generation, Some(download_fallback(key)), || Some(Ok(())))
            .unwrap().unwrap();

        assert!(coordinator.take_download_fallback(generation, "other").is_none());
        assert!(coordinator.take_download_fallback(generation - 1, key).is_none());
        let fallback = coordinator.take_download_fallback(generation, key).unwrap();
        assert_eq!(fallback.playback_key, key);
        assert_eq!(fallback.request_id.as_deref(), Some("open-1"));
        assert_eq!(fallback.resume_position, 12.5);
        assert!(!fallback.auto_play);
        assert_eq!(fallback.title.as_deref(), Some("Video"));
        assert!(coordinator.take_download_fallback(generation, key).is_none());
    }

    #[test]
    fn failed_commits_and_retired_generations_cannot_retry_downloaded_playback() {
        let coordinator = PlaybackLoadCoordinator::new();
        let key = "https://www.youtube.com/watch?v=X0-3a2B_yZ1";
        let generation = coordinator.begin_target(key.to_string());
        let result = coordinator.commit_if_current(generation, Some(download_fallback(key)), || {
            Some(Err::<(), _>("command failed".to_string()))
        });
        assert!(result.unwrap().is_err());
        assert!(coordinator.take_download_fallback(generation, key).is_none());

        coordinator.commit_if_current(generation, Some(download_fallback(key)), || Some(Ok(())))
            .unwrap().unwrap();
        let new_generation = coordinator.begin_target(key.to_string());
        assert!(coordinator.take_download_fallback(generation, key).is_none());
        assert!(coordinator.take_download_fallback(new_generation, key).is_none());

        coordinator.commit_if_current(new_generation, Some(download_fallback(key)), || Some(Ok(())))
            .unwrap().unwrap();
        let (cancelled_generation, _) = coordinator.cancel();
        assert!(coordinator.take_download_fallback(new_generation, key).is_none());
        assert!(coordinator.take_download_fallback(cancelled_generation, key).is_none());
        assert!(coordinator.begin_download_retry(new_generation, key, |_| panic!("cancelled retry")).is_none());
    }

    #[test]
    fn playlist_navigation_keeps_its_target_when_retrying_a_download_online() {
        let coordinator = PlaybackLoadCoordinator::new();
        let ended = "previous.mp4";
        let key = "https://www.youtube.com/watch?v=X0-3a2B_yZ1";
        let previous = coordinator.begin_target(ended.to_string());
        let (generation, epoch) = coordinator.begin_navigation_from_eof(previous, ended, false).unwrap();
        assert!(coordinator.advance_navigation_target(epoch, key.to_string()));
        coordinator.commit_if_current(generation, Some(download_fallback(key)), || Some(Ok(())))
            .unwrap().unwrap();

        let fallback = coordinator.take_download_fallback(generation, key).unwrap();
        let mut announced = None;
        let retry = coordinator.begin_download_retry(generation, key, |generation| announced = Some(generation)).unwrap();
        assert_eq!(announced, Some(retry));
        assert!(retry > generation);
        assert!(coordinator.begin_download_retry(generation, key, |_| panic!("duplicate retry")).is_none());
        coordinator.commit_if_current(retry, None, || Some(Ok(()))).unwrap().unwrap();
        assert_eq!(coordinator.current(), retry);
        assert_eq!(coordinator.navigation_target(epoch), Some(Some(fallback.playback_key)));
        assert!(coordinator.take_download_fallback(retry, key).is_none());
    }

    #[test]
    fn newer_load_generation_supersedes_older_work() {
        let coordinator = PlaybackLoadCoordinator::new();
        let first = coordinator.begin();
        let second = coordinator.begin();

        assert_eq!(coordinator.current(), second);
        assert!(coordinator.execute_if_current(first, || true).is_none());
        assert_eq!(coordinator.execute_if_current(second, || 42), Some(42));
    }

    #[test]
    fn stop_fences_queued_requests_without_dropping_later_navigation_intents() {
        let coordinator = PlaybackLoadCoordinator::new();
        let before_stop = coordinator.cancellation_revision();
        let first = coordinator.begin_request_if_not_cancelled(before_stop, "A".to_string(), None, false).unwrap();
        let (second, epoch) = coordinator.begin_navigation_if_not_cancelled(before_stop, false).unwrap();
        let (third, next_epoch) = coordinator.begin_navigation_if_not_cancelled(before_stop, false).unwrap();
        assert!(first < second && second < third);
        assert_eq!(epoch, next_epoch);
        let (stopped, _) = coordinator.cancel();
        assert!(coordinator.begin_request_if_not_cancelled(before_stop, "old queued source".to_string(), None, false).is_none());
        assert!(coordinator.begin_navigation_if_not_cancelled(before_stop, false).is_none());
        assert_eq!(coordinator.current(), stopped);
        let after_stop = coordinator.cancellation_revision();
        assert_ne!(after_stop, before_stop);
        let latest = coordinator.begin_request_if_not_cancelled(after_stop, "new source".to_string(), Some("request".to_string()), false).unwrap();
        assert!(latest > stopped);
    }

    #[test]
    fn resolution_errors_follow_their_attempt_and_clear_after_native_success() {
        let coordinator = PlaybackLoadCoordinator::new();
        let first = coordinator.begin();
        assert!(coordinator.record_resolution_error(first, "old resolution failed".to_string()));
        assert_eq!(coordinator.resolution_error(first).as_deref(), Some("old resolution failed"));

        let second = coordinator.begin();
        assert!(coordinator.resolution_error(first).is_none());
        assert!(coordinator.resolution_error(second).is_none());
        assert!(coordinator.record_resolution_error(second, "current resolution failed".to_string()));
        assert!(!coordinator.record_resolution_error(first, "late old failure".to_string()));
        assert!(!coordinator.clear_resolution_error(first));
        assert_eq!(coordinator.resolution_error(second).as_deref(), Some("current resolution failed"));
        assert!(coordinator.clear_resolution_error(second));
        assert!(coordinator.resolution_error(second).is_none());
    }

    #[test]
    fn late_playlist_preparation_and_errors_do_not_replace_a_newer_load() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let coordinator = Arc::new(PlaybackLoadCoordinator::new());
            let changes = Arc::new(std::sync::Mutex::new(Vec::new()));
            let first = coordinator.begin_target("playlist".to_string());
            let (finish, wait) = tokio::sync::oneshot::channel();
            let old_coordinator = coordinator.clone();
            let old_changes = changes.clone();
            let old = tokio::spawn(async move {
                let _ = wait.await;
                old_coordinator.execute_if_current(first, || old_changes.lock().unwrap().push("old load"));
                old_coordinator.execute_if_current(first, || old_changes.lock().unwrap().push("old error"));
            });
            let latest = coordinator.begin_target("new media".to_string());
            coordinator.execute_if_current(latest, || changes.lock().unwrap().push("new load"));
            finish.send(()).unwrap();
            old.await.unwrap();
            assert_eq!(*changes.lock().unwrap(), vec!["new load"]);
        });
    }

    #[test]
    fn stop_cancels_a_waiting_first_load_without_waiting_for_preparation() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let coordinator = Arc::new(PlaybackLoadCoordinator::new());
            let state = Arc::new(std::sync::Mutex::new((true, Vec::new())));
            let first = coordinator.begin_target("slow webpage".to_string());
            let (finish, wait) = tokio::sync::oneshot::channel();
            let old_coordinator = coordinator.clone();
            let old_state = state.clone();
            let old = tokio::spawn(async move {
                let _ = wait.await;
                old_coordinator.execute_if_current(first, || old_state.lock().unwrap().1.push("loadfile"));
                old_coordinator.execute_if_current(first, || old_state.lock().unwrap().1.push("load error"));
            });
            let stopped = coordinator.begin();
            coordinator.execute_if_current(stopped, || state.lock().unwrap().0 = false);
            assert!(!state.lock().unwrap().0);
            assert!(!old.is_finished(), "Stop must complete before the extractor worker");
            finish.send(()).unwrap();
            old.await.unwrap();
            assert!(state.lock().unwrap().1.is_empty());
        });
    }

    #[test]
    fn duplicate_command_ids_share_one_preparation() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let flights = Arc::new(CommandResultFlights::default());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (started, waiting) = tokio::sync::oneshot::channel();
            let (finish, work) = tokio::sync::oneshot::channel();
            let first_flights = flights.clone();
            let first_calls = calls.clone();
            let first = tokio::spawn(async move {
                first_flights.run("client", "same-command", async move {
                    first_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = started.send(());
                    let _ = work.await;
                    Ok(crate::protocol::CommandResultDto { command_id: "same-command".into(), applied_snapshot_revision: 42 })
                }).await.unwrap()
            });
            waiting.await.unwrap();
            let second_flights = flights.clone();
            let second_calls = calls.clone();
            let second = tokio::spawn(async move {
                second_flights.run("client", "same-command", async move {
                    second_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    panic!("a duplicate must not enter preparation");
                }).await.unwrap()
            });
            tokio::task::yield_now().await;
            finish.send(()).unwrap();
            assert_eq!(first.await.unwrap().applied_snapshot_revision, 42);
            assert_eq!(second.await.unwrap().applied_snapshot_revision, 42);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn consecutive_next_selects_b_then_c_while_b_extraction_is_pending() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let coordinator = Arc::new(PlaybackLoadCoordinator::new());
            coordinator.begin_target("A".to_string());
            let target_lock = Arc::new(tokio::sync::Mutex::new(()));
            let selected = Arc::new(std::sync::Mutex::new(Vec::new()));
            let committed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (first, epoch) = coordinator.begin_navigation();
            let (selected_b, wait_b) = tokio::sync::oneshot::channel();
            let (release_b, finish_b) = tokio::sync::oneshot::channel();
            let old_coordinator = coordinator.clone();
            let old_target_lock = target_lock.clone();
            let old_selected = selected.clone();
            let old_committed = committed.clone();
            let b = tokio::spawn(async move {
                let selection = old_target_lock.lock().await;
                assert_eq!(old_coordinator.navigation_target(epoch).flatten().as_deref(), Some("A"));
                old_coordinator.advance_navigation_target(epoch, "B".to_string());
                old_selected.lock().unwrap().push("B");
                drop(selection);
                let _ = selected_b.send(());
                let _ = finish_b.await;
                old_coordinator.execute_if_current(first, || old_committed.lock().unwrap().push("B"));
            });
            wait_b.await.unwrap();
            let (second, second_epoch) = coordinator.begin_navigation();
            assert_eq!(second_epoch, epoch);
            let selection = target_lock.lock().await;
            assert_eq!(coordinator.navigation_target(epoch).flatten().as_deref(), Some("B"));
            coordinator.advance_navigation_target(epoch, "C".to_string());
            selected.lock().unwrap().push("C");
            drop(selection);
            coordinator.execute_if_current(second, || committed.lock().unwrap().push("C"));
            release_b.send(()).unwrap();
            b.await.unwrap();
            assert_eq!(*selected.lock().unwrap(), vec!["B", "C"]);
            assert_eq!(*committed.lock().unwrap(), vec!["C"]);
        });
    }

    #[test]
    fn direct_load_and_stop_retire_old_navigation_and_eof_intents() {
        let coordinator = PlaybackLoadCoordinator::new();
        let (ended, epoch) = coordinator.begin_navigation();
        let direct = coordinator.begin_target("new direct source".to_string());
        assert!(!coordinator.advance_navigation_target(epoch, "old adjacent source".to_string()));
        assert!(coordinator.begin_navigation_from_eof(ended, "A", false).is_none());
        assert_eq!(coordinator.current(), direct);
        let stopped = coordinator.begin();
        assert!(coordinator.begin_navigation_from_eof(direct, "new direct source", false).is_none());
        assert_eq!(coordinator.current(), stopped);
    }

    #[test]
    fn resetting_direction_reanchors_at_loaded_media_without_retiring_its_generation() {
        let coordinator = PlaybackLoadCoordinator::new();
        coordinator.begin_target("A.mp4".into());
        let (queued, old_epoch) = coordinator.begin_navigation();
        assert!(coordinator.advance_navigation_target(old_epoch, "B.mp4".into()));

        coordinator.reset_direction_target(Some("A.mp4".into()));
        assert_eq!(coordinator.current(), queued);
        assert!(!coordinator.advance_navigation_target(old_epoch, "C.mp4".into()));
        let (_, next_epoch) = coordinator.begin_navigation();
        assert_eq!(coordinator.navigation_target(next_epoch).flatten().as_deref(), Some("A.mp4"));
    }

    #[test]
    fn eof_navigation_starts_at_the_playing_source_after_a_failed_switch() {
        let coordinator = PlaybackLoadCoordinator::new();
        coordinator.begin_target("A.mp4".to_string());
        let (failed, abandoned_epoch) = coordinator.begin_navigation();
        assert!(coordinator.advance_navigation_target(abandoned_epoch, "unavailable.mp4".to_string()));

        let (next, epoch) = coordinator.begin_navigation_from_eof(failed, "A.mp4", false).unwrap();
        assert!(next > failed);
        assert_eq!(coordinator.navigation_target(epoch).flatten().as_deref(), Some("A.mp4"));
        assert!(coordinator.navigation_target(abandoned_epoch).is_none());
    }

    #[test]
    fn canonical_targets_replace_original_playlist_or_smb_inputs_only_for_the_current_attempt() {
        let coordinator = PlaybackLoadCoordinator::new();
        let playlist = coordinator.begin_target("/media/list.m3u".to_string());
        assert!(coordinator.update_target(playlist, "/media/entry.mkv".to_string()));
        let (_, epoch) = coordinator.begin_navigation();
        assert_eq!(coordinator.navigation_target(epoch).flatten().as_deref(), Some("/media/entry.mkv"));
        assert!(!coordinator.update_target(playlist, "/media/list.m3u".to_string()));
        assert_eq!(coordinator.navigation_target(epoch).flatten().as_deref(), Some("/media/entry.mkv"));
    }

    #[test]
    fn stop_returns_a_pending_extractor_as_superseded_without_waiting_for_its_result() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let coordinator = Arc::new(PlaybackLoadCoordinator::new());
            let generation = coordinator.begin_target("slow webpage".to_string());
            let (ready, started) = tokio::sync::oneshot::channel();
            let (finish, work) = tokio::sync::oneshot::channel::<()>();
            let worker_coordinator = coordinator.clone();
            let pending = tokio::spawn(async move {
                worker_coordinator.run_until_current(generation, async move {
                    let _ = ready.send(());
                    work.await.unwrap();
                    "late extractor result"
                }).await
            });
            started.await.unwrap();
            coordinator.begin();
            let result = tokio::time::timeout(std::time::Duration::from_secs(1), pending).await
                .expect("generation cancellation must not wait for extraction").unwrap();
            assert!(result.is_none());
            assert!(finish.is_closed(), "the obsolete async preparation future must be dropped");
        });
    }

    #[test]
    fn obsolete_preparation_is_not_polled_and_latest_preparation_still_completes() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let coordinator = PlaybackLoadCoordinator::new();
            let old = coordinator.begin_target("old".to_string());
            let current = coordinator.begin_target("new".to_string());
            assert!(coordinator.run_until_current(old, async {
                panic!("obsolete work must not be started");
            }).await.is_none());
            assert_eq!(coordinator.run_until_current(current, async { 42 }).await, Some(42));
            let (next, _) = coordinator.begin_navigation();
            assert!(coordinator.run_until_current(current, async { 7 }).await.is_none());
            assert_eq!(coordinator.run_until_current(next, async { 8 }).await, Some(8));
            let (after_eof, _) = coordinator.begin_navigation_from_eof(next, "new", false).unwrap();
            assert!(coordinator.run_until_current(next, async { 9 }).await.is_none());
            assert_eq!(coordinator.run_until_current(after_eof, async { 10 }).await, Some(10));
        });
    }

    #[test]
    fn cancellation_identity_belongs_only_to_the_old_attempt_and_cannot_clear_a_new_request() {
        let coordinator = PlaybackLoadCoordinator::new();
        let first = coordinator.begin_request("playlist.m3u".to_string(), Some("desktop-open-1".to_string()));
        coordinator.update_target(first, "canonical-entry.mp4".to_string());
        let (stopped, cancelled) = coordinator.cancel();
        let payload = serde_json::to_value(&cancelled).unwrap();
        assert_eq!(payload["generation"], first);
        assert_eq!(payload["playbackKey"], "canonical-entry.mp4");
        assert_eq!(payload["requestId"], "desktop-open-1");

        let latest = coordinator.begin_request("new-source.mp4".to_string(), Some("desktop-open-2".to_string()));
        let mut notifications = Vec::new();
        assert!(coordinator.execute_if_current(stopped, || notifications.push(cancelled)).is_none());
        assert!(notifications.is_empty());
        assert_eq!(coordinator.current(), latest);
        let (_, cancelled) = coordinator.cancel();
        assert_eq!(cancelled.generation, latest);
        assert_eq!(cancelled.playback_key.as_deref(), Some("new-source.mp4"));
        assert_eq!(cancelled.request_id.as_deref(), Some("desktop-open-2"));
    }

    #[test]
    fn a_navigation_attempt_does_not_reuse_a_previous_desktop_request_id() {
        let coordinator = PlaybackLoadCoordinator::new();
        coordinator.begin_request("A.mp4".to_string(), Some("desktop-open-1".to_string()));
        let (navigation, epoch) = coordinator.begin_navigation();
        coordinator.advance_navigation_target(epoch, "B.mp4".to_string());
        let (_, cancelled) = coordinator.cancel();
        assert_eq!(cancelled.generation, navigation);
        assert_eq!(cancelled.playback_key.as_deref(), Some("B.mp4"));
        assert!(cancelled.request_id.is_none());
    }
}
