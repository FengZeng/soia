//! A broken GET can leave the receiver playing buffered data or retrying the
//! URL. Block autoplay at once, then wait for progress to actually stop.
use tokio::time::{Duration, Instant};

const STALL_GRACE: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct RemuxFailureWatch(Option<FailedTransfer>);

struct FailedTransfer {
    id: u64,
    position: f64,
    since: Instant,
}

#[derive(PartialEq, Debug)]
pub(super) enum RemuxStatus {
    Normal,
    Draining,
    Interrupted(u64),
}

impl RemuxFailureWatch {
    pub(super) fn observe(&mut self, failed: Option<u64>, position: f64, at: Instant) -> RemuxStatus {
        let Some(id) = failed else {
            self.0 = None;
            return RemuxStatus::Normal;
        };
        if let Some(last) = &self.0 {
            if last.id == id && last.position == position {
                return if at.saturating_duration_since(last.since) >= STALL_GRACE {
                    RemuxStatus::Interrupted(id)
                } else {
                    RemuxStatus::Draining
                };
            }
        }
        self.0 = Some(FailedTransfer { id, position, since: at });
        RemuxStatus::Draining
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RemuxStatus::*;

    #[test]
    fn failed_producer_blocks_autoplay_while_buffered_playback_drains() {
        let mut watch = RemuxFailureWatch::default();
        let start = Instant::now();
        assert_eq!(watch.observe(None, 558., start), Normal);
        for i in 0..=35 {
            let at = start + Duration::from_secs(i);
            assert_eq!(watch.observe(Some(7), 558. + i as f64, at), Draining);
        }
        let end = start + Duration::from_secs(35);
        assert_eq!(watch.observe(Some(7), 593., end + Duration::from_secs(2)), Draining);
        assert_eq!(watch.observe(Some(7), 593., end + STALL_GRACE), Interrupted(7));
    }

    #[test]
    fn receiver_retry_or_superseded_get_invalidates_the_failure() {
        let mut watch = RemuxFailureWatch::default();
        let start = Instant::now();
        assert_eq!(watch.observe(Some(7), 0., start), Draining);
        assert_eq!(watch.observe(None, 0., start + STALL_GRACE), Normal);
        let later = start + STALL_GRACE * 2;
        assert_eq!(watch.observe(Some(8), 0., later), Draining);
        assert_eq!(watch.observe(Some(9), 0., later + STALL_GRACE), Draining);
        assert_eq!(watch.observe(Some(9), 0., later + STALL_GRACE * 2), Interrupted(9));
        assert_eq!(watch.observe(None, 0., later + STALL_GRACE * 3), Normal);
    }
}
