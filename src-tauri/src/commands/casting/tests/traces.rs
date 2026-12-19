//! Anonymized DLNA stops recorded on 2026-12-14. The first three traces
//! predate the fix. Later outcomes describe live playback, not a simulated LOAD.
use super::{receiver_sample, status};
use super::super::dlna_end::DlnaEndDetector;
use super::super::evidence::CastEndEvidence;
use crate::casting::DlnaMediaStatus;
use crate::protocol::CastPhaseDto;
use tokio::time::{Duration, Instant};

#[derive(serde::Deserialize, Debug)]
struct Trace {
    time: String,
    episode: String,
    position: Option<f64>,
    duration: Option<f64>,
    previous: (f64, f64, u64),
    prior_tick_ms: Option<u64>,
    run: Option<(f64, u64)>,
    status: String,
    replaced: bool,
    delivered: bool,
    delivered_before_stop: Option<bool>,
    observed: String,
    outcome: Option<String>,
    expected: String,
}

#[test]
fn replay_dlna_receiver_stops_from_december_14() {
    let traces: Vec<Trace> = serde_json::from_str(include_str!("dlna_traces.json")).unwrap();
    let mut counts = (0, 0, 0);
    for trace in traces {
        let mut detector = DlnaEndDetector::default();
        let (position, duration, age_ms) = trace.previous;
        let first_ms = trace.run.map(|(_, ms)| ms).or(trace.prior_tick_ms).unwrap_or(age_ms);
        let stopped_at = Instant::now() + Duration::from_millis(first_ms);
        let previous_at = stopped_at - Duration::from_millis(age_ms);
        let delivery = trace.delivered.then_some(3);
        let before = trace.delivered_before_stop.unwrap_or(false).then_some(3);
        let mut playing = |pos, at: Instant| {
            let snapshot = status(CastPhaseDto::Playing, pos, duration);
            let mut sample = receiver_sample(CastPhaseDto::Playing, DlnaMediaStatus::CurrentMedia);
            sample.position = Some(pos);
            sample.duration = Some(duration);
            sample.observed_at = Some(at.into_std());
            assert!(detector.observe(&snapshot, &sample, at, || before).is_none(), "{trace:?}");
        };
        // The stop log records the start and end of the run, not intervening polls.
        // Interpolate only the missing ticks, keeping both recorded timestamps exact.
        if let Some((start, run_ms)) = trace.run {
            let start_at = stopped_at - Duration::from_millis(run_ms);
            let steps = (position - start) as u32;
            for tick in 0..steps {
                playing(start + f64::from(tick), start_at + (previous_at - start_at) * tick / steps);
            }
        } else if let Some(prior_ms) = trace.prior_tick_ms {
            playing(position - 1.0, stopped_at - Duration::from_millis(prior_ms));
        }
        playing(position, previous_at);

        let media = match trace.status.as_str() {
            "CurrentMedia" => DlnaMediaStatus::CurrentMedia,
            "Unconfirmed" => DlnaMediaStatus::Unconfirmed,
            status => panic!("unknown recorded DLNA status {status}"),
        };
        let mut sample = receiver_sample(CastPhaseDto::Stopped, media);
        sample.position = trace.position;
        sample.duration = trace.duration;
        sample.observed_at = Some(stopped_at.into_std());
        sample.media_replaced = trace.replaced;
        sample.ended_naturally = sample.position.zip(sample.duration)
            .is_some_and(|(pos, len)| len > 0.0 && pos >= len);
        let stopped = status(CastPhaseDto::Stopped, trace.position.unwrap_or_default(), trace.duration.unwrap_or_default());
        let evidence = detector.observe(&stopped, &sample, stopped_at, || delivery)
            .unwrap_or(CastEndEvidence::Stopped);
        assert!(evidence.confirmed_by(&sample, || delivery), "receiver recheck failed for {trace:?}");
        let actual = match evidence {
            CastEndEvidence::DlnaFinished(len) if len == duration => "DlnaFinished",
            CastEndEvidence::DlnaStoppedTail { position: pos, duration: len, delivery: id }
                if Some(pos) == trace.position && len == duration && Some(id) == delivery => "DlnaStoppedTail",
            CastEndEvidence::Stopped => "Stopped",
            other => panic!("unexpected {other:?} for {trace:?}"),
        };
        assert_eq!(actual, trace.expected, "episode {} at {}", trace.episode, trace.time);
        match (trace.observed.as_str(), trace.outcome.as_deref()) {
            ("Stopped", None) if trace.replaced => {
                assert_eq!(actual, "Stopped");
                counts.2 += 1;
            }
            ("Stopped", None) => {
                assert_eq!(actual, "DlnaStoppedTail");
                counts.0 += 1;
            }
            (recorded, Some("Advanced")) => {
                assert_eq!(actual, recorded);
                counts.1 += 1;
            }
            _ => panic!("unexpected logged outcome {trace:?}"),
        }
    }
    assert_eq!(counts, (3, 19, 1));
}
