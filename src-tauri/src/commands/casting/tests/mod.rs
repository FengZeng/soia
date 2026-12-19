use crate::casting::{CastReceiverStatus, DlnaMediaStatus};
use crate::protocol::{CastPhaseDto, CastSnapshotDto};

mod traces;

pub(super) fn status(phase: CastPhaseDto, position: f64, duration: f64) -> CastSnapshotDto {
    CastSnapshotDto { phase, position, duration, ..Default::default() }
}

pub(super) fn receiver_sample(phase: CastPhaseDto, dlna_media_status: DlnaMediaStatus) -> CastReceiverStatus {
    CastReceiverStatus {
        phase, dlna_media_status, position: None, duration: None, volume: None, muted: None,
        seekable: false, ended_naturally: false, media_replaced: false, observed_at: None,
    }
}
