//! Per-source transfer measurement, independent of the current player.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DOWNLOAD_SPEED_WINDOW: Duration = Duration::from_secs(2);
const DOWNLOAD_SPEED_STALE_AFTER: Duration = Duration::from_secs(2);
const DOWNLOAD_SPEED_MIN_SAMPLE_DURATION: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct DownloadSpeedSample {
    // Attribute a completed read across its actual wall-clock interval so large range/SMB
    // chunks do not quantize the two-second rolling rate into whole MiB/s steps.
    started_at: Instant,
    finished_at: Instant,
    bytes: u64,
}

#[derive(Clone)]
pub(crate) struct DownloadSpeedMeter {
    pub(super) trace: Option<crate::diagnostics::GatewayTrace>,
    generation: u64,
    // During an in-cache seek mpv keeps the existing reader. A new reader's
    // first bytes end this grace period for this track only.
    continuing: Option<(u64, Instant)>,
    generation_started_at: Instant,
    last_download_at: Option<Instant>,
    samples: VecDeque<DownloadSpeedSample>,
}

pub(crate) type DownloadSpeedMeterHandle = Arc<Mutex<DownloadSpeedMeter>>;

pub(crate) fn new_download_speed_meter() -> DownloadSpeedMeterHandle {
    Arc::new(Mutex::new(DownloadSpeedMeter::default()))
}

impl Default for DownloadSpeedMeter {
    fn default() -> Self {
        Self {
            trace: None,
            generation: 0,
            continuing: None,
            generation_started_at: Instant::now(),
            last_download_at: None,
            samples: VecDeque::new(),
        }
    }
}

impl DownloadSpeedMeter {
    fn record_transfer(
        &mut self,
        generation: u64,
        bytes: usize,
        started_at: Instant,
        finished_at: Instant,
    ) {
        self.record_transfer_at(generation, bytes, started_at, finished_at);
    }

    fn record_transfer_at(
        &mut self,
        generation: u64,
        bytes: usize,
        started_at: Instant,
        finished_at: Instant,
    ) {
        if bytes == 0 { return; }
        let started_at = started_at.min(finished_at);
        if generation != self.generation {
            let Some((oldest, seek)) = self.continuing else { return };
            if generation < oldest || generation > self.generation || started_at < seek { return; }
            // Several seeks can be coalesced without opening a new stream.
            self.continuing = Some((generation, seek));
        } else {
            self.continuing = None;
        }
        let starts_new_burst = self.last_download_at.is_none()
            || self.last_download_at.is_some_and(|last_download_at| {
                started_at
                    .checked_duration_since(last_download_at)
                    .is_some_and(|idle| idle > DOWNLOAD_SPEED_STALE_AFTER)
            });
        if starts_new_burst {
            self.samples.clear();
            self.generation_started_at = started_at;
        } else {
            self.generation_started_at = self.generation_started_at.min(started_at);
        }
        self.prune_samples(finished_at);
        self.samples.push_back(DownloadSpeedSample {
            started_at,
            finished_at,
            bytes: bytes as u64,
        });
        self.last_download_at = Some(
            self.last_download_at
                .map_or(finished_at, |last_download_at| last_download_at.max(finished_at)),
        );
    }

    pub(super) fn speed_bps(&self) -> f64 {
        self.speed_bps_at(Instant::now())
    }

    fn speed_bps_at(&self, now: Instant) -> f64 {
        let Some(last_download_at) = self.last_download_at else {
            return 0.0;
        };
        if now.duration_since(last_download_at) > DOWNLOAD_SPEED_STALE_AFTER {
            return 0.0;
        }
        let window_start = now
            .checked_sub(DOWNLOAD_SPEED_WINDOW)
            .unwrap_or(self.generation_started_at)
            .max(self.generation_started_at);
        let downloaded_bytes = self
            .samples
            .iter()
            .map(|sample| sample.bytes_in_window(window_start, now))
            .sum::<f64>();
        let elapsed = now
            .duration_since(window_start)
            .max(DOWNLOAD_SPEED_MIN_SAMPLE_DURATION)
            .as_secs_f64();
        downloaded_bytes / elapsed
    }

    pub(super) fn begin_generation(&mut self) -> u64 {
        self.begin_generation_at(Instant::now())
    }

    pub(super) fn begin_seek(&mut self, at: Instant) {
        let oldest = self.continuing.map_or(self.generation, |(oldest, _)| oldest);
        self.begin_generation_at(at);
        self.continuing = Some((oldest, at));
    }

