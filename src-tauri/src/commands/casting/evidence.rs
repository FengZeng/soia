//! Receiver evidence and the checks shared by polling and pre-LOAD confirmation.
use crate::casting::{CastReceiverStatus, DlnaMediaStatus};
use crate::protocol::CastPhaseDto;
use crate::AppState;

pub(crate) struct CastEndOfFile<'a> {
    pub(crate) session_id: &'a str,
    pub(super) playback_session_id: Option<&'a str>,
    pub(super) control_revision: u64,
    pub(super) cancellation_revision: u64,
    pub(super) evidence: CastEndEvidence,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum CastEndEvidence {
    Stopped,
    Reported,
    DlnaEndOfMedia,
    DlnaFinished(f64),
    DlnaPlayingTail { position: f64, duration: f64, delivery: u64 },
    DlnaRemuxTail { paused: bool, position: f64, reported_duration: Option<f64>, delivery: u64 },
    DlnaStoppedTail { position: f64, duration: f64, delivery: u64 },
    PlayingEndpoint(f64),
}

// PositionUnavailable also blocks confirmation, but does not invalidate
// progress in the same way as an explicit transport or media identity error.
pub(super) fn vetoes_end(status: DlnaMediaStatus) -> bool {
    matches!(status, DlnaMediaStatus::TransportError | DlnaMediaStatus::UnconfirmedEndOfMedia
        | DlnaMediaStatus::MediaIdentityUnavailable)
}

impl CastEndEvidence {
    fn matches(self, cast: &CastReceiverStatus) -> bool {
        if cast.media_replaced {
            return matches!(self, Self::Stopped);
        }
        if !matches!(self, Self::Stopped) && (vetoes_end(cast.dlna_media_status)
            || cast.dlna_media_status == DlnaMediaStatus::PositionUnavailable)
        {
            return false;
        }
        match self {
            Self::Stopped => cast.phase == CastPhaseDto::Stopped,
            Self::Reported => cast.phase == CastPhaseDto::Stopped && cast.ended_naturally,
            Self::DlnaEndOfMedia => cast.dlna_media_status == DlnaMediaStatus::EndOfMedia
                && matches!(cast.phase, CastPhaseDto::Playing | CastPhaseDto::Stopped),
            Self::DlnaFinished(duration) => cast.phase == CastPhaseDto::Stopped
                && (cast.duration.unwrap_or_default() == 0.0 || cast.duration == Some(duration))
                && (cast.ended_naturally || cast.position.unwrap_or_default() == 0.0),
            Self::DlnaPlayingTail { position, duration, .. } => cast.phase == CastPhaseDto::Playing
                && cast.dlna_media_status == DlnaMediaStatus::CurrentMedia
                && cast.position == Some(position)
                && cast.duration == Some(duration),
            Self::DlnaRemuxTail { paused, position, reported_duration, .. } => {
                let phase = if paused { CastPhaseDto::Paused } else { CastPhaseDto::Playing };
                cast.phase == phase && cast.dlna_media_status == DlnaMediaStatus::CurrentMedia
                    && cast.position == Some(position) && cast.duration == reported_duration
            }
            Self::DlnaStoppedTail { position, duration, .. } => cast.phase == CastPhaseDto::Stopped
                && cast.dlna_media_status == DlnaMediaStatus::CurrentMedia
                // The receiver may finish clearing its position during source preparation.
                && (cast.position == Some(position) || cast.position == Some(0.0))
                && cast.duration == Some(duration),
            Self::PlayingEndpoint(duration) => match cast.phase {
                CastPhaseDto::Playing => cast.duration == Some(duration)
                    && cast.position.is_some_and(|position| position >= duration),
                CastPhaseDto::Stopped => cast.ended_naturally,
                _ => false,
            },
        }
    }

    pub(super) fn confirmed_by(self, sample: &CastReceiverStatus, delivery: impl FnOnce() -> Option<u64>) -> bool {
        self.matches(sample) && self.matches_delivery(delivery)
    }

    fn matches_delivery(self, current_delivery: impl FnOnce() -> Option<u64>) -> bool {
        match self {
            Self::DlnaPlayingTail { delivery, .. } | Self::DlnaStoppedTail { delivery, .. }
                | Self::DlnaRemuxTail { delivery, .. } => {
                current_delivery() == Some(delivery)
            }
            _ => true,
        }
    }
}

