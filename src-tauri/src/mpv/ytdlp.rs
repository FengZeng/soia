use crate::ytdlp::ResolvedMedia;
use crate::core::playback_service::PlaybackOutputTarget;
use crate::core::state::YoutubeControls;
use std::sync::Arc;

const GATEWAY_UNAVAILABLE: &str = "Could not open YtResolver media through the Soia media gateway.";

// The tracks share a final HTTP status. A paused entry can outlive another
// set of signed links, so leave a pending denial armed until playback resumes.
pub(super) enum StreamRecovery {
    Inactive,
    Watching(Arc<crate::ytdlp::resolver::Attempt>),
    Waiting { status: u16, position: Option<f64> },
    Recovering,
}

impl StreamRecovery {
    pub(super) fn check(
        &mut self, position: Option<f64>,
        recover: impl FnOnce(u16, Option<f64>) -> Option<bool>,
    ) {
        if let Self::Watching(attempt) = self {
            let Some(status) = attempt.denial_status() else { return; };
            *self = Self::Waiting { status, position };
        }
        if let Self::Waiting { status, position } = *self {
            if let Some(started) = recover(status, position) {
                *self = if started { Self::Recovering } else { Self::Inactive };
            }
        }
    }

    // A failed seek with keep-open=yes can jump to duration before EOF. Keep
    // the user's target, including a subsequent seek while still paused.
    pub(super) fn accept_position(&mut self, value: f64, duration: f64) -> bool {
        if let Self::Waiting { position, .. } = self {
            if !value.is_finite() || value < 0.0 || (duration > 0.0 && value >= duration) {
                return false;
            }
            *position = Some(value);
        }
        !self.recovering()
    }

    pub(super) fn blocks_eof(&self) -> bool { matches!(self, Self::Waiting { .. } | Self::Recovering) }

    pub(super) fn waiting(&self) -> bool { matches!(self, Self::Waiting { .. }) }

    pub(super) fn recovering(&self) -> bool { matches!(self, Self::Recovering) }
}

// None keeps the single retry armed for a later Play on the local output.
pub(super) fn resume_local(
    output: PlaybackOutputTarget, controls: Option<YoutubeControls>, observed: Option<f64>,
    recover: impl FnOnce(Option<f64>) -> bool,
) -> Option<bool> {
    if output != PlaybackOutputTarget::LocalMpv { return None; }
    let Some(controls) = controls else { return Some(false); };
    if !controls.auto_play { return None; }
    Some(recover(controls.seek_target.or(observed)))
}

pub(crate) struct ResolvedMpvMedia {
    pub(crate) retry: Option<crate::ytdlp::resolver::Retry>,
    pub(crate) preview: Option<crate::ytdlp::storyboard::PreviewSource>,
    pub(crate) url: String,
    pub(crate) title: Option<String>,
    pub(crate) is_live_playback: bool,
}

/// Remote media must stay behind the gateway for redirect checks, headers and denial tracking.
pub(crate) fn adapt(resolved: ResolvedMedia) -> Result<ResolvedMpvMedia, String> {
    let retry = resolved.retry.as_ref();
    let urls = if retry.is_some_and(|retry| retry.is_remote()) {
        crate::media_gateway::create_loopback_media_urls(&resolved.streams, retry).ok_or(GATEWAY_UNAVAILABLE)?
    } else {
        resolved.streams.iter().map(|stream| {
            crate::media_gateway::create_loopback_media_urls(std::slice::from_ref(stream), retry)
                .and_then(|mut urls| urls.pop())
                .unwrap_or_else(|| stream.url.clone())
        }).collect()
    };
    let url = match urls.as_slice() {
        [] => return Err(GATEWAY_UNAVAILABLE.into()),
        [url] => url.clone(),
        _ => build_edl_url(&urls),
    };
    Ok(ResolvedMpvMedia {
        retry: resolved.retry,
        preview: resolved.preview,
        url,
        title: resolved.title,
        is_live_playback: resolved.is_live_playback,
    })
}

