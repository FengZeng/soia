//! Some receivers report PAUSED_PLAYBACK even as RelTime advances through a
//! progressive stream. A transition from PLAYING to a stationary pause is
//! ambiguous and must never qualify on its own.
use super::evidence::CastEndEvidence;
use crate::casting::{CastReceiverStatus, DlnaMediaStatus};
use crate::protocol::CastPhaseDto;
use std::time::{Duration, Instant};

const MAX_POLL_GAP: Duration = Duration::from_secs(2);
const CONFIRMATION: Duration = Duration::from_secs(5);
const SOURCE_TOLERANCE: f64 = 2.0;

#[derive(Default)]
pub(super) struct DlnaRemuxTail(Option<Progress>);

struct Progress {
    paused: bool,
    position: f64,
    observed_at: Instant,
    last_advance: Instant,
    advances: u8,
    // Bind the hold to one completed GET. A new GET can be a replay.
    hold: Option<(u64, Instant)>,
}

impl DlnaRemuxTail {
    pub(super) fn observe(
        &mut self,
        sample: &CastReceiverStatus,
        source_duration: Option<f64>,
        delivery: impl FnOnce() -> Option<(u64, i64)>,
    ) -> Option<CastEndEvidence> {
        let previous = self.0.take();
        let duration = source_duration.filter(|d| d.is_finite() && *d > 0.0)?;
        let at = sample.observed_at?;
        let position = sample.position?;
        if sample.media_replaced || sample.dlna_media_status != DlnaMediaStatus::CurrentMedia
            || !matches!(sample.phase, CastPhaseDto::Playing | CastPhaseDto::Paused)
            || !position.is_finite() || position < 0.0 || position.fract() != 0.0
            || sample.duration.is_some_and(|reported| reported != 0.0
                && (!reported.is_finite() || reported < 0.0 || (reported - duration).abs() > SOURCE_TOLERANCE))
        {
            return None;
        }

        let paused = sample.phase == CastPhaseDto::Paused;
        let mut run = previous.filter(|last| {
            let gap = at.saturating_duration_since(last.observed_at);
            let advance = position - last.position;
            // Whole-second clocks can repeat or skip ticks at 2x playback.
            last.paused == paused && !gap.is_zero() && gap <= MAX_POLL_GAP
                && advance >= 0.0 && advance <= 2.0 * gap.as_secs_f64() + 1.0
                && ((last.hold.is_some() && advance == 0.0)
                    || at.duration_since(last.last_advance) <= MAX_POLL_GAP)
        }).unwrap_or(Progress {
            paused, position, observed_at: at, last_advance: at, advances: 0, hold: None,
        });
        if position > run.position {
            run.advances = run.advances.saturating_add(1);
            run.last_advance = at;
            run.position = position;
            run.hold = None;
        }
        run.observed_at = at;
        if run.advances < 3 || (duration - position).abs() > SOURCE_TOLERANCE {
            self.0 = Some(run);
            return None;
        }

        // Files may finish transferring minutes before playback ends. Use
        // both the source duration and the last muxed packet's integer tick.
        let Some((id, tail_us)) = delivery() else {
            if run.hold.is_none() {
                self.0 = Some(run);
            }
            return None;
        };
        let tail = tail_us as f64 / 1_000_000.0;
        if run.hold.is_some_and(|(held_id, _)| held_id != id) {
            return None;
        }
        if (duration - tail).abs() > SOURCE_TOLERANCE || position < tail.floor() || position > tail.ceil() {
            self.0 = Some(run);
            return None;
        }
        let (_, since) = *run.hold.get_or_insert_with(|| {
            log::debug!(
                "DLNA remux tail candidate remux_id={id} paused={paused} position={position} source_duration={duration} receiver_duration={:?} tail_us={tail_us}",
                sample.duration,
            );
            (id, at)
        });
        self.0 = Some(run);
        (at.duration_since(since) >= CONFIRMATION).then_some(CastEndEvidence::DlnaRemuxTail {
            paused, position, reported_duration: sample.duration, delivery: id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::receiver_sample;

    const COMPLETE: Option<(u64, i64)> = Some((7, 685_973_333));
    const LENGTH: Option<f64> = Some(686.004);

    fn sample(at: Instant, position: f64) -> CastReceiverStatus {
        CastReceiverStatus {
            position: Some(position), duration: Some(0.0), observed_at: Some(at),
            ..receiver_sample(CastPhaseDto::Paused, DlnaMediaStatus::CurrentMedia)
        }
    }

    fn approach(start: Instant, phase: CastPhaseDto) -> DlnaRemuxTail {
        let mut detector = DlnaRemuxTail::default();
        // The TV's whole-second position advanced at close to 2x while
        // the gateway had already finished sending both streams.
        for (i, pos) in [673., 675., 676., 678., 680., 682., 684.].into_iter().enumerate() {
            let s = CastReceiverStatus {
                phase: phase.clone(), ..sample(start + Duration::from_millis(900 * i as u64), pos)
            };
            assert!(detector.observe(&s, LENGTH, || COMPLETE).is_none());
        }
        detector
    }

    #[test]
    fn advancing_paused_clock_qualifies_only_after_holding_the_final_packet_tick() {
        let start = Instant::now();
        let mut detector = approach(start, CastPhaseDto::Paused);
        let held = start + Duration::from_millis(6300);
        for i in 0..5 {
            assert!(detector.observe(&sample(held + Duration::from_secs(i), 685.), LENGTH, || COMPLETE).is_none());
        }
        let last = sample(held + CONFIRMATION, 685.);
        let evidence = detector.observe(&last, LENGTH, || COMPLETE).unwrap();
        assert!(matches!(evidence, CastEndEvidence::DlnaRemuxTail { paused: true, delivery: 7, .. }));
        assert!(evidence.confirmed_by(&last, || Some(7)));
        assert!(!evidence.confirmed_by(&last, || Some(8)));
        assert!(!evidence.confirmed_by(&last, || None));
        for changed in [
            CastReceiverStatus { phase: CastPhaseDto::Playing, ..last.clone() },
            CastReceiverStatus { position: Some(0.0), ..last.clone() },
            CastReceiverStatus { media_replaced: true, ..last.clone() },
            CastReceiverStatus { duration: Some(320.0), ..last.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::Unconfirmed, ..last.clone() },
        ] {
            assert!(!evidence.confirmed_by(&changed, || Some(7)));
        }
    }

    #[test]
    fn ordinary_pause_seek_and_stationary_tail_are_never_enough() {
        let start = Instant::now();
        for mut detector in [DlnaRemuxTail::default(), approach(start, CastPhaseDto::Playing)] {
            for i in 6..20 {
                assert!(detector.observe(&sample(start + Duration::from_secs(i), 685.), LENGTH, || COMPLETE).is_none());
            }
        }
        for positions in [[30., 32., 34., 36., 685.], [680., 681., 682., 683., 684.]] {
            let mut detector = DlnaRemuxTail::default();
            for i in 0..15 {
                let s = sample(start + Duration::from_secs(i), positions[i.min(4) as usize]);
                assert!(detector.observe(&s, LENGTH, || COMPLETE).is_none());
            }
        }
    }

    #[test]
    fn incomplete_or_truncated_delivery_cannot_end_playback() {
        let start = Instant::now();
        for delivery in [None, Some((7, 610_000_000))] {
            let mut detector = approach(start, CastPhaseDto::Paused);
            for i in 6..18 {
                let s = sample(start + Duration::from_secs(i), 685.);
                assert!(detector.observe(&s, LENGTH, || delivery).is_none());
            }
        }
    }

    #[test]
    fn a_late_position_change_breaks_the_hold_even_on_the_last_tick() {
        let start = Instant::now();
        let mut detector = approach(start, CastPhaseDto::Paused);
        for i in 6..19 {
            let s = sample(start + Duration::from_secs(i), if i < 10 { 685. } else { 686. });
            assert!(detector.observe(&s, LENGTH, || COMPLETE).is_none());
        }
    }

    #[test]
    fn playing_without_a_duration_also_requires_a_stable_final_tick() {
        let start = Instant::now();
        let mut detector = approach(start, CastPhaseDto::Playing);
        for i in 6..=11 {
            let s = CastReceiverStatus {
                phase: CastPhaseDto::Playing, duration: None,
                ..sample(start + Duration::from_secs(i), 685.)
            };
            let evidence = detector.observe(&s, LENGTH, || COMPLETE);
            if i == 11 {
                assert!(matches!(evidence, Some(CastEndEvidence::DlnaRemuxTail { paused: false, .. })));
            } else {
                assert!(evidence.is_none());
            }
        }
    }

    #[test]
    fn broken_confirmation_cannot_rearm_while_receiver_stays_paused() {
        let start = Instant::now();
        for interruption in 0..8 {
            let mut detector = approach(start, CastPhaseDto::Paused);
            for i in 6..19 {
                let mut s = sample(start + Duration::from_secs(i), 685.);
                let mut delivery = COMPLETE;
                let mut duration = LENGTH;
                if i == 9 {
                    match interruption {
                        0 => duration = None, // explicit pause or missing source clock
                        1 => delivery = None,
                        2 => delivery = Some((8, 685_973_333)),
                        3 => s.media_replaced = true,
                        4 => s.dlna_media_status = DlnaMediaStatus::PositionUnavailable,
                        5 => s.duration = Some(123.0),
                        6 => s.position = None,
                        _ => continue,
                    }
                }
                if interruption == 7 && i == 10 { continue; }
                assert!(detector.observe(&s, duration, || delivery).is_none(), "case {interruption} at {i}");
            }
        }
    }
}
