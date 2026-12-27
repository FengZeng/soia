//! Translate mpv URLs into active download meters. Only playback activation
//! selects sources for the UI. Reading a source alone does not select it.
use super::registry::with_media_sources;
use super::{is_loopback_media_url, DownloadSpeedMeter, DownloadSpeedMeterHandle, MediaSourceBackend};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use url::Url;

type Backend = Arc<dyn MediaSourceBackend>;

// An mpv entry identifies a load, even when a later load reuses the same SMB URL.
struct PlaybackSources {
    entry_id: i64,
    active: Vec<Backend>,
    at_eof: Vec<Weak<dyn MediaSourceBackend>>,
}

static ACTIVE_MEDIA_SOURCES: Mutex<Option<PlaybackSources>> = Mutex::new(None);

fn active_backends() -> Option<Vec<Backend>> {
    let sources = ACTIVE_MEDIA_SOURCES.lock().ok()?;
    let active = &sources.as_ref()?.active;
    (!active.is_empty()).then(|| active.clone())
}

pub(crate) fn stop_playback_sources() {
    let _ = ACTIVE_MEDIA_SOURCES.lock().unwrap_or_else(|p| p.into_inner()).take();
}

fn finish_playback_entry(entry_id: i64, redirect: Option<i64>) -> bool {
    let mut sources = ACTIVE_MEDIA_SOURCES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(current) = sources.as_mut().filter(|s| s.entry_id == entry_id) else { return false; };
    if let Some(next) = redirect {
        current.entry_id = next;
    } else {
        *sources = None;
    }
    true
}

// keep-open=yes allows seeking back from EOF. Until then retain no file handles
// or registry pins. A late EOF/seek for a replaced entry must not touch its successor.
fn set_playback_entry_eof(entry_id: i64, eof: bool) {
    let mut sources = ACTIVE_MEDIA_SOURCES.lock().unwrap_or_else(|p| p.into_inner());
    let Some(current) = sources.as_mut().filter(|s| s.entry_id == entry_id) else { return; };
    if eof && !current.active.is_empty() {
        current.at_eof = current.active.iter().map(Arc::downgrade).collect();
        current.active.clear();
    } else if !eof && !current.at_eof.is_empty() {
        current.active = current.at_eof.drain(..).filter_map(|source| source.upgrade()).collect();
    }
}

/// Follows the START_FILE / END_FILE pairs of one mpv client. A native playlist
/// can insert several entries, each of which can in turn be another playlist.
#[derive(Default)]
pub(crate) struct PlaybackEntries {
    current: Option<i64>,
    redirect_from: Option<i64>,
    remaining: u64,
    at_eof: bool,
    replay: ReplaySeek,
}

#[derive(Default)]
enum ReplaySeek {
    #[default]
    Idle,
    Seeking,
    VerifyAt(Instant),
}

pub(crate) enum PlaybackEntryEnd {
    Finished,
    Redirect(i32),
    Stopped,
}

impl PlaybackEntries {
    // In the same order as mpv's video/audio diagnostics. An absent track
    // is different from a track with no recent bytes (e.g. during a stall).
    pub(crate) fn youtube_kbps(&self) -> (Option<f64>, Option<f64>) {
        self.sampled_rates().1
    }

    // Diagnostics are best effort. Don't wait behind a transfer or walk each
    // two-second window twice to get aggregate and per-track rates.
    pub(crate) fn sampled_rates(&self) -> (Option<f64>, (Option<f64>, Option<f64>)) {
        let mut rates = (None, None);
        let Some(entry_id) = self.current else { return (None, rates); };
        let Ok(sources) = ACTIVE_MEDIA_SOURCES.try_lock() else { return (None, rates); };
        let Some(current) = sources.as_ref().filter(|s| s.entry_id == entry_id) else { return (None, rates); };
        let mut total = (!current.active.is_empty()).then_some(0.0);
        for backend in &current.active {
            let bytes = backend.download_speed_meter().try_lock().ok().map(|meter| meter.speed_bps());
            total = total.zip(bytes).map(|(sum, n)| sum + n);
            let rate = match backend.youtube_track() {
                Some("video") => &mut rates.0,
                Some("audio") => &mut rates.1,
                _ => continue,
            };
            *rate = bytes.map(|n| n * 0.008);
        }
        (total, rates)
    }

