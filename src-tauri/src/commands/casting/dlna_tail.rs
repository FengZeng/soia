use super::CAST_STATUS_POLL_INTERVAL;
use crate::casting::{CastReceiverStatus, DlnaMediaStatus};
use crate::commands::navigation::CastEndEvidence;
use crate::protocol::CastPhaseDto;
use std::time::{Duration, Instant};

const TAIL_CONFIRMATION: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct DlnaPlayingTail {
    previous: Option<TailSample>,
    stalled: Option<StalledTail>,
}

#[derive(Clone, Copy)]
struct TailSample {
    position: f64,
    duration: f64,
    observed_at: Instant,
}

struct StalledTail {
    since: Instant,
    delivery: u64,
}

impl TailSample {
    fn from_receiver(sample: &CastReceiverStatus) -> Option<Self> {
        let position = sample.position?;
        let duration = sample.duration?;
        let observed_at = sample.observed_at?;
        (sample.phase == CastPhaseDto::Playing
            && sample.dlna_media_status == DlnaMediaStatus::CurrentMedia
            && !sample.media_replaced
            && position.is_finite()
            && duration.is_finite()
            && position > 0.0
            && position.fract() == 0.0
            && duration.fract() == 0.0)
            .then_some(Self { position, duration, observed_at })
    }
}

