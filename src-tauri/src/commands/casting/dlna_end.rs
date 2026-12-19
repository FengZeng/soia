//! DLNA end detection. Keep the progress used for STOPPED separate from the
//! consecutive polls required to prove a receiver is stuck in PLAYING.
use super::dlna_tail::DlnaPlayingTail;
use super::evidence::{vetoes_end, CastEndEvidence};
use crate::casting::{CastReceiverStatus, DlnaMediaStatus};
use crate::protocol::{CastPhaseDto, CastSnapshotDto};
use tokio::time::{Duration, Instant};

pub(super) const DLNA_END_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DLNA_END_SAMPLE_MAX_AGE: Duration = Duration::from_secs(3);

pub(super) fn fast_poll_deadline(
    snapshot: &CastSnapshotDto, sample: &CastReceiverStatus, poll_started: Instant,
) -> Option<Instant> {
    // Measure from the start of the poll, not from the end of the SOAP round trip.
    (snapshot.phase == CastPhaseDto::Playing
        && snapshot.duration > 0.0
        && sample.position.is_some()
        && snapshot.duration - snapshot.position <= DLNA_END_SAMPLE_MAX_AGE.as_secs_f64())
        .then_some(poll_started + DLNA_END_POLL_INTERVAL)
}

#[derive(Clone, Copy)]
struct DlnaProgress {
    position: f64,
    sampled_at: Instant,
}

#[derive(Clone, Copy)]
struct DlnaPlayingSample {
    position: f64,
    duration: f64,
    sampled_at: Instant,
    run_start: DlnaProgress,
    position_lost_at: Option<Instant>,
    delivery: Option<u64>,
}

impl DlnaPlayingSample {
    fn continues_at(&self, position: f64, duration: f64, at: Instant) -> bool {
        let advance = position - self.position;
        let elapsed = at.saturating_duration_since(self.sampled_at);
        // RelTime is quantized to whole seconds. A stall, jump or rewind starts
        // a new run, as do a pause and a change in the playback control revision.
        self.duration == duration && self.position_lost_at.is_none()
            && advance > 0.0 && at > self.sampled_at
            && elapsed <= DLNA_END_SAMPLE_MAX_AGE
            && (advance - elapsed.as_secs_f64()).abs() <= 1.0
    }

    fn reached_tail(&self, stopped_at: Instant) -> bool {
        // A renderer may first report the final whole second just before it
        // stops. Use the preceding run of real progress rather than a minimum
        // residence time on that tick. The caller verifies the completed GET
        // at STOPPED, even if it finished after the last PLAYING reply.
        let progress = self.position - self.run_start.position;
        let playing = self.sampled_at.saturating_duration_since(self.run_start.sampled_at);
        let elapsed = stopped_at.saturating_duration_since(self.sampled_at);
        (progress >= 1.0 && playing >= Duration::from_secs(1))
            || elapsed + DLNA_END_POLL_INTERVAL / 2 >= Duration::from_secs(1)
    }
}

#[derive(Default)]
pub(super) struct DlnaEndDetector {
    playing_tail: DlnaPlayingTail,
    last_playing: Option<DlnaPlayingSample>,
    finished: Option<f64>,
}

impl DlnaEndDetector {
    pub(super) fn interrupt_poll(&mut self) {
        self.playing_tail = DlnaPlayingTail::default();
    }

    pub(super) fn observe(
        &mut self,
        snapshot: &CastSnapshotDto,
        sample: &CastReceiverStatus,
        sampled_at: Instant,
        delivery: impl Fn() -> Option<u64>,
    ) -> Option<CastEndEvidence> {
        let finish = if sample.media_replaced || vetoes_end(sample.dlna_media_status) {
            *self = Self::default();
            None
        } else {
            self.infer_completion(snapshot, sample, sampled_at, &delivery)
        };
        // Update both histories even if an explicit end takes precedence.
        let tail = self.playing_tail.observe(sample, delivery);
        if sample.dlna_media_status == DlnaMediaStatus::EndOfMedia {
            Some(CastEndEvidence::DlnaEndOfMedia)
        } else {
            let reported = sample.ended_naturally.then_some(CastEndEvidence::DlnaFinished(snapshot.duration));
            tail.or(finish).or(reported)
        }
    }

    pub(super) fn stop_history(&self, sample: &CastReceiverStatus) -> StopHistory {
        StopHistory(if sample.phase == CastPhaseDto::Stopped { self.last_playing } else { None })
    }

