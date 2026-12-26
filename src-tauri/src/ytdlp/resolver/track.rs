//! All tracks and HLS children share one playback attempt. Never log media URLs
//! or request header values.
use super::{cache, selection::Format};
use crate::ytdlp::AudioFallback;
use std::sync::{Arc, OnceLock, atomic::{AtomicBool, Ordering}};
use std::time::Duration;
use url::Url;

fn ttl(expires_at: Option<i64>) -> String {
    expires_at.map_or_else(|| "unknown".into(), |end|
        end.saturating_sub(chrono::Utc::now().timestamp()).to_string())
}

pub(super) struct Attempt {
    pub origin: Arc<cache::Origin>,
    pub retried: bool,
    client_hit: bool,
    bypassed_cache: bool,
    denied: OnceLock<()>,
}

impl Attempt {
    pub(super) fn new(batch: &cache::Batch, retried: bool) -> Self {
        Self { origin: batch.origin.clone(), retried, client_hit: batch.client_hit,
            bypassed_cache: batch.bypassed_cache, denied: OnceLock::new() }
    }

    pub(super) fn denied(&self) -> bool { self.denied.get().is_some() }
}

pub(crate) struct Track {
    attempt: Arc<Attempt>,
    role: &'static str,
    // Same indices as the gateway's audio selection. Zero is the primary.
    expires_at: Vec<Option<i64>>,
    opened: AtomicBool,
}

impl Track {
    pub(super) fn new(attempt: Arc<Attempt>, format: &Format, fallbacks: &[AudioFallback]) -> Self {
        let role = match format.kind.as_str() {
            "audio" => "audio", "video" => "video", "combined" => "combined",
            "manifest" => "manifest", _ => "unknown",
        };
        let host = Url::parse(&format.url).ok();
        let origin = &attempt.origin;
        log::info!("Selected resolver track request_id={} batch={} track={role} {} host={} ttl_s={} cache={} refresh={}",
            origin.meta.request_id, origin.revision, format.diagnostics(),
            host.as_ref().and_then(Url::host_str).unwrap_or("-"), ttl(format.expires_at),
            if attempt.client_hit { "client" } else { origin.meta.cache }, attempt.bypassed_cache);
        let expires_at = std::iter::once(format.expires_at)
            .chain(fallbacks.iter().map(|f| f.expires_at)).collect();
        Self { attempt, role, expires_at, opened: AtomicBool::new(false) }
    }

    // Only observe the final status after audio fallback or range recovery.
    pub(crate) fn final_status(&self, status: u16) {
        if !matches!(status, 401 | 403 | 410) { return; }
        let a = &self.attempt;
        a.denied.get_or_init(|| {
            let invalidated = cache::reject(&a.origin);
            log::warn!("Resolver media denied request_id={} batch={} track={} status={} invalidated={} retry_eligible={}",
                a.origin.meta.request_id, a.origin.revision, self.role, status, invalidated, !a.retried);
        });
    }

    fn ttl(&self, index: usize) -> String {
        ttl(self.expires_at.get(index).copied().flatten())
    }

    pub(crate) fn response(&self, status: Option<u16>, host: &str, redirects: Option<usize>,
        range: &str, elapsed: Duration, index: usize,
    ) {
        let level = if !status.is_some_and(|s| (200..300).contains(&s)) { log::Level::Warn }
            else if !self.opened.swap(true, Ordering::Relaxed) { log::Level::Info } else { log::Level::Debug };
        let origin = &self.attempt.origin;
        log::log!(level, "Resolver track response request_id={} batch={} track={} status={} host={} redirects={} range={} elapsed_ms={} ttl_s={} refresh={} fallback={}",
            origin.meta.request_id, origin.revision, self.role,
            status.map_or_else(|| "transport_error".into(), |n| n.to_string()),
            host, redirects.map_or_else(|| "unknown".into(), |n| n.to_string()),
            range, elapsed.as_millis(), self.ttl(index),
            self.attempt.bypassed_cache, index > 0);
    }
}

#[cfg(test)]
impl Track {
    pub(crate) fn test_audio() -> Arc<Self> {
        use super::{Server, client::ResponseMeta};
        let key = Arc::new(cache::PageKey {
            server: Server { instance_id: "test".into(), name: "".into(), address: "".into(), auth: "none".into(),
                route: "default".into(), discovered: false, credential_id: None },
            page: "https://example.org/watch".into(),
        });
        let origin = Arc::new(cache::Origin {
            key, revision: u64::MAX, meta: ResponseMeta { request_id: "-".into(), cache: "miss" },
        });
        let attempt = Arc::new(Attempt { origin, client_hit: false, retried: false,
            bypassed_cache: false, denied: OnceLock::new() });
        Arc::new(Self { attempt, role: "audio", expires_at: vec![None], opened: AtomicBool::new(false) })
    }

    pub(crate) fn was_denied(&self) -> bool { self.attempt.denied() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_audio_choice_uses_its_own_expiry() {
        let now = chrono::Utc::now().timestamp();
        let format: Format = serde_json::from_value(serde_json::json!({
            "id":"a", "type":"audio", "protocol":"http", "url":"https://example.org/primary",
            "headers":{}, "expires_at":now + 600
        })).unwrap();
        let fallback = |expires_at| AudioFallback {
            url: Url::parse("https://example.org/backup").unwrap(), headers: vec![], available_at: None, expires_at,
        };
        let fallbacks = [fallback(Some(now + 120)), fallback(None)];
        let track = Track::new(Track::test_audio().attempt.clone(), &format, &fallbacks);
        assert_eq!(track.expires_at, [Some(now + 600), Some(now + 120), None]);
        assert_eq!(track.ttl(2), "unknown");
    }
}