impl CastEndOfFile<'_> {
    pub(crate) fn matches_receiver(&self, sample: &CastReceiverStatus) -> bool {
        // The producer can fail while the next episode is being resolved.
        // Even a receiver's explicit END_OF_MEDIA can refer to a truncated GET.
        self.evidence.confirmed_by(sample, || match self.evidence {
            CastEndEvidence::DlnaRemuxTail { .. } => {
                crate::media_gateway::cast_remux_tail_delivery(self.session_id).map(|(id, _)| id)
            }
            _ => crate::media_gateway::cast_local_file_tail_delivery(self.session_id),
        }) && (sample.media_replaced || crate::media_gateway::cast_remux_failure(self.session_id).is_none())
    }

    pub(crate) fn intent_is_current(&self, state: &AppState) -> bool {
        state.playback_state.current().playback_session_id.as_deref() == self.playback_session_id
            && state.casting_service.playback_control_revision(self.session_id)
                == Some(self.control_revision)
            && state.playback_load_coordinator.cancellation_revision() == self.cancellation_revision
            && !state.casting_service.disconnect_pending()
            && !state.casting_service.playback_control_pending()
    }

    pub(crate) fn is_current(&self, state: &AppState) -> bool {
        let (cast, sample) = state.casting_service.current_receiver_sample();
        cast.session_id.as_deref() == Some(self.session_id)
            && self.intent_is_current(state)
            && sample.is_some_and(|sample| self.matches_receiver(&sample))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: CastPhaseDto) -> CastReceiverStatus {
        CastReceiverStatus {
            phase, position: Some(0.0), duration: Some(60.0), volume: Some(25.0),
            muted: Some(false), seekable: true, ended_naturally: false, media_replaced: false, observed_at: None,
            dlna_media_status: DlnaMediaStatus::Unconfirmed,
        }
    }

    #[test]
    fn producer_failure_during_next_episode_resolution_vetoes_receiver_eof() {
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut sample = status(CastPhaseDto::Stopped);
        sample.dlna_media_status = DlnaMediaStatus::EndOfMedia;
        sample.ended_naturally = true;
        let end = |evidence| CastEndOfFile {
            session_id: &session_id, playback_session_id: None, control_revision: 0,
            cancellation_revision: 0, evidence,
        };
        let evidence = [
            CastEndEvidence::Reported, CastEndEvidence::DlnaEndOfMedia,
            CastEndEvidence::DlnaFinished(60.0), CastEndEvidence::PlayingEndpoint(60.0),
        ];
        for kind in evidence {
            assert!(end(kind).matches_receiver(&sample));
        }
        crate::media_gateway::register_failed_remux_for_test(&session_id, 7);
        for kind in evidence {
            assert!(!end(kind).matches_receiver(&sample));
        }
        crate::media_gateway::revoke_cast_media_session(&session_id);
    }

    #[test]
    fn receiver_stop_supersedes_a_playing_endpoint_fallback() {
        let mut latest = status(CastPhaseDto::Playing);
        latest.position = Some(60.0);
        let evidence = CastEndEvidence::PlayingEndpoint(60.0);
        assert!(evidence.matches(&latest));
        latest.position = None;
        assert!(!evidence.matches(&latest));
        latest.phase = CastPhaseDto::Stopped;
        latest.position = Some(0.0);
        assert!(!evidence.matches(&latest));

        latest.position = Some(60.0);
        latest.ended_naturally = true;
        assert!(evidence.matches(&latest));
    }

    #[test]
    fn fresh_cast_status_must_confirm_the_same_end() {
        let evidence = CastEndEvidence::DlnaFinished(60.0);
        let mut latest = status(CastPhaseDto::Stopped);
        assert!(evidence.matches(&latest));
        assert!(!CastEndEvidence::Reported.matches(&latest));
        latest.ended_naturally = true;
        assert!(CastEndEvidence::Reported.matches(&latest));
        latest.ended_naturally = false;
        latest.position = Some(35.0);
        assert!(!evidence.matches(&latest));
        latest.position = None;
        latest.duration = Some(42.0);
        assert!(!evidence.matches(&latest));
        latest.phase = CastPhaseDto::Playing;
        latest.ended_naturally = true;
        assert!(!evidence.matches(&latest));
    }

    #[test]
    fn fresh_dlna_status_rejects_a_retained_position_below_the_endpoint() {
        let evidence = CastEndEvidence::DlnaFinished(60.0);
        let mut latest = status(CastPhaseDto::Stopped);
        latest.position = Some(59.0);
        assert!(!evidence.matches(&latest));

        latest.duration = None;
        assert!(!evidence.matches(&latest));
        latest.position = Some(0.0);
        assert!(evidence.matches(&latest));
        latest.position = None;
        latest.duration = Some(0.0);
        assert!(evidence.matches(&latest));

        latest.duration = Some(60.0);
        latest.position = Some(60.0);
        latest.ended_naturally = true;
        assert!(evidence.matches(&latest));
    }

    #[test]
    fn fresh_dlna_status_vetoes_a_changed_stop_or_replay() {
        let evidence = CastEndEvidence::DlnaFinished(60.0);
        let mut latest = status(CastPhaseDto::Stopped);
        latest.position = Some(58.0);
        assert!(!evidence.matches(&latest));
        latest.position = Some(59.5);
        assert!(!evidence.matches(&latest));

        latest.position = Some(0.0);
        latest.duration = Some(61.0);
        assert!(!evidence.matches(&latest));
        latest.duration = Some(60.0);
        latest.phase = CastPhaseDto::Playing;
        assert!(!evidence.matches(&latest));
        latest.phase = CastPhaseDto::Paused;
        assert!(!evidence.matches(&latest));
        latest.phase = CastPhaseDto::Stopped;
        latest.media_replaced = true;
        assert!(!evidence.matches(&latest));
    }

    #[test]
    fn explicit_dlna_end_accepts_playing_or_stopped_without_position_evidence() {
        let evidence = CastEndEvidence::DlnaEndOfMedia;
        let mut latest = status(CastPhaseDto::Playing);
        latest.duration = None;
        latest.position = None;
        latest.dlna_media_status = DlnaMediaStatus::EndOfMedia;
        assert!(evidence.matches(&latest));

        latest.phase = CastPhaseDto::Stopped;
        latest.position = Some(0.0);
        assert!(evidence.matches(&latest));
        latest.media_replaced = true;
        assert!(!evidence.matches(&latest));
        latest.media_replaced = false;

        latest.phase = CastPhaseDto::Paused;
        assert!(!evidence.matches(&latest));
        latest.phase = CastPhaseDto::Buffering;
        assert!(!evidence.matches(&latest));
        latest.phase = CastPhaseDto::Stopped;
        for status in [
            DlnaMediaStatus::Unconfirmed,
            DlnaMediaStatus::CurrentMedia,
            DlnaMediaStatus::UnconfirmedEndOfMedia,
            DlnaMediaStatus::TransportError,
        ] {
            latest.dlna_media_status = status;
            assert!(!evidence.matches(&latest));
        }
    }

    #[test]
    fn dlna_tail_requires_the_same_playing_sample_and_confirmed_media() {
        let evidence = CastEndEvidence::DlnaPlayingTail { position: 59.0, duration: 60.0, delivery: 7 };
        let mut latest = status(CastPhaseDto::Playing);
        latest.position = Some(59.0);
        latest.dlna_media_status = DlnaMediaStatus::CurrentMedia;
        assert!(evidence.matches(&latest));

        for position in [None, Some(0.0), Some(58.0), Some(60.0)] {
            latest.position = position;
            assert!(!evidence.matches(&latest));
        }
        latest.position = Some(59.0);
        for duration in [None, Some(0.0), Some(61.0)] {
            latest.duration = duration;
            assert!(!evidence.matches(&latest));
        }
        latest.duration = Some(60.0);
        for phase in [CastPhaseDto::Paused, CastPhaseDto::Buffering, CastPhaseDto::Stopped] {
            latest.phase = phase;
            assert!(!evidence.matches(&latest));
        }
        latest.phase = CastPhaseDto::Playing;
        latest.media_replaced = true;
        assert!(!evidence.matches(&latest));
        latest.media_replaced = false;
        for status in [DlnaMediaStatus::Unconfirmed, DlnaMediaStatus::TransportError, DlnaMediaStatus::EndOfMedia] {
            latest.dlna_media_status = status;
            assert!(!evidence.matches(&latest));
        }
        assert!(CastEndEvidence::DlnaEndOfMedia.matches(&latest));
    }

    #[test]
    fn dlna_rounded_reset_requires_the_same_zero_position_and_completed_transfer() {
        let evidence = CastEndEvidence::DlnaStoppedTail { position: 0.0, duration: 260.0, delivery: 7 };
        let mut reset = status(CastPhaseDto::Stopped);
        reset.duration = Some(260.0);
        reset.dlna_media_status = DlnaMediaStatus::CurrentMedia;
        assert!(evidence.matches(&reset) && evidence.matches_delivery(|| Some(7)));
        assert!(!evidence.matches_delivery(|| Some(8)));
        assert!(!evidence.matches_delivery(|| None));
        for changed in [
            CastReceiverStatus { phase: CastPhaseDto::Playing, ..reset.clone() },
            CastReceiverStatus { position: None, ..reset.clone() },
            CastReceiverStatus { position: Some(259.0), ..reset.clone() },
            CastReceiverStatus { duration: Some(0.0), ..reset.clone() },
            CastReceiverStatus { media_replaced: true, ..reset.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::Unconfirmed, ..reset },
        ] {
            assert!(!evidence.matches(&changed));
        }
    }

    #[test]
    fn stopped_tail_rechecks_the_same_receiver_state_and_completed_transfer_before_load() {
        let evidence = CastEndEvidence::DlnaStoppedTail { position: 59.0, duration: 60.0, delivery: 7 };
        let mut stopped = status(CastPhaseDto::Stopped);
        stopped.position = Some(59.0);
        stopped.dlna_media_status = DlnaMediaStatus::CurrentMedia;
        assert!(evidence.matches(&stopped));
        let cleared = CastReceiverStatus { position: Some(0.0), ..stopped.clone() };
        assert!(evidence.matches(&cleared));
        assert!(evidence.matches_delivery(|| Some(7)));
        assert!(!evidence.matches_delivery(|| Some(8)));
        assert!(!evidence.matches_delivery(|| None));
        for changed in [
            CastReceiverStatus { phase: CastPhaseDto::Playing, ..stopped.clone() },
            CastReceiverStatus { phase: CastPhaseDto::Paused, ..stopped.clone() },
            CastReceiverStatus { position: None, ..stopped.clone() },
            CastReceiverStatus { position: Some(58.0), ..stopped.clone() },
            CastReceiverStatus { duration: Some(61.0), ..stopped.clone() },
            CastReceiverStatus { media_replaced: true, ..stopped.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::Unconfirmed, ..stopped.clone() },
            CastReceiverStatus { dlna_media_status: DlnaMediaStatus::TransportError, ..stopped },
        ] {
            assert!(!evidence.matches(&changed));
        }
    }

    #[test]
    fn dlna_tail_requires_the_original_gateway_delivery() {
        let tail = CastEndEvidence::DlnaPlayingTail { position: 59.0, duration: 60.0, delivery: 7 };
        assert!(tail.matches_delivery(|| Some(7)));
        assert!(!tail.matches_delivery(|| Some(8)));
        assert!(!tail.matches_delivery(|| None));
        assert!(CastEndEvidence::DlnaEndOfMedia.matches_delivery(|| panic!("explicit end needs no transfer")));
        assert!(CastEndEvidence::Reported.matches_delivery(|| panic!("Chromecast needs no transfer")));
    }

    #[test]
    fn dlna_error_or_unknown_status_vetoes_natural_end_but_allows_local_restore() {
        for media_status in [
            DlnaMediaStatus::TransportError, DlnaMediaStatus::UnconfirmedEndOfMedia,
            DlnaMediaStatus::PositionUnavailable, DlnaMediaStatus::MediaIdentityUnavailable,
        ] {
            let mut latest = status(CastPhaseDto::Stopped);
            latest.ended_naturally = true;
            latest.dlna_media_status = media_status;
            let finished = CastEndEvidence::DlnaFinished(60.0);
            assert!(!finished.matches(&latest));
            assert!(!CastEndEvidence::DlnaEndOfMedia.matches(&latest));
            assert!(!CastEndEvidence::PlayingEndpoint(60.0).matches(&latest));
            assert!(CastEndEvidence::Stopped.matches(&latest));

            latest.phase = CastPhaseDto::Playing;
            latest.position = Some(60.0);
            assert!(!CastEndEvidence::PlayingEndpoint(60.0).matches(&latest));
            assert!(!CastEndEvidence::Stopped.matches(&latest));
        }
    }
}