    pub(crate) fn hls_live_status(&self) -> Option<bool> {
        let entry_id = self.current?;
        let sources = ACTIVE_MEDIA_SOURCES.lock().ok()?;
        let current = sources.as_ref().filter(|s| s.entry_id == entry_id)?;
        current.active.iter().filter_map(|source| source.hls_live_status()).max()
    }

    pub(crate) fn start(&mut self, id: Option<i64>) {
        if let Some(previous) = self.redirect_from.take() {
            // Use the actual START_FILE ID. A replacement load has already
            // switched owners, so it must not inherit any remaining siblings.
            if !finish_playback_entry(previous, id) || id.is_none() {
                self.remaining = 0;
            } else if let Some(id) = id {
                set_playback_entry_eof(id, false);
            }
        }
        self.current = id;
        self.at_eof = false;
        self.replay = ReplaySeek::Idle;
    }

    pub(crate) fn matches_entry(&self, id: i64) -> bool {
        self.current.is_none_or(|current| current == id)
    }

    pub(crate) fn end(&mut self, id: i64, reason: PlaybackEntryEnd) {
        if self.current != Some(id) {
            return;
        }
        match reason {
            PlaybackEntryEnd::Stopped => return self.idle(),
            PlaybackEntryEnd::Redirect(count) => {
                self.remaining = self.remaining.saturating_add(count.max(0) as u64);
            }
            PlaybackEntryEnd::Finished => {}
        }
        self.current = None;
        self.replay = ReplaySeek::Idle;
        if self.remaining > 0 {
            self.remaining -= 1;
            self.redirect_from = Some(id);
        } else {
            finish_playback_entry(id, None);
        }
    }

    pub(crate) fn idle(&mut self) {
        if let Some(id) = self.current.or(self.redirect_from) {
            finish_playback_entry(id, None);
        }
        *self = Self::default();
    }

    pub(crate) fn seek(&mut self) {
        if self.at_eof || !matches!(self.replay, ReplaySeek::Idle) {
            self.replay = ReplaySeek::Seeking;
        }
    }

    pub(crate) fn restart(&mut self, now: Instant, read_eof: impl FnOnce() -> Option<bool>) -> Option<bool> {
        if !matches!(self.replay, ReplaySeek::Seeking) {
            return None;
        }
        // keep-open can briefly report eof-reached=false when seeking past
        // the end, with no matching true notification after PLAYBACK_RESTART.
        let eof = read_eof().unwrap_or(self.at_eof);
        self.replay = if eof {
            ReplaySeek::Idle
        } else {
            // Even a synchronous read can race mpv's final EOF update. Check
            // once more on a later event or the event loop's regular timeout.
            ReplaySeek::VerifyAt(now + Duration::from_millis(25))
        };
        self.set_eof(eof);
        Some(eof)
    }

    pub(crate) fn recheck_replay(&mut self, now: Instant, read_eof: impl FnOnce() -> Option<bool>) -> bool {
        if !matches!(self.replay, ReplaySeek::VerifyAt(deadline) if now >= deadline) {
            return false;
        }
        self.replay = ReplaySeek::Idle;
        if read_eof() != Some(true) {
            return false;
        }
        self.set_eof(true);
        true
    }

    pub(crate) fn observe_eof(&mut self, eof: bool, read_eof: impl FnOnce() -> Option<bool>) -> bool {
        // Property events can also be queued behind PLAYBACK_RESTART.
        if !eof && self.at_eof && (matches!(self.replay, ReplaySeek::Seeking) || read_eof() == Some(true)) {
            return true;
        }
        if eof {
            self.replay = ReplaySeek::Idle;
        }
        self.set_eof(eof);
        eof
    }

    fn set_eof(&mut self, eof: bool) {
        self.at_eof = eof;
        // A sibling may need a different child URL after this file reaches EOF.
        if let Some(id) = self.current.filter(|_| self.remaining == 0) {
            set_playback_entry_eof(id, eof);
        }
    }
}

pub(crate) fn network_disc_device(url: &str) -> Option<(&'static str, &str)> {
    [("dvd://longest/", "soia-dvd"), ("bluray://longest/", "soia-bluray")]
        .into_iter()
        .find_map(|(prefix, protocol)| {
            let device_url = url.strip_prefix(prefix)?;
            is_loopback_media_url(device_url).then_some((protocol, device_url))
        })
}

