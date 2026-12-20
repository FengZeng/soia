//! Receiver reports are evidence for autoplay, but a single reset of the
//! receiver clock must not replace the position used for display and resume.
use super::{CastProtocolCommand, CastReceiverStatus, DlnaMediaStatus};
use soia_protocol::CastPhaseDto;
use std::time::{Duration, Instant};

// A receiver can spend several polls transitioning without reporting its clock.
// A later unrelated clock reset must still go through normal rewind detection.
const SEEK_CONFIRMATION_WINDOW: Duration = Duration::from_secs(15);

struct PendingSeek {
    target: f64,
    expires_at: Instant,
}

#[derive(Default)]
pub(super) struct CastProgress {
    pub(super) position: Option<f64>,
    pub(super) duration: Option<f64>,
    rewind: Option<f64>,
    pending_seek: Option<PendingSeek>,
}

impl CastProgress {
    pub(super) fn observe(&mut self, sample: &CastReceiverStatus, command: Option<CastProtocolCommand>) {
        let now = sample.observed_at.unwrap_or_else(Instant::now);
        let pending = |target| PendingSeek { target, expires_at: now + SEEK_CONFIRMATION_WINDOW };
        match command {
            Some(CastProtocolCommand::SeekAbsolute { position }) => {
                self.pending_seek = Some(pending(position));
                self.rewind = None;
            }
            Some(CastProtocolCommand::SeekRelative { seconds }) => {
                self.pending_seek = self.position.map(|p| pending((p + seconds).max(0.0)));
                self.rewind = None;
            }
            Some(CastProtocolCommand::Stop) => self.pending_seek = None,
            _ => {}
        }
        if sample.media_replaced || self.pending_seek.as_ref().is_some_and(|seek| now >= seek.expires_at) {
            self.pending_seek = None;
        }
        let previous_rewind = self.rewind.take();
        if sample.media_replaced || matches!(sample.dlna_media_status,
            DlnaMediaStatus::TransportError | DlnaMediaStatus::PositionUnavailable
            | DlnaMediaStatus::MediaIdentityUnavailable | DlnaMediaStatus::UnconfirmedEndOfMedia
        ) {
            return;
        }

        let duration = sample.duration.filter(|d| d.is_finite() && *d > 0.0);
        let Some(position) = sample.position.filter(|p| p.is_finite() && *p >= 0.0) else {
            return;
        };
        if duration.or(self.duration).is_some_and(|d| position > d + 1.0) {
            return;
        }
        if sample.phase == CastPhaseDto::Stopped && position == 0.0 {
            return;
        }
        let stable = matches!(sample.phase, CastPhaseDto::Playing | CastPhaseDto::Paused);
        let at_target = stable && self.pending_seek.as_ref().is_some_and(|seek| {
            // A paused pre-seek clock near the start cannot confirm a return to zero.
            if seek.target == 0.0 && sample.phase == CastPhaseDto::Paused {
                position == 0.0
            } else {
                (position - seek.target).abs() <= 2.0
            }
        });
        if self.position.is_some_and(|previous| position < previous) {
            if !stable {
                return;
            }
            // A TV remote can also seek. Look for a progressing clock, or a
            // stable positive paused position. Repeated zeroes alone prove nothing.
            let confirmed = previous_rewind.is_some_and(|candidate| {
                (position > candidate && position - candidate <= 3.0)
                    || (sample.phase == CastPhaseDto::Paused && position == candidate && position > 0.0)
            });
            if !at_target && !confirmed {
                self.rewind = Some(position);
                return;
            }
        }
        if at_target {
            self.pending_seek = None;
        }
        self.position = Some(position);
        self.duration = duration.or(self.duration);
    }
}