fn build_edl_url(urls: &[String]) -> String {
    let mut edl = String::from("edl://");
    for url in urls {
        edl.push_str(&format!(
            "!new_stream;!no_clip;!no_chapters;%{}%{};",
            url.len(),
            url
        ));
    }
    edl.trim_end_matches(';').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn youtube_denial_waits_for_resume_and_retires_both_tracks_once() {
        let media = crate::ytdlp::youtube_test_media("https://example.org/v", "https://example.org/a", false);
        let attempt = media.retry.unwrap().youtube_attempt().unwrap();
        let mut recovery = StreamRecovery::Watching(attempt);
        recovery.check(None, |_, _| panic!("healthy playback"));
        assert!(!recovery.blocks_eof());
        media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
        recovery.check(Some(18.352), |_, _| None);
        assert!(recovery.blocks_eof());
        assert!(!recovery.recovering());
        recovery.check(None, |status, position| Some(status == 403 && position == Some(18.352)));
        assert!(recovery.recovering());
        media.streams[1].resolver_track.as_ref().unwrap().final_status(403);
        recovery.check(None, |_, _| panic!("duplicate retry"));
    }

    #[test]
    fn paused_denied_seek_resumes_at_requested_target_even_if_time_pos_skips_it() {
        use crate::core::state::{PlaybackStatePublisher, YoutubePlayback};
        let media = crate::ytdlp::youtube_test_media("https://example.org/v", "https://example.org/a", false);
        let attempt = media.retry.unwrap().youtube_attempt().unwrap();
        let playback = PlaybackStatePublisher::new();
        playback.update(|snapshot| {
            snapshot.mpv_generation = 1;
            snapshot.youtube = Some(YoutubePlayback::new(attempt.clone(), true));
            snapshot.position = 0.6;
            snapshot.duration = 180.0;
        });
        playback.observe_local_pause(true);
        let mut recovery = StreamRecovery::Watching(attempt);
        let result = playback.dispatch_local_seek(|_| 170.0, || {
            assert_eq!(playback.youtube_controls(1).unwrap().seek_target, Some(170.0));
            for stream in &media.streams {
                stream.resolver_track.as_ref().unwrap().final_status(403);
            }
            Ok::<_, ()>(())
        });
        assert!(result.unwrap().is_none());
        // Delayed libmpv events: 403, SEEK, RESTART, SEEK, RESTART, time-pos=180.
        recovery.check(Some(0.6), |_, position| {
            resume_local(PlaybackOutputTarget::LocalMpv, playback.youtube_controls(1), position, |_| panic!("paused"))
        });
        playback.finish_youtube_seek(1, 170.0);
        playback.finish_youtube_seek(1, 170.0);
        assert!(!recovery.accept_position(180.0, 180.0));
        assert!(recovery.blocks_eof());
        let paused = playback.update(|snapshot| snapshot.set_youtube_refresh(Some(1)));
        assert_eq!((paused.position, paused.buffered_position, paused.is_playing), (170.0, 170.0, false));
        assert!(playback.set_refresh_paused(false).unwrap().1.is_playing);
        recovery.check(Some(180.0), |status, position| {
            resume_local(PlaybackOutputTarget::LocalMpv, playback.youtube_controls(1), position, |target| {
                assert_eq!((status, target), (403, Some(170.0)));
                true
            })
        });
        assert!(recovery.recovering() && recovery.blocks_eof());
        assert!(!recovery.accept_position(0.0, 180.0));
    }

    #[test]
    fn youtube_cast_does_not_consume_the_local_retry_before_return_and_play() {
        let media = crate::ytdlp::youtube_test_media("https://example.org/v", "https://example.org/a", false);
        let mut recovery = StreamRecovery::Watching(media.retry.unwrap().youtube_attempt().unwrap());
        media.streams[0].resolver_track.as_ref().unwrap().final_status(403);
        let cast = PlaybackOutputTarget::Cast { session_id: "receiver".into() };
        let mut controls = YoutubeControls { auto_play: true, seek_target: None };
        recovery.check(Some(15.0), |_, pos| {
            resume_local(cast, Some(controls), pos, |_| panic!("retry during cast"))
        });
        assert!(recovery.waiting() && recovery.blocks_eof());
        controls.auto_play = false;
        controls.seek_target = Some(91.5);
        recovery.check(None, |_, pos| {
            resume_local(PlaybackOutputTarget::LocalMpv, Some(controls), pos, |_| panic!("auto-play on disconnect"))
        });
        assert!(recovery.waiting());
        controls.auto_play = true;
        recovery.check(None, |status, pos| {
            resume_local(PlaybackOutputTarget::LocalMpv, Some(controls), pos, |target| {
                assert_eq!((status, target), (403, Some(91.5)));
                true
            })
        });
        assert!(recovery.recovering());
        recovery.check(None, |_, _| panic!("retry consumed twice"));
    }

    #[test]
    fn a_later_paused_seek_replaces_the_target_and_a_stale_retry_releases_eof() {
        let media = crate::ytdlp::youtube_test_media("https://example.org/v", "https://example.org/a", false);
        let mut recovery = StreamRecovery::Watching(media.retry.unwrap().youtube_attempt().unwrap());
        assert!(recovery.accept_position(180.0, 180.0));
        assert!(!recovery.blocks_eof());
        media.streams[1].resolver_track.as_ref().unwrap().final_status(410);
        recovery.check(Some(18.0), |_, _| None);
        assert!(recovery.accept_position(90.0, 180.0));
        assert!(!recovery.accept_position(f64::NAN, 180.0));
        recovery.check(None, |status, position| {
            assert_eq!((status, position), (410, Some(90.0)));
            Some(false)
        });
        assert!(!recovery.blocks_eof());
        assert!(recovery.accept_position(180.0, 180.0));
    }
}