fn media_sources_for_playback_url(url: &str) -> Vec<Backend> {
    let urls = if url.starts_with("edl://") {
        edl_stream_urls(url)
    } else if let Some((_, device_url)) = network_disc_device(url) {
        vec![device_url]
    } else {
        vec![url]
    };
    urls.into_iter()
        .filter_map(media_source_for_loopback_url)
        .fold(Vec::new(), |mut backends, backend| {
            if !backends.iter().any(|existing| Arc::ptr_eq(existing, &backend)) {
                backends.push(backend);
            }
            backends
        })
}

fn media_source_for_loopback_url(url: &str) -> Option<Backend> {
    let target = Url::parse(url).ok()?.path().to_string();
    let token = target.strip_prefix("/stream/")?.trim();
    with_media_sources(|sources| sources.get_loopback(token))
}

fn edl_stream_urls(value: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut rest = value.strip_prefix("edl://").unwrap_or(value);
    while let Some(marker_start) = rest.find('%') {
        rest = &rest[marker_start + 1..];
        let Some(length_end) = rest.find('%') else {
            break;
        };
        let Ok(length) = rest[..length_end].parse::<usize>() else {
            continue;
        };
        rest = &rest[length_end + 1..];
        if rest.len() < length {
            break;
        }
        let (url, remaining) = rest.split_at(length);
        urls.push(url);
        rest = remaining;
    }
    urls
}

pub(crate) struct DownloadSpeedActivation {
    backends: Vec<Backend>,
    generation: DownloadSpeedGeneration,
}

impl DownloadSpeedActivation {
    pub(crate) fn bind_diagnostics(&self, trace: Option<crate::diagnostics::GatewayTrace>) {
        for backend in &self.backends {
            if let Ok(mut meter) = backend.download_speed_meter().lock() {
                meter.trace = trace.clone();
            }
        }
    }

    // Until mpv accepts the load, keep the previous entry active and hold the
    // new sources here. A rejected load rolls back its meter changes on drop.
    pub(crate) fn commit(self, entry_id: Option<i64>) {
        let next = entry_id.filter(|_| !self.backends.is_empty()).map(|entry_id| PlaybackSources {
            entry_id,
            active: self.backends,
            at_eof: Vec::new(),
        });
        *ACTIVE_MEDIA_SOURCES.lock().unwrap_or_else(|p| p.into_inner()) = next;
        self.generation.commit();
    }
}

pub(crate) struct DownloadSpeedGeneration {
    previous_meters: Vec<(DownloadSpeedMeterHandle, DownloadSpeedMeter)>,
    committed: bool,
}

impl DownloadSpeedGeneration {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DownloadSpeedGeneration {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (meter, previous_meter) in self.previous_meters.drain(..) {
            if let Ok(mut current_meter) = meter.lock() {
                *current_meter = previous_meter;
            }
        }
    }
}

pub(crate) fn download_speed_bps() -> f64 {
    active_backends()
        .map(|backends| {
            backends
                .iter()
                .filter_map(|backend| {
                    backend
                        .download_speed_meter()
                        .lock()
                        .ok()
                        .map(|meter| meter.speed_bps())
                })
                .sum()
        })
        .unwrap_or(0.0)
}

pub(crate) fn begin_download_speed_activation(url: &str) -> DownloadSpeedActivation {
    let backends = media_sources_for_playback_url(url);
    let generation = reset_meters(&backends, None);
    DownloadSpeedActivation { backends, generation }
}

pub(crate) fn begin_download_speed_generation() -> Option<DownloadSpeedGeneration> {
    // A replay seek can start reads before the event client sees SEEK. Reset
    // those meters now without pinning an idle source if the command fails.
    let (backends, seek) = {
        let sources = ACTIVE_MEDIA_SOURCES.lock().ok()?;
        let current = sources.as_ref()?;
        if current.active.is_empty() {
            (current.at_eof.iter().filter_map(Weak::upgrade).collect(), None)
        } else {
            (current.active.clone(), Some(Instant::now()))
        }
    };
    let generation = reset_meters(&backends, seek);
    (!generation.previous_meters.is_empty()).then_some(generation)
}

fn reset_meters(backends: &[Backend], seek: Option<Instant>) -> DownloadSpeedGeneration {
    let previous_meters = backends
        .iter()
        .filter_map(|backend| {
            let meter = backend.download_speed_meter().clone();
            let previous_meter = meter.lock().ok().map(|mut current_meter| {
                let previous_meter = current_meter.clone();
                if let Some(at) = seek {
                    current_meter.begin_seek(at);
                } else {
                    current_meter.begin_generation();
                }
                previous_meter
            });
            previous_meter.map(|previous_meter| (meter, previous_meter))
        })
        .collect::<Vec<_>>();
    DownloadSpeedGeneration { previous_meters, committed: false }
}

