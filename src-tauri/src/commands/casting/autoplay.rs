//! Coordinates one cast session's end observations and bounded autoplay attempts.
//! The poller owns the command lock and all receiver I/O.
use super::dlna_end::DlnaEndDetector;
use super::dlna_remux::DlnaRemuxTail;
use super::evidence::{vetoes_end, CastEndEvidence, CastEndOfFile};
use crate::casting::{CastReceiverStatus, DlnaMediaStatus};
use crate::commands::navigation::{self, CastAdvanceOutcome};
use crate::protocol::{CastPhaseDto, CastSnapshotDto, PlaybackSnapshotDto};
use crate::AppState;
use tokio::time::{Duration, Instant};

const DLNA_AUTOPLAY_MAX_ATTEMPTS: u8 = 3;
const DLNA_AUTOPLAY_RETRY_DELAY: Duration = Duration::from_secs(1);
const DLNA_AUTOPLAY_CONFIRMATION_GRACE: Duration = Duration::from_secs(10);
const CAST_PLAYING_ENDPOINT_CONFIRMATION: Duration = Duration::from_secs(1);

pub(super) struct CastAutoplay<'a> {
    session_id: &'a str,
    playback_session_id: Option<&'a str>,
    cancellation_revision: u64,
    dlna: Option<DlnaEndDetector>,
    remux_tail: DlnaRemuxTail,
    pending: Option<DlnaAutoplayAttempt>,
    endpoint: PlayingEndpoint,
}

pub(super) struct EndPlan<'a> {
    pub(super) end: CastEndOfFile<'a>,
    pub(super) advance_generation: Option<u64>,
    keep_session: bool,
    at_endpoint: bool,
}

impl EndPlan<'_> {
    pub(super) fn restore_position(&self, position: Option<f64>, playback: &PlaybackSnapshotDto) -> Option<f64> {
        if self.keep_session || playback.playback_session_id.as_deref() != self.end.playback_session_id {
            return None;
        }
        Some(match self.end.evidence {
            CastEndEvidence::DlnaFinished(duration) | CastEndEvidence::DlnaStoppedTail { duration, .. }
                if position.unwrap_or_default() == 0.0 => duration,
            _ => playback.position.max(0.0),
        })
    }
}

impl<'a> CastAutoplay<'a> {
    pub(super) fn new(
        session_id: &'a str, playback_session_id: Option<&'a str>, cancellation_revision: u64, is_dlna: bool,
    ) -> Self {
        Self {
            session_id, playback_session_id, cancellation_revision,
            dlna: is_dlna.then(DlnaEndDetector::default),
            remux_tail: DlnaRemuxTail::default(),
            pending: None,
            endpoint: PlayingEndpoint::default(),
        }
    }

    // An interrupted poll breaks consecutive PLAYING observations, but is not
    // itself evidence of a seek or a new playback intent.
    pub(super) fn interrupt_poll(&mut self) {
        self.remux_tail = DlnaRemuxTail::default();
        if let Some(dlna) = &mut self.dlna {
            dlna.interrupt_poll();
        }
    }

    pub(super) fn control_pending(&mut self) {
        self.interrupt_poll();
        self.pending = None;
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new(
            self.session_id, self.playback_session_id, self.cancellation_revision, self.dlna.is_some(),
        );
    }