    fn begin_generation_at(&mut self, now: Instant) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.continuing = None;
        self.generation_started_at = now;
        self.last_download_at = None;
        self.samples.clear();
        self.generation
    }

    fn prune_samples(&mut self, now: Instant) {
        let cutoff = now.checked_sub(DOWNLOAD_SPEED_WINDOW);
        while self
            .samples
            .front()
            .is_some_and(|sample| {
                cutoff.is_some_and(|cutoff| sample.finished_at < cutoff)
            })
        {
            self.samples.pop_front();
        }
    }
}

impl DownloadSpeedSample {
    fn bytes_in_window(&self, window_start: Instant, window_end: Instant) -> f64 {
        if self.finished_at < window_start || self.started_at > window_end {
            return 0.0;
        }
        let transfer_duration = self.finished_at.duration_since(self.started_at);
        if transfer_duration.is_zero() {
            return self.bytes as f64;
        }
        let overlap_start = self.started_at.max(window_start);
        let overlap_end = self.finished_at.min(window_end);
        let Some(overlap) = overlap_end.checked_duration_since(overlap_start) else {
            return 0.0;
        };
        self.bytes as f64 * overlap.as_secs_f64() / transfer_duration.as_secs_f64()
    }
}

#[derive(Clone)]
pub(super) struct DownloadSpeedRecorder {
    pub(super) trace: Option<crate::diagnostics::GatewayTrace>,
    meter: DownloadSpeedMeterHandle,
    generation: u64,
}

impl DownloadSpeedRecorder {
    pub(super) fn new(meter: DownloadSpeedMeterHandle) -> Self {
        let (generation, trace) = meter.lock().map(|m| (m.generation, m.trace.clone())).unwrap_or_default();
        Self { meter, generation, trace }
    }

    pub(super) fn record_transfer(&self, bytes: usize, started_at: Instant, finished_at: Instant) {
        if bytes != 0 {
            if let Some(trace) = &self.trace { trace.received(finished_at); }
        }
        if let Ok(mut meter) = self.meter.lock() {
            meter.record_transfer(self.generation, bytes, started_at, finished_at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_speed_meter_uses_a_bounded_rolling_window() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let generation = meter.begin_generation_at(start);
        meter.record_transfer_at(
            generation,
            64 * 1024,
            start,
            start + Duration::from_millis(100),
        );
        assert_eq!(
            meter.speed_bps_at(start + Duration::from_millis(100)),
            256.0 * 1024.0,
        );

        meter.record_transfer_at(
            generation,
            64 * 1024,
            start + Duration::from_millis(100),
            start + Duration::from_millis(1100),
        );
        let speed = meter.speed_bps_at(start + Duration::from_millis(1100));
        assert!(speed > 100.0 * 1024.0);
        assert!(speed < 130.0 * 1024.0);
        assert_eq!(meter.speed_bps_at(start + Duration::from_millis(3201)), 0.0);
    }

    #[test]
    fn download_speed_meter_ignores_reads_from_an_old_generation() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let old_generation = meter.begin_generation_at(start);
        let current_generation = meter.begin_generation_at(start + Duration::from_secs(1));
        meter.record_transfer_at(
            old_generation,
            64 * 1024,
            start + Duration::from_secs(1),
            start + Duration::from_millis(1100),
        );
        assert_eq!(meter.speed_bps_at(start + Duration::from_millis(1100)), 0.0);

        meter.record_transfer_at(
            current_generation,
            64 * 1024,
            start + Duration::from_millis(1100),
            start + Duration::from_millis(1200),
        );
        assert!(meter.speed_bps_at(start + Duration::from_millis(1200)) > 0.0);
    }

    #[test]
    fn download_speed_meter_starts_a_new_burst_after_becoming_stale() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let generation = meter.begin_generation_at(start);
        meter.record_transfer_at(
            generation,
            64 * 1024,
            start,
            start + Duration::from_millis(100),
        );
        meter.record_transfer_at(
            generation,
            64 * 1024,
            start + Duration::from_millis(2101),
            start + Duration::from_millis(2201),
        );

        assert_eq!(
            meter.speed_bps_at(start + Duration::from_millis(2201)),
            256.0 * 1024.0,
        );
    }

    #[test]
    fn download_speed_meter_weights_transfers_crossing_the_window_boundary() {
        let start = Instant::now();
        let mut meter = DownloadSpeedMeter::default();
        let generation = meter.begin_generation_at(start);
        meter.record_transfer_at(
            generation,
            2 * 1024 * 1024,
            start + Duration::from_millis(400),
            start + Duration::from_millis(1300),
        );
        meter.record_transfer_at(
            generation,
            2 * 1024 * 1024,
            start + Duration::from_millis(1300),
            start + Duration::from_millis(2100),
        );

        let speed = meter.speed_bps_at(start + Duration::from_millis(2800));
        assert!(speed > 1.5 * 1024.0 * 1024.0);
        assert!(speed < 1.6 * 1024.0 * 1024.0);
    }
}