impl DlnaPlayingTail {
    pub(super) fn observe(
        &mut self,
        sample: &CastReceiverStatus,
        delivery: impl FnOnce() -> Option<u64>,
    ) -> Option<CastEndEvidence> {
        let Some(current) = TailSample::from_receiver(sample) else {
            *self = Self::default();
            return None;
        };
        let previous = self.previous.replace(current).filter(|previous| {
            previous.duration == current.duration
                && current.observed_at > previous.observed_at
                && current.observed_at.duration_since(previous.observed_at) <= CAST_STATUS_POLL_INTERVAL
        });
        let delivery = (previous.is_some() && current.duration - current.position == 1.0)
            .then(delivery).flatten();
        self.stalled = match (previous, delivery) {
            (Some(previous), Some(delivery)) if current.position - previous.position == 1.0 => {
                Some(StalledTail { since: current.observed_at, delivery })
            }
            (Some(previous), Some(delivery)) if current.position == previous.position => {
                self.stalled.take().filter(|stalled| stalled.delivery == delivery)
            }
            _ => None,
        };
        let stalled = self.stalled.as_ref()?;
        (current.observed_at.duration_since(stalled.since) >= TAIL_CONFIRMATION)
            .then_some(CastEndEvidence::DlnaPlayingTail {
                position: current.position,
                duration: current.duration,
                delivery: stalled.delivery,
            })
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{DlnaAutoplayAttempt, DLNA_AUTOPLAY_RETRY_DELAY};
    use crate::commands::navigation::CastAdvanceOutcome;

    fn playing(at: Instant, position: f64) -> CastReceiverStatus {
        CastReceiverStatus {
            phase: CastPhaseDto::Playing,
            position: Some(position),
            duration: Some(51.0),
            volume: None,
            muted: None,
            seekable: true,
            ended_naturally: false,
            media_replaced: false,
            dlna_media_status: DlnaMediaStatus::CurrentMedia,
            observed_at: Some(at),
        }
    }

    fn start_stall(detector: &mut DlnaPlayingTail, since: Instant, delivery: Option<u64>) {
        assert!(detector.observe(&playing(since - Duration::from_millis(250), 49.0), || delivery).is_none());
        assert!(detector.observe(&playing(since, 50.0), || delivery).is_none());
    }

    #[test]
    fn completed_local_delivery_confirms_014_after_five_seconds_of_fresh_samples() {
        let mut detector = DlnaPlayingTail::default();
        let since = Instant::now() + Duration::from_millis(250);
        start_stall(&mut detector, since, Some(7));

        for step in 1..20 {
            let sample = playing(since + Duration::from_millis(step * 250), 50.0);
            assert!(detector.observe(&sample, || Some(7)).is_none());
        }
        assert!(matches!(
            detector.observe(&playing(since + TAIL_CONFIRMATION, 50.0), || Some(7)),
            Some(CastEndEvidence::DlnaPlayingTail { position: 50.0, duration: 51.0, delivery: 7 })
        ));
    }

    #[test]
    fn qualified_tail_can_retry_after_confirmation_interrupts_polling() {
        let mut detector = DlnaPlayingTail::default();
        let since = Instant::now() + Duration::from_millis(250);
        start_stall(&mut detector, since, Some(7));
        for step in 1..20 {
            detector.observe(&playing(since + Duration::from_millis(step * 250), 50.0), || Some(7));
        }
        let qualified_at = since + TAIL_CONFIRMATION;
        let candidate = detector.observe(&playing(qualified_at, 50.0), || Some(7));
        assert!(candidate.is_some());
        let mut pending = None;
        DlnaAutoplayAttempt::observe(&mut pending, candidate, 9, qualified_at.into(), |_| false);

        let failed_at = qualified_at + Duration::from_secs(3);
        let after_failure = playing(failed_at, 50.0);
        let next_candidate = detector.observe(&after_failure, || Some(7));
        assert!(next_candidate.is_none(), "normal consecutive polling was interrupted");
        pending.as_mut().unwrap().record_outcome(&CastAdvanceOutcome::Retry(10), failed_at.into());
        let matching = |evidence| matches!(evidence, CastEndEvidence::DlnaPlayingTail { position, duration, delivery }
            if after_failure.position == Some(position) && after_failure.duration == Some(duration) && delivery == 7);
        assert!(DlnaAutoplayAttempt::observe(&mut pending, next_candidate, 10, failed_at.into(), matching).is_some());
        let retry = pending.as_mut().unwrap();
        assert!(retry.waiting(failed_at.into()));
        let retry_at = failed_at + DLNA_AUTOPLAY_RETRY_DELAY;
        assert!(!retry.waiting(retry_at.into()));
        retry.record_outcome(&CastAdvanceOutcome::Advanced, retry_at.into());
        assert!(retry.finished());
    }

    #[test]
    fn missing_or_replaced_delivery_cannot_complete_a_frozen_tail() {
        for initial in [None, Some(7)] {
            let mut detector = DlnaPlayingTail::default();
            let since = Instant::now() + Duration::from_millis(250);
            start_stall(&mut detector, since, initial);
            for step in 1..=24 {
                let sample = playing(since + Duration::from_millis(step * 250), 50.0);
                assert!(detector.observe(&sample, || Some(8)).is_none());
            }
        }
    }

    #[test]
    fn stop_pause_media_change_and_poll_gaps_clear_tail_evidence() {
        let since = Instant::now() + Duration::from_millis(250);
        let after = since + Duration::from_millis(250);
        let playing_tail = playing(after, 50.0);
        for interrupted in [
            CastReceiverStatus { phase: CastPhaseDto::Stopped, ..playing_tail.clone() },
            CastReceiverStatus { phase: CastPhaseDto::Paused, ..playing_tail.clone() },
            CastReceiverStatus { media_replaced: true, ..playing_tail.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::TransportError, ..playing_tail.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::PositionUnavailable, ..playing_tail.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::MediaIdentityUnavailable, ..playing_tail.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::Unconfirmed, ..playing_tail.clone() },
            CastReceiverStatus { observed_at: None, ..playing_tail.clone() },
            playing(since, 50.0),
            playing(since + Duration::from_secs(1), 50.0),
        ] {
            let mut detector = DlnaPlayingTail::default();
            start_stall(&mut detector, since, Some(7));
            let interrupted_at = interrupted.observed_at.unwrap_or(after);
            assert!(detector.observe(&interrupted, || Some(7)).is_none());
            for step in 1..=24 {
                let sample = playing(interrupted_at + Duration::from_millis(step * 250), 50.0);
                assert!(detector.observe(&sample, || Some(7)).is_none());
            }
        }
    }

    #[test]
    fn normal_progress_and_holding_more_than_one_second_from_end_do_not_use_fallback() {
        for position in [49.0, 51.0] {
            let mut detector = DlnaPlayingTail::default();
            let since = Instant::now() + Duration::from_millis(250);
            start_stall(&mut detector, since, Some(7));
            for step in 1..=24 {
                let sample = playing(since + Duration::from_millis(step * 250), position);
                assert!(detector.observe(&sample, || Some(7)).is_none());
            }
        }
    }
}