    fn infer_completion(
        &mut self,
        snapshot: &CastSnapshotDto,
        sample: &CastReceiverStatus,
        sampled_at: Instant,
        delivery: impl FnOnce() -> Option<u64>,
    ) -> Option<CastEndEvidence> {
        if sample.phase == CastPhaseDto::Stopped && sample.dlna_media_status == DlnaMediaStatus::PositionUnavailable {
            *self = Self::default();
            return None;
        }
        let previous = self.last_playing;
        if let Some(duration) = self.track_progress(snapshot, sample.position, sampled_at) {
            return Some(CastEndEvidence::DlnaFinished(duration));
        }
        if sample.phase == CastPhaseDto::Playing {
            if let Some(last) = self.last_playing.as_mut() {
                if last.duration - last.position == 1.0 && last.delivery.is_none() {
                    last.delivery = delivery();
                }
            }
            return None;
        }

        // The same renderer can clear RelTime or retain the final whole second.
        let last = previous?;
        let position = sample.position?;
        let elapsed = sampled_at.saturating_duration_since(last.sampled_at);
        if sample.phase == CastPhaseDto::Stopped
            && sample.dlna_media_status == DlnaMediaStatus::CurrentMedia
            && !sample.media_replaced
            && (position == 0.0 || position == last.position)
            && sample.duration == Some(last.duration)
            && last.position_lost_at.is_none()
            && last.position > 0.0 && last.position.fract() == 0.0
            && last.duration - last.position == 1.0
            && elapsed <= DLNA_END_SAMPLE_MAX_AGE
            && last.reached_tail(sampled_at)
        {
            let delivery = delivery()?;
            if last.delivery.is_some_and(|prior| prior != delivery) {
                return None;
            }
            return Some(CastEndEvidence::DlnaStoppedTail { position, duration: last.duration, delivery });
        }
        None
    }