    pub(super) fn plan(
        &mut self,
        app: &tauri::AppHandle,
        state: &AppState,
        snapshot: &CastSnapshotDto,
        sample: &CastReceiverStatus,
        sampled_at: Instant,
        control_revision: u64,
    ) -> Option<EndPlan<'a>> {
        let delivery = || crate::media_gateway::cast_local_file_tail_delivery(self.session_id);
        let history = self.dlna.as_ref().map(|detector| detector.stop_history(sample));
        let candidate = self.dlna.as_mut().and_then(|detector| {
            let remux = self.remux_tail.observe(
                sample, state.casting_service.remux_autoplay_duration(self.session_id),
                || crate::media_gateway::cast_remux_tail_delivery(self.session_id),
            );
            detector.observe(snapshot, sample, sampled_at, delivery).or(remux)
        });
        // This exact-endpoint fallback also applies to non-DLNA receivers.
        let endpoint = if vetoes_end(sample.dlna_media_status) {
            self.endpoint = PlayingEndpoint::default();
            None
        } else {
            self.endpoint.observe(snapshot, sampled_at)
        };
        let end_for = |evidence| CastEndOfFile {
            session_id: self.session_id,
            playback_session_id: self.playback_session_id,
            control_revision,
            cancellation_revision: self.cancellation_revision,
            evidence,
        };
        let generation = state.playback_load_coordinator.current();
        let unconfirmed_stop = if let Some(attempt) = &mut self.pending {
            attempt.stop_if_superseded(generation);
            let unavailable = attempt.retain_unavailable_confirmation(sample, Instant::now(), delivery)
                && end_for(attempt.evidence).intent_is_current(state);
            if unavailable && (sample.phase == CastPhaseDto::Playing || !attempt.finished()) {
                return None;
            }
            unavailable.then_some(CastEndEvidence::Stopped)
        } else { None };

        // Confirmation performs its own SOAP reads and can interrupt polling.
        // Preserve an already qualified attempt as long as fresh samples match.
        let evidence = unconfirmed_stop.or_else(|| DlnaAutoplayAttempt::observe(
            &mut self.pending, candidate, generation, Instant::now(),
            |evidence| end_for(evidence).matches_receiver(sample),
        )).unwrap_or_else(|| match (endpoint, sample.ended_naturally) {
            (Some(duration), _) => CastEndEvidence::PlayingEndpoint(duration),
            (_, true) => CastEndEvidence::Reported,
            _ => CastEndEvidence::Stopped,
        });
        let end = end_for(evidence);
        if !end.is_current(state) {
            self.pending = None;
            return None;
        }
        if state.playback_state.current().source_loading {
            return None;
        }