#[cfg(test)]
pub(super) static PLAYBACK_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::listener::LOOPBACK_MEDIA_BASE_URL;
    use crate::media_gateway::metrics::DownloadSpeedRecorder;
    use crate::media_gateway::registry::{remove_media_sources, simulate_idle_cleanup};
    use crate::media_gateway::{
        create_loopback_http_media_url_with_options, create_loopback_smb_media_url,
        HttpSourceOptions,
    };

    fn with_playback(test: impl FnOnce(&str, &mut PlaybackEntries)) {
        let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let url = create_loopback_smb_media_url("smb://nas.test/share/playback-entries.mkv").unwrap();
        begin_download_speed_activation(&url).commit(Some(1));
        let mut entries = PlaybackEntries::default();
        entries.start(Some(1));
        test(&url, &mut entries);
        stop_playback_sources();
        remove_media_sources([url.split_once("/stream/").unwrap().1.to_owned()]);
    }

    #[test]
    fn keep_open_forward_seek_stays_idle_even_if_eof_false_arrives_after_restart() {
        with_playback(|url, entries| {
            assert!(entries.observe_eof(true, || unreachable!()));
            // libmpv: EOF, seek +5, eof-reached=0, PLAYBACK_RESTART with
            // eof-reached=yes. No new true notification follows.
            entries.seek();
            assert!(entries.observe_eof(false, || unreachable!()));
            assert_eq!(entries.restart(Instant::now(), || Some(true)), Some(true));
            assert!(active_backends().is_none());

            // Repeated seeks can omit the property event or deliver it late.
            entries.seek();
            assert_eq!(entries.restart(Instant::now(), || Some(true)), Some(true));
            assert!(entries.observe_eof(false, || Some(true)));
            assert!(active_backends().is_none());
            simulate_idle_cleanup(&[url]);
            assert!(media_source_for_loopback_url(url).is_none());
        });
    }

    #[test]
    fn replay_checks_a_transient_false_at_restart_once_and_only_for_the_latest_seek() {
        with_playback(|_, entries| {
            let now = Instant::now();
            let later = now + Duration::from_secs(1);
            entries.seek();
            assert_eq!(entries.restart(now, || unreachable!()), None);
            entries.observe_eof(true, || unreachable!());
            entries.seek();
            assert_eq!(entries.restart(now, || Some(false)), Some(false));
            assert!(!entries.recheck_replay(now, || unreachable!()));

            entries.seek();
            assert!(!entries.recheck_replay(later, || unreachable!()));
            assert_eq!(entries.restart(later, || Some(false)), Some(false));
            assert!(entries.recheck_replay(later + Duration::from_secs(1), || Some(true)));
            assert!(active_backends().is_none());
            assert!(!entries.recheck_replay(later + Duration::from_secs(2), || unreachable!()));
        });
    }

    #[test]
    fn replay_recheck_cannot_affect_a_replacement_or_survive_idle() {
        with_playback(|url, entries| {
            let now = Instant::now();
            let later = now + Duration::from_secs(1);
            entries.observe_eof(true, || unreachable!());
            entries.seek();
            entries.restart(now, || Some(false));
            begin_download_speed_activation(url).commit(Some(2));
            entries.end(1, PlaybackEntryEnd::Stopped);
            entries.start(Some(2));
            assert!(!entries.recheck_replay(later, || unreachable!()));
            assert!(active_backends().is_some());
            entries.observe_eof(true, || unreachable!());
            entries.seek();
            entries.restart(now, || Some(false));
            entries.idle();
            assert!(!entries.recheck_replay(later, || unreachable!()));
            assert!(active_backends().is_none());
        });
    }

    #[test]
    fn cached_seeks_keep_the_reader_until_replaced_without_carrying_old_bytes() {
        with_playback(|_, entries| {
            let meter = active_backends().unwrap()[0].download_speed_meter().clone();
            let reader = DownloadSpeedRecorder::new(meter.clone());
            let before = Instant::now();
            reader.record_transfer(1024, before, before);
            let rejected = begin_download_speed_generation().unwrap();
            drop(rejected);
            assert!(entries.sampled_rates().0.unwrap() > 0.0);
            for _ in 0..2 {
                begin_download_speed_generation().unwrap().commit();
            }
            reader.record_transfer(1024, before, Instant::now());
            assert_eq!(entries.sampled_rates().0, Some(0.0));
            let now = Instant::now();
            reader.record_transfer(1024, now, now);
            assert!(entries.sampled_rates().0.unwrap() > 0.0);

            begin_download_speed_generation().unwrap().commit();
            let replacement = DownloadSpeedRecorder::new(meter.clone());
            let now = Instant::now();
            replacement.record_transfer(1024, now, now);
            reader.record_transfer(1024 * 1024, now, now);
            assert!(entries.sampled_rates().0.unwrap() <= 4096.0);
            let _busy = meter.lock().unwrap();
            assert_eq!(entries.sampled_rates().0, None);
        });
    }

    #[test]
    fn replay_seek_resets_meters_before_reads_and_rolls_back_a_rejected_command() {
        with_playback(|_, entries| {
            let meter = active_backends().unwrap()[0].download_speed_meter().clone();
            let old = DownloadSpeedRecorder::new(meter.clone());
            let record = |recorder: &DownloadSpeedRecorder| {
                let now = Instant::now();
                recorder.record_transfer(1024, now, now);
            };
            record(&old);
            assert!(download_speed_bps() > 0.0);
            entries.observe_eof(true, || unreachable!());
            let rejected = begin_download_speed_generation().unwrap();
            assert_eq!(meter.lock().unwrap().speed_bps(), 0.0);
            drop(rejected);
            assert!(meter.lock().unwrap().speed_bps() > 0.0);
            assert!(active_backends().is_none());

            let accepted = begin_download_speed_generation().unwrap();
            let replay = DownloadSpeedRecorder::new(meter);
            accepted.commit();
            entries.seek();
            // Seeking back after a forward seek can produce only SEEK and RESTART.
            let now = Instant::now();
            assert_eq!(entries.restart(now, || Some(false)), Some(false));
            assert!(!entries.recheck_replay(now + Duration::from_secs(1), || Some(false)));
            record(&old);
            assert_eq!(download_speed_bps(), 0.0);
            record(&replay);
            assert!(download_speed_bps() > 0.0);
        });
    }

    #[test]
    fn native_m3u_redirect_keeps_the_parent_until_the_last_item_finishes() {
        with_playback(|url, entries| {
            // libmpv: END(1, REDIRECT, count=2), START(2), END(2, EOF), START(3).
            entries.end(1, PlaybackEntryEnd::Redirect(2));
            entries.start(Some(2));
            entries.observe_eof(true, || unreachable!());
            entries.end(2, PlaybackEntryEnd::Finished);
            simulate_idle_cleanup(&[url]);
            assert!(media_source_for_loopback_url(url).is_some());
            entries.start(Some(3));
            entries.end(2, PlaybackEntryEnd::Finished);
            assert!(active_backends().is_some());
            entries.observe_eof(true, || unreachable!());
            assert!(active_backends().is_none());
            entries.end(3, PlaybackEntryEnd::Finished);
            assert!(begin_download_speed_generation().is_none());
            simulate_idle_cleanup(&[url]);
            assert!(media_source_for_loopback_url(url).is_none());
        });
    }

    #[test]
    fn native_m3u_nested_redirect_and_failed_item_follow_actual_start_ids() {
        with_playback(|_, entries| {
            entries.end(1, PlaybackEntryEnd::Redirect(2));
            entries.start(Some(2));
            entries.end(2, PlaybackEntryEnd::Redirect(2));
            entries.start(Some(4));
            entries.end(4, PlaybackEntryEnd::Finished); // failed before FILE_LOADED
            entries.start(Some(5));
            entries.end(5, PlaybackEntryEnd::Finished);
            entries.start(Some(3));
            assert!(active_backends().is_some());
            entries.end(3, PlaybackEntryEnd::Finished);
            assert!(active_backends().is_none());
        });
    }

    #[test]
    fn pending_redirects_end_on_stop_idle_or_replacement_of_the_same_url() {
        with_playback(|url, entries| {
            entries.end(1, PlaybackEntryEnd::Redirect(3));
            entries.start(Some(2));
            entries.end(2, PlaybackEntryEnd::Stopped);
            assert!(active_backends().is_none());

            begin_download_speed_activation(url).commit(Some(5));
            entries.start(Some(5));
            entries.end(5, PlaybackEntryEnd::Redirect(2));
            entries.idle();
            assert!(active_backends().is_none());

            begin_download_speed_activation(url).commit(Some(8));
            entries.start(Some(8));
            entries.end(8, PlaybackEntryEnd::Redirect(2));
            begin_download_speed_activation(url).commit(Some(11));
            entries.start(Some(11));
            entries.end(8, PlaybackEntryEnd::Stopped);
            assert!(active_backends().is_some());
            entries.end(11, PlaybackEntryEnd::Finished);
            assert!(active_backends().is_none());
        });
    }

    #[test]
    fn registering_other_loopback_sources_keeps_the_active_playback_meter() {
        let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let player = create_loopback_smb_media_url("smb://nas.test/video/playing.mkv").unwrap();
        let active = media_source_for_loopback_url(&player).unwrap();
        begin_download_speed_activation(&player).commit(Some(1));

        let smb = create_loopback_smb_media_url("smb://nas.test/video/other.mkv").unwrap();
        let webdav = create_loopback_http_media_url_with_options(
            "https://nas.test/dav/other.mkv",
            HttpSourceOptions {
                basic_auth: Some(("fixture".to_owned(), "secret".to_owned())),
                ..Default::default()
            },
        ).unwrap();
        for url in [&smb, &webdav] {
            let other = media_source_for_loopback_url(url).unwrap();
            assert!(!Arc::ptr_eq(active.download_speed_meter(), other.download_speed_meter()));
        }

        let generation = begin_download_speed_generation().unwrap();
        assert_eq!(generation.previous_meters.len(), 1);
        assert!(Arc::ptr_eq(&generation.previous_meters[0].0, active.download_speed_meter()));

        stop_playback_sources();
        remove_media_sources([player, smb, webdav].map(|url| {
            Url::parse(&url).unwrap().path().strip_prefix("/stream/").unwrap().to_owned()
        }));
    }

    #[test]
    fn stopped_failed_and_finished_smb_entries_can_expire_and_reopen() {
        let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let open = || create_loopback_smb_media_url("smb://nas.test/share/finished.mkv").unwrap();
        for id in 1..=3 {
            let url = open();
            begin_download_speed_activation(&url).commit(Some(id));
            simulate_idle_cleanup(&[&url]);
            assert_eq!(open(), url);
            match id {
                1 => stop_playback_sources(),
                2 => { finish_playback_entry(id, None); } // END_FILE before FILE_LOADED
                _ => set_playback_entry_eof(id, true),
            }
            assert!(active_backends().is_none());
            simulate_idle_cleanup(&[&url]);
            assert!(media_source_for_loopback_url(&url).is_none());
            let reopened = open();
            assert_ne!(reopened, url);
            set_playback_entry_eof(id, false);
            assert!(active_backends().is_none());
            remove_media_sources([reopened.split_once("/stream/").unwrap().1.to_string()]);
        }
        stop_playback_sources();
    }

    #[test]
    fn late_end_failed_replace_and_keep_open_replay_respect_the_playing_entry() {
        let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let url = create_loopback_smb_media_url("smb://nas.test/share/replay.mkv").unwrap();
        begin_download_speed_activation(&url).commit(Some(11));
        begin_download_speed_activation(&url).commit(Some(12));
        drop(begin_download_speed_activation("/local/rejected.mp4"));
        finish_playback_entry(11, None);
        set_playback_entry_eof(11, true);
        assert!(active_backends().is_some());
        set_playback_entry_eof(12, true);
        assert!(active_backends().is_none());
        set_playback_entry_eof(12, false);
        assert!(active_backends().is_some());
        finish_playback_entry(12, Some(13));
        finish_playback_entry(12, None);
        assert!(active_backends().is_some());
        finish_playback_entry(13, None);
        assert!(active_backends().is_none());
        remove_media_sources([url.split_once("/stream/").unwrap().1.to_string()]);
    }

    #[test]
    fn edl_stream_urls_extracts_each_embedded_proxy_url() {
        let video = "http://127.0.0.1:31000/stream/video-token";
        let audio = "http://127.0.0.1:31000/stream/audio-token";
        let edl = format!(
            "edl://!new_stream;%{}%{};!new_stream;%{}%{}",
            video.len(),
            video,
            audio.len(),
            audio,
        );

        assert_eq!(edl_stream_urls(&edl), vec![video, audio]);
    }
}