    // A zero-position stop can already be conclusive using the time since the
    // last progress update. It must keep precedence over rounded-tail inference.
    fn track_progress(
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
                    let run_start = self.last_playing
                        .filter(|last| last.continues_at(position, snapshot.duration, sampled_at))
                        .map(|last| last.run_start)
                        .unwrap_or(DlnaProgress { position, sampled_at });
                    self.last_playing = Some(DlnaPlayingSample {
                        position,
                        duration: snapshot.duration,
                        sampled_at,
                        run_start,
                        position_lost_at: None,
                        delivery: None,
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

// Capture the previous PLAYING sample before a stop consumes it. Format the
// diagnostic only if the coordinator actually processes the stop.
pub(super) struct StopHistory(Option<DlnaPlayingSample>);

impl StopHistory {
    pub(super) fn describe(
        &self, sample: &CastReceiverStatus, sampled_at: Instant, delivered: Option<u64>,
        evidence: CastEndEvidence, try_autoplay: bool,
    ) -> String {
        let last_playing = self.0;
        let position = sample.position;
        let age_ms = |at| sampled_at.saturating_duration_since(at).as_millis();
        let previous = last_playing.map(|last| (last.position, last.duration, age_ms(last.sampled_at)));
        let run = last_playing.map(|last| (last.run_start.position, age_ms(last.run_start.sampled_at)));
        let delivered_before_stop = last_playing.is_some_and(|last| last.delivery.is_some());
        let lost = last_playing.is_some_and(|last| last.position_lost_at.is_some());
        let changed = last_playing.and_then(|last| last.delivery).is_some_and(|id| Some(id) != delivered);
        format!(
            "stopped position={position:?} duration={:?} previous(pos,duration,age_ms)={previous:?} \
             run(start_pos,age_ms)={run:?} lost={lost} status={:?} replaced={} delivered={} \
             delivered_before_stop={delivered_before_stop} \
             delivery_changed={changed} evidence={evidence:?} autoplay={try_autoplay}",
            sample.duration, sample.dlna_media_status, sample.media_replaced, delivered.is_some(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{receiver_sample, status};

    #[test]
    fn fast_poll_uses_request_start_only_for_playing_near_the_end() {
        let start = Instant::now();
        let mut sample = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::CurrentMedia);
        let mut snapshot = status(CastPhaseDto::Playing, 57.0, 60.0);
        assert_eq!(fast_poll_deadline(&snapshot, &sample, start), None);
        sample.position = Some(57.0);
        assert_eq!(fast_poll_deadline(&snapshot, &sample, start), Some(start + Duration::from_millis(250)));
        snapshot.phase = CastPhaseDto::Paused;
        assert_eq!(fast_poll_deadline(&snapshot, &sample, start), None);
        snapshot.phase = CastPhaseDto::Playing;
        snapshot.position = 56.0;
        sample.position = Some(56.0);
        assert_eq!(fast_poll_deadline(&snapshot, &sample, start), None);
    }

    #[test]
    fn dlna_stopped_tail_uses_confirmed_progress_but_not_a_seek_or_interrupted_run() {
        let start = Instant::now();
        for (phase, before, gap, delivery, expected) in [
            (CastPhaseDto::Playing, 258.0, 1158, Some(7), true),
            (CastPhaseDto::Playing, 258.0, 1158, Some(8), false),
            (CastPhaseDto::Playing, 258.0, 1158, None, false),
            (CastPhaseDto::Paused, 258.0, 1158, Some(7), false),
            (CastPhaseDto::Buffering, 258.0, 1158, Some(7), false),
            (CastPhaseDto::Playing, 20.0, 1158, Some(7), false),
            (CastPhaseDto::Playing, 260.0, 1158, Some(7), false),
            (CastPhaseDto::Playing, 258.0, 5000, Some(7), false),
        ] {
            let mut detector = DlnaEndDetector::default();
            detector.track_progress(&status(phase, before, 260.0), Some(before), start);
            let tick = start + Duration::from_millis(gap);
            let playing = status(CastPhaseDto::Playing, 259.0, 260.0);
            let mut sample = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::CurrentMedia);
            sample.position = Some(259.0);
            sample.duration = Some(260.0);
            assert!(detector.infer_completion(&playing, &sample, tick, || Some(7)).is_none());
            sample.phase = CastPhaseDto::Stopped;
            let stopped = status(CastPhaseDto::Stopped, 259.0, 260.0);
            let at = tick + Duration::from_millis(538);
            let evidence = detector.infer_completion(&stopped, &sample, at, || delivery);
            assert_eq!(evidence.is_some(), expected);
            assert!(detector.infer_completion(&stopped, &sample, at + Duration::from_secs(1), || Some(7)).is_none());
        }
    }

    #[test]
    fn dlna_continuous_playback_reaches_the_tail_even_when_the_last_two_ticks_arrive_late() {
        let start = Instant::now();
        // The local handoff lasted 261.421s. First sightings of 258 and 259
        // were 1696ms and 538ms before the receiver stopped, respectively.
        for stopped_position in [259.0, 0.0] {
            let mut detector = DlnaEndDetector::default();
            let mut report = |phase: CastPhaseDto, position: f64, ms: u64| {
                let at = start + Duration::from_millis(ms);
                let snapshot = status(phase.clone(), position, 260.0);
                let mut sample = receiver_sample(phase, DlnaMediaStatus::CurrentMedia);
                sample.position = Some(position);
                sample.duration = Some(260.0);
                sample.observed_at = Some(at.into_std());
                detector.infer_completion(&snapshot, &sample, at, || Some(7))
            };
            for second in 0..258 {
                assert!(report(CastPhaseDto::Playing, second as f64, second * 1000 + 900).is_none());
            }
            for (ms, position) in [
                (259725, 258.0), (260190, 258.0), (260530, 258.0),
                (260883, 259.0), (261132, 259.0),
            ] {
                assert!(report(CastPhaseDto::Playing, position, ms).is_none());
            }
            let evidence = report(CastPhaseDto::Stopped, stopped_position, 261421);
            assert!(matches!(evidence, Some(CastEndEvidence::DlnaStoppedTail {
                position, duration: 260.0, delivery: 7,
            }) if position == stopped_position), "stopped at {stopped_position}: {evidence:?}");
            assert!(report(CastPhaseDto::Stopped, stopped_position, 261671).is_none());
        }
    }

    #[test]
    fn dlna_delivery_can_finish_between_the_last_playing_sample_and_stop() {
        let start = Instant::now();
        for (tick_ms, stop_ms, expected) in [(1158, 1696, true), (1190, 1999, true), (250, 1050, false), (2200, 3000, false)] {
            let mut detector = DlnaEndDetector::default();
            let before = status(CastPhaseDto::Playing, 258.0, 260.0);
            detector.track_progress(&before, Some(258.0), start);
            let playing = status(CastPhaseDto::Playing, 259.0, 260.0);
            detector.track_progress(&playing, Some(259.0), start + Duration::from_millis(tick_ms));
            let stop = status(CastPhaseDto::Stopped, 259.0, 260.0);
            let mut sample = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::CurrentMedia);
            sample.position = Some(259.0);
            sample.duration = Some(260.0);
            let at = start + Duration::from_millis(stop_ms);
            assert_eq!(detector.infer_completion(&stop, &sample, at, || Some(7)).is_some(), expected);
            assert!(detector.infer_completion(&stop, &sample, at + DLNA_END_POLL_INTERVAL, || Some(7)).is_none());
        }
    }

    #[test]
    fn dlna_stopped_tail_requires_a_verified_file_and_a_fresh_whole_second() {
        let start = Instant::now();
        let mut reset = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::CurrentMedia);
        reset.position = Some(0.0);
        reset.duration = Some(260.0);
        let retained = CastReceiverStatus { position: Some(259.0), ..reset.clone() };
        for (sample, position, elapsed_ms, delivery) in [
            (reset.clone(), 259.0, 800, Some(7)),
            (reset.clone(), 259.0, 874, Some(7)),
            (reset.clone(), 259.0, 897, None),
            (reset.clone(), 258.0, 897, Some(7)),
            (reset.clone(), 259.05, 897, Some(7)),
            (reset.clone(), 259.0, 4000, Some(7)),
            (retained.clone(), 259.0, 800, Some(7)),
            (retained.clone(), 259.0, 874, Some(7)),
            (retained.clone(), 259.0, 877, None),
            (retained.clone(), 259.0, 877, Some(8)),
            (retained.clone(), 259.0, 3250, Some(7)),
            (retained.clone(), 258.0, 877, Some(7)),
            (CastReceiverStatus { position: Some(258.0), ..retained.clone() }, 259.0, 877, Some(7)),
            (CastReceiverStatus { dlna_media_status: DlnaMediaStatus::TransportError, ..retained }, 259.0, 877, Some(7)),
            (CastReceiverStatus { media_replaced: true, ..reset.clone() }, 259.0, 897, Some(7)),
            (CastReceiverStatus { duration: Some(261.0), ..reset.clone() }, 259.0, 897, Some(7)),
            (CastReceiverStatus { position: None, ..reset.clone() }, 259.0, 897, Some(7)),
            (CastReceiverStatus { dlna_media_status: DlnaMediaStatus::Unconfirmed, ..reset.clone() }, 259.0, 897, Some(7)),
        ] {
            let mut detector = DlnaEndDetector::default();
            let playing = status(CastPhaseDto::Playing, position, 260.0);
            let mut progress = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::CurrentMedia);
            progress.position = Some(position);
            progress.duration = Some(260.0);
            assert!(detector.infer_completion(&playing, &progress, start, || Some(7)).is_none());
            let at = start + Duration::from_millis(elapsed_ms);
            let stop = status(CastPhaseDto::Stopped, sample.position.unwrap_or_default(), sample.duration.unwrap());
            assert!(detector.infer_completion(&stop, &sample, at, || delivery).is_none());
            assert!(detector.infer_completion(&stop, &sample, at + DLNA_END_POLL_INTERVAL, || Some(7)).is_none());
        }
    }

    #[test]
    fn dlna_end_can_reset_reported_position_and_duration_between_polls() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let missing = status(CastPhaseDto::Playing, 0.0, 0.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let finish = Some(60.0);

        assert_eq!(detector.track_progress(&playing, Some(59.0), start), None);
        assert_eq!(detector.track_progress(&playing, Some(59.0), start + Duration::from_millis(750)), None);
        assert_eq!(detector.track_progress(&missing, None, start + Duration::from_millis(1500)), None);
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(2250)), finish);
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(3000)), finish);
    }

    #[test]
    fn dlna_end_can_reset_position_and_keep_the_same_duration() {
        let start = Instant::now();
        let ended_at = start + Duration::from_millis(1250);
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let mut detector = DlnaEndDetector::default();
        detector.track_progress(&playing, Some(59.0), start);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 60.0);
        assert_eq!(
            detector.track_progress(&stopped, Some(0.0), ended_at),
            Some(60.0),
        );

        detector.track_progress(&playing, Some(59.0), start);
        let changed_duration = status(CastPhaseDto::Stopped, 0.0, 42.0);
        assert_eq!(detector.track_progress(&changed_duration, Some(0.0), ended_at), None);
    }

    #[test]
    fn dlna_progress_expires_while_the_receiver_keeps_reporting_playing() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let missing = status(CastPhaseDto::Playing, 0.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let mut detector = DlnaEndDetector::default();
        detector.track_progress(&playing, Some(59.0), start);
        detector.track_progress(&missing, None, start + Duration::from_millis(1250));
        detector.track_progress(&missing, None, start + Duration::from_secs(100));
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_secs(101)), None);
    }

    #[test]
    fn dlna_manual_stop_near_end_does_not_age_into_a_natural_end() {
        let start = Instant::now();
        let tick = start + DLNA_END_POLL_INTERVAL;
        let previous = status(CastPhaseDto::Playing, 91.0, 93.0);
        let playing = status(CastPhaseDto::Playing, 92.0, 93.0);
        for position in [Some(92.0), Some(0.0), None] {
            let mut detector = DlnaEndDetector::default();
            detector.track_progress(&previous, Some(91.0), start);
            detector.track_progress(&playing, Some(92.0), tick);
            let stopped = status(CastPhaseDto::Stopped, position.unwrap_or_default(), 93.0);
            assert_eq!(detector.track_progress(&stopped, position, tick + Duration::from_millis(800)), None);
            assert_eq!(detector.track_progress(&stopped, position, tick + Duration::from_secs(2)), None);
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
        detector.track_progress(&previous, Some(91.0), start);
        detector.track_progress(&playing, Some(92.0), tick);
        assert_eq!(detector.track_progress(&reset, Some(0.0), end), Some(93.0));
        assert_eq!(detector.track_progress(&retained, Some(92.0), end + DLNA_END_POLL_INTERVAL), None);
        assert_eq!(detector.track_progress(&reset, Some(0.0), end + DLNA_END_POLL_INTERVAL * 2), None);
    }

    #[test]
    fn dlna_nonzero_stop_below_duration_remains_ambiguous() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let previous = status(CastPhaseDto::Playing, 91.0, 93.0);
        let playing = status(CastPhaseDto::Playing, 92.0, 93.0);
        let paused = status(CastPhaseDto::Paused, 92.0, 93.0);
        let stopped = status(CastPhaseDto::Stopped, 92.0, 93.0);

        detector.track_progress(&playing, Some(92.0), start);
        assert_eq!(detector.track_progress(&stopped, Some(92.0), start + Duration::from_secs(2)), None);

        detector.track_progress(&previous, Some(91.0), start);
        detector.track_progress(&playing, Some(92.0), start + DLNA_END_POLL_INTERVAL);
        detector.track_progress(&paused, Some(92.0), start + Duration::from_millis(500));
        assert_eq!(detector.track_progress(&stopped, Some(92.0), start + Duration::from_secs(2)), None);

        detector.track_progress(&previous, Some(91.0), start);
        detector.track_progress(&playing, Some(92.0), start + DLNA_END_POLL_INTERVAL);
        assert_eq!(detector.track_progress(&stopped, Some(92.0), start + Duration::from_secs(2)), None);
    }

    #[test]
    fn dlna_stop_before_end_does_not_become_eof_after_more_polls() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let mut detector = DlnaEndDetector::default();
        detector.track_progress(&playing, Some(59.0), start);
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(750)), None);
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(1500)), None);

        // A misleading PLAYING response must also pin the time of the first reset.
        detector.track_progress(&playing, Some(59.0), start);
        detector.track_progress(&status(CastPhaseDto::Playing, 0.0, 0.0), None, start + Duration::from_millis(750));
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(1500)), None);

        let stalled = status(CastPhaseDto::Playing, 59.4, 60.0);
        detector.track_progress(&stalled, Some(59.4), start);
        detector.track_progress(&stalled, Some(59.4), start + Duration::from_millis(750));
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(800)), None);
    }

    #[test]
    fn dlna_confirmed_restart_without_a_duration_clears_old_end_progress() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let restarted = status(CastPhaseDto::Playing, 0.0, 0.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let mut detector = DlnaEndDetector::default();
        detector.track_progress(&playing, Some(59.0), start);
        detector.track_progress(&restarted, Some(0.0), start + Duration::from_millis(1100));
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_millis(1200)), None);
    }

    #[test]
    fn dlna_end_needs_recent_playing_progress_and_no_reported_early_stop() {
        let start = Instant::now();
        let playing = status(CastPhaseDto::Playing, 59.0, 60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 0.0);
        let early_stop = status(CastPhaseDto::Stopped, 59.5, 60.0);
        let mut detector = DlnaEndDetector::default();
        detector.track_progress(&playing, Some(59.0), start);
        assert_eq!(detector.track_progress(&early_stop, Some(59.5), start + Duration::from_secs(1)), None);

        detector.track_progress(&playing, Some(59.0), start);
        detector.track_progress(&status(CastPhaseDto::Paused, 59.0, 60.0), Some(59.0), start + Duration::from_millis(750));
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_secs(2)), None);

        detector.track_progress(&playing, Some(59.0), start);
        assert_eq!(detector.track_progress(&stopped, Some(0.0), start + Duration::from_secs(5)), None);
    }
}