        let plan = self.ready_plan(end, snapshot, generation, endpoint.is_some(), Instant::now(), || {
            navigation::is_auto_play_enabled(app)
        })?;
        if let Some(history) = history.filter(|_| snapshot.phase == CastPhaseDto::Stopped) {
            log::info!("DLNA {}", history.describe(
                sample, sampled_at, delivery(), evidence, plan.advance_generation.is_some(),
            ));
        }
        Some(plan)
    }

    // Read the preference only for an eligible end. An exhausted attempt remains
    // associated with its evidence until the receiver changes state.
    fn ready_plan(
        &mut self,
        end: CastEndOfFile<'a>,
        snapshot: &CastSnapshotDto,
        generation: u64,
        at_endpoint: bool,
        now: Instant,
        enabled: impl FnOnce() -> bool,
    ) -> Option<EndPlan<'a>> {
        let natural = !matches!(end.evidence, CastEndEvidence::Stopped);
        // An inferred tail is never a reason to disconnect a paused receiver
        // when autoplay is off or the next item could not be loaded.
        let keep_session = natural && matches!(snapshot.phase, CastPhaseDto::Playing | CastPhaseDto::Paused);
        if self.pending.as_ref().is_some_and(|attempt| {
            attempt.waiting(now) || (attempt.finished() && keep_session)
        }) {
            return None;
        }
        let advance_generation = if natural && self.pending.as_ref().is_none_or(|a| !a.finished()) && enabled() {
            Some(self.pending.as_ref().map_or(generation, |attempt| attempt.generation))
        } else {
            if let Some(attempt) = &mut self.pending {
                attempt.attempts_left = 0;
            }
            None
        };
        Some(EndPlan { end, advance_generation, keep_session, at_endpoint })
    }

    pub(super) fn record_outcome(&mut self, outcome: &CastAdvanceOutcome, now: Instant) {
        if let Some(attempt) = &mut self.pending {
            attempt.record_outcome(outcome, now);
        }
    }

    // Called after re-acquiring the command lock. Rejected evidence must not
    // seed another attempt, but transient confirmation failures keep the budget.
    pub(super) fn can_finish(
        &mut self, state: &AppState, plan: &EndPlan<'_>, outcome: &CastAdvanceOutcome,
    ) -> bool {
        if !plan.end.is_current(state) {
            let keep = plan.end.intent_is_current(state) && self.pending.as_mut().is_some_and(|attempt| {
                let (_, sample) = state.casting_service.current_receiver_sample();
                sample.is_some_and(|sample| {
                    attempt.retain_unavailable_confirmation(&sample, Instant::now(), || {
                        crate::media_gateway::cast_local_file_tail_delivery(self.session_id)
                    })
                })
            });
            if !keep {
                self.reset();
            }
            return false;
        }
        if matches!(outcome, CastAdvanceOutcome::Retry(_)) || state.playback_state.current().source_loading {
            return false;
        }
        self.endpoint.advance_attempted = plan.at_endpoint;
        true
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
            (DlnaMediaStatus::PositionUnavailable, CastEndEvidence::DlnaStoppedTail { delivery: expected, .. }) => {
                sample.phase == CastPhaseDto::Stopped && delivery() == Some(expected)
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use super::super::tests::{receiver_sample, status};
    use super::super::dlna_end::DLNA_END_POLL_INTERVAL;

    fn cast_end(evidence: CastEndEvidence) -> CastEndOfFile<'static> {
        CastEndOfFile {
            session_id: "cast", playback_session_id: None, control_revision: 0, cancellation_revision: 0, evidence,
        }
    }

    fn matches_receiver(evidence: CastEndEvidence, sample: &CastReceiverStatus) -> bool {
        cast_end(evidence).matches_receiver(sample)
    }

    // Exercise the actual SOAP adapter's terminal sample against the sender's
    // tail inference, confirmation and one-shot advance budget.
    pub(crate) fn assert_receiver_autoplay(sample: &CastReceiverStatus, natural: bool) {
        let start = Instant::now();
        let total = sample.duration.unwrap_or(90.0);
        let stopped = status(CastPhaseDto::Stopped, sample.position.unwrap_or(0.0), total);
        for enabled in [false, true] {
            let mut autoplay = CastAutoplay::new("cast", None, 0, true);
            let mut playing = sample.clone();
            playing.phase = CastPhaseDto::Playing;
            playing.ended_naturally = false;
            playing.dlna_media_status = DlnaMediaStatus::CurrentMedia;
            for offset in [2, 1] {
                playing.position = Some(total - offset as f64);
                let snapshot = status(CastPhaseDto::Playing, playing.position.unwrap(), total);
                autoplay.dlna.as_mut().unwrap().observe(
                    &snapshot, &playing, start + Duration::from_secs(2 - offset), || Some(1),
                );
            }
            let mut advances = 0;
            for poll in 2..5 {
                let now = start + Duration::from_secs(poll);
                let candidate = autoplay.dlna.as_mut().unwrap().observe(&stopped, sample, now, || Some(1));
                assert_eq!(candidate.is_some(), natural);
                let evidence = DlnaAutoplayAttempt::observe(&mut autoplay.pending, candidate, 4, now,
                    |e| matches_receiver(e, sample)).unwrap_or(CastEndEvidence::Stopped);
                let end = cast_end(evidence);
                assert!(end.matches_receiver(sample));
                let plan = autoplay.ready_plan(end, &stopped, 4, false, now, || enabled).unwrap();
                if plan.advance_generation.is_some() {
                    advances += 1;
                    autoplay.record_outcome(&CastAdvanceOutcome::Advanced, now);
                }
            }
            assert_eq!(advances, usize::from(enabled && natural));
        }
    }

    fn playback_at(position: f64) -> PlaybackSnapshotDto {
        PlaybackSnapshotDto { position, ..Default::default() }
    }

    #[test]
    fn missed_poll_pending_control_and_new_intent_have_different_reset_scopes() {
        let start = Instant::now();
        let mut autoplay = CastAutoplay::new("cast", None, 0, true);
        let snapshot = status(CastPhaseDto::Playing, 60.0, 60.0);
        autoplay.endpoint.observe(&snapshot, start);
        DlnaAutoplayAttempt::observe(&mut autoplay.pending, Some(CastEndEvidence::DlnaEndOfMedia), 4, start, |_| false);
        autoplay.record_outcome(&CastAdvanceOutcome::Retry(5), start);

        autoplay.interrupt_poll();
        let pending = autoplay.pending.as_ref().unwrap();
        assert_eq!(pending.generation, 5);
        assert_eq!(pending.attempts_left, DLNA_AUTOPLAY_MAX_ATTEMPTS - 1);
        autoplay.control_pending();
        assert!(autoplay.pending.is_none());
        assert_eq!(autoplay.endpoint.observe(&snapshot, start + Duration::from_secs(1)), Some(60.0));

        autoplay.reset();
        assert!(autoplay.dlna.is_some());
        assert_eq!(autoplay.endpoint.observe(&snapshot, start + Duration::from_secs(2)), None);
    }

    #[test]
    fn retry_advances_the_generation_and_exhaustion_does_not_rearm_autoplay() {
        let start = Instant::now();
        let mut autoplay = CastAutoplay::new("cast", None, 0, true);
        let evidence = CastEndEvidence::DlnaFinished(60.0);
        let stopped = status(CastPhaseDto::Stopped, 0.0, 60.0);
        DlnaAutoplayAttempt::observe(&mut autoplay.pending, Some(evidence), 4, start, |_| false);
        for i in 0..DLNA_AUTOPLAY_MAX_ATTEMPTS {
            let now = start + DLNA_AUTOPLAY_RETRY_DELAY * u32::from(i);
            let generation = 4 + u64::from(i);
            let plan = autoplay.ready_plan(cast_end(evidence), &stopped, generation, false, now, || true).unwrap();
            assert_eq!(plan.advance_generation, Some(generation));
            autoplay.record_outcome(&CastAdvanceOutcome::Retry(generation + 1), now);
            if i + 1 < DLNA_AUTOPLAY_MAX_ATTEMPTS {
                assert!(autoplay.ready_plan(cast_end(evidence), &stopped, generation + 1, false, now, || true).is_none());
            }
        }
        let plan = autoplay.ready_plan(cast_end(evidence), &stopped, 7, false, start + Duration::from_secs(10),
            || panic!("exhausted attempts must not start another navigation")).unwrap();
        assert_eq!(plan.advance_generation, None);
        assert_eq!(plan.restore_position(Some(0.0), &playback_at(59.0)), Some(60.0));
    }

    #[test]
    fn paused_remux_tail_advances_once_and_never_disconnects_on_disabled_or_failed_autoplay() {
        let now = Instant::now();
        let evidence = CastEndEvidence::DlnaRemuxTail {
            position: 685.0, reported_duration: Some(0.0), paused: true, delivery: 1,
        };
        let paused = status(CastPhaseDto::Paused, 685.0, 0.0);
        for enabled in [true, false] {
            let mut autoplay = CastAutoplay::new("cast", None, 0, true);
            DlnaAutoplayAttempt::observe(&mut autoplay.pending, Some(evidence), 5, now, |_| false);
            let plan = autoplay.ready_plan(cast_end(evidence), &paused, 5, false, now, || enabled).unwrap();
            assert_eq!(plan.advance_generation, enabled.then_some(5));
            if enabled {
                autoplay.record_outcome(&CastAdvanceOutcome::Unable, now);
            }
            assert_eq!(plan.restore_position(Some(685.0), &playback_at(685.0)), None);
            assert!(autoplay.ready_plan(cast_end(evidence), &paused, 5, false, now, || true).is_none());
            autoplay.control_pending();
            assert!(autoplay.pending.is_none());
        }
    }

    #[test]
    fn disabled_autoplay_preserves_receiver_specific_local_restore_positions() {
        let now = Instant::now();
        for (position, expected) in [(0.0, 260.0), (259.0, 259.0)] {
            let mut autoplay = CastAutoplay::new("cast", None, 0, true);
            let end = cast_end(CastEndEvidence::DlnaStoppedTail { position, duration: 260.0, delivery: 3 });
            let stopped = status(CastPhaseDto::Stopped, position, 260.0);
            let plan = autoplay.ready_plan(end, &stopped, 4, false, now, || false).unwrap();
            assert_eq!(plan.advance_generation, None);
            assert_eq!(plan.restore_position(Some(position), &playback_at(259.0)), Some(expected));
        }
        let mut autoplay = CastAutoplay::new("cast", None, 0, false);
        let playing = status(CastPhaseDto::Playing, 260.0, 260.0);
        let end = cast_end(CastEndEvidence::PlayingEndpoint(260.0));
        let plan = autoplay.ready_plan(end, &playing, 4, true, now, || false).unwrap();
        assert_eq!(plan.restore_position(Some(260.0), &playback_at(260.0)), None);
    }

    #[test]
    fn takeover_before_next_poll_restores_the_last_confirmed_seek_in_the_same_playback_session() {
        use crate::core::{playback_service::PlaybackService, state::PlaybackStatePublisher};

        for seek in [1800.0, 120.0, 0.0] {
            let playback = PlaybackStatePublisher::new();
            let mut autoplay = CastAutoplay::new("cast", Some("original"), 0, false);
            let last_poll = status(CastPhaseDto::Playing, 900.0, 3600.0);
            playback.update(|local| {
                local.playback_session_id = Some("original".into());
                PlaybackService::apply_cast_presentation(local, &last_poll, Some(last_poll.position), false);
            });
            let seek_reply = status(CastPhaseDto::Playing, seek, 3600.0);
            playback.update(|local| {
                PlaybackService::apply_cast_presentation(local, &seek_reply, Some(seek), false);
            });

            // The receiver changed media before the first GET_STATUS after SEEK.
            autoplay.reset();
            let mut sample = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::Unconfirmed);
            sample.media_replaced = true;
            let stopped = status(sample.phase.clone(), 0.0, 0.0);
            let projected = playback.update(|local| {
                PlaybackService::apply_cast_presentation(local, &stopped, sample.position, false);
            });
            let end = CastEndOfFile {
                playback_session_id: Some("original"), control_revision: 1, ..cast_end(CastEndEvidence::Stopped)
            };
            assert!(end.matches_receiver(&sample));
            let plan = autoplay.ready_plan(end, &stopped, 0, false, Instant::now(), || true).unwrap();
            assert_eq!(plan.advance_generation, None);
            assert_eq!(plan.restore_position(sample.position, &projected), Some(seek));
            assert_eq!(projected.duration, 3600.0);
            let successor = playback.update(|local| local.playback_session_id = Some("next".into()));
            assert_eq!(plan.restore_position(sample.position, &successor), None);
        }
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
    fn pending_stopped_tail_requires_unchanged_transport_and_delivery_during_a_read_failure() {
        let start = Instant::now();
        let mut attempt = DlnaAutoplayAttempt {
            evidence: CastEndEvidence::DlnaStoppedTail { position: 50.0, duration: 51.0, delivery: 7 },
            generation: 4, attempts_left: 2, retry_at: start,
        };
        let mut sample = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::PositionUnavailable);
        assert!(attempt.retain_unavailable_confirmation(&sample, start, || Some(7)));
        assert!(!attempt.retain_unavailable_confirmation(&sample, start, || Some(8)));
        sample.phase = CastPhaseDto::Playing;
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
        let mut progress = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::CurrentMedia);
        progress.position = Some(50.0);
        detector.observe(&playing, &progress, start, || None);
        let stop_at = start + Duration::from_millis(1250);
        assert!(detector.observe(&stopped, &unavailable, stop_at, || None).is_none());

        let reset = receiver_sample(CastPhaseDto::Stopped, DlnaMediaStatus::Unconfirmed);
        assert!(detector.observe(&stopped, &reset, stop_at, || None).is_none());
        detector.observe(&playing, &progress, start, || None);
        let evidence = detector.observe(&stopped, &reset, stop_at, || None).unwrap();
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
    fn dlna_stopped_tail_accepts_both_receiver_reports_despite_poll_jitter() {
        let start = Instant::now() + Duration::from_secs(1);
        for gap in [Some(245), Some(180), None, Some(250), Some(310)] {
            for (position, age_ms) in [(259.0, 877), (0.0, 897), (259.0, 897), (0.0, 877), (259.0, 1050)] {
                let mut detector = DlnaEndDetector::default();
                let mut observe = |phase: CastPhaseDto, pos: f64, at: Instant| {
                    let snapshot = status(phase.clone(), pos, 260.0);
                    let mut sample = receiver_sample(phase, DlnaMediaStatus::CurrentMedia);
                    sample.position = Some(pos);
                    sample.duration = Some(260.0);
                    sample.observed_at = Some(at.into_std());
                    detector.observe(&snapshot, &sample, at, || Some(7))
                };
                if let Some(gap) = gap {
                    assert!(observe(CastPhaseDto::Playing, 258.0, start - Duration::from_millis(gap)).is_none());
                }
                for ms in [0, 241, 499, 731] {
                    assert!(observe(CastPhaseDto::Playing, 259.0, start + Duration::from_millis(ms)).is_none());
                }
                let at = start + Duration::from_millis(age_ms);
                let candidate = observe(CastPhaseDto::Stopped, position, at);
                let mut pending = None;
                let evidence = DlnaAutoplayAttempt::observe(&mut pending, candidate, 4, at, |_| false);
                assert!(matches!(evidence,
                    Some(CastEndEvidence::DlnaStoppedTail { position: end, duration: 260.0, delivery: 7 }) if end == position
                ), "position={position}, age={age_ms}ms, previous poll gap={gap:?}, evidence={evidence:?}");
                assert!(!pending.unwrap().waiting(at));
                assert!(observe(CastPhaseDto::Stopped, position, at + DLNA_END_POLL_INTERVAL).is_none());
            }
        }
    }

    #[test]
    fn qualified_tail_can_retry_after_confirmation_interrupts_polling() {
        let mut detector = DlnaEndDetector::default();
        let start = Instant::now();
        let mut playing = |at: Instant, pos| {
            let mut sample = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::CurrentMedia);
            sample.position = Some(pos);
            sample.duration = Some(51.0);
            sample.observed_at = Some(at.into_std());
            let snapshot = status(CastPhaseDto::Playing, pos, 51.0);
            let candidate = detector.observe(&snapshot, &sample, at, || Some(7));
            (sample, candidate)
        };
        playing(start, 49.0);
        let since = start + DLNA_END_POLL_INTERVAL;
        for step in 0..20 {
            playing(since + DLNA_END_POLL_INTERVAL * step, 50.0);
        }
        let qualified_at = since + Duration::from_secs(5);
        let (_, candidate) = playing(qualified_at, 50.0);
        assert!(candidate.is_some());
        let mut pending = None;
        DlnaAutoplayAttempt::observe(&mut pending, candidate, 9, qualified_at, |_| false);

        let failed_at = qualified_at + Duration::from_secs(3);
        let (after_failure, next_candidate) = playing(failed_at, 50.0);
        assert!(next_candidate.is_none(), "normal consecutive polling was interrupted");
        pending.as_mut().unwrap().record_outcome(&CastAdvanceOutcome::Retry(10), failed_at);
        let matching = |evidence| matches!(evidence, CastEndEvidence::DlnaPlayingTail { position, duration, delivery }
            if after_failure.position == Some(position) && after_failure.duration == Some(duration) && delivery == 7);
        assert!(DlnaAutoplayAttempt::observe(&mut pending, next_candidate, 10, failed_at, matching).is_some());
        let retry = pending.as_mut().unwrap();
        assert!(retry.waiting(failed_at));
        let retry_at = failed_at + DLNA_AUTOPLAY_RETRY_DELAY;
        assert!(!retry.waiting(retry_at));
        retry.record_outcome(&CastAdvanceOutcome::Advanced, retry_at);
        assert!(retry.finished());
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
