use super::MediaSourceBackend;
use log::debug;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MEDIA_SOURCE_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const MEDIA_SOURCE_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
const MEDIA_SOURCE_MAX_ENTRIES: usize = 8192;
const MEDIA_SOURCE_TARGET_ENTRIES: usize = 6144;

static MEDIA_SOURCE_REGISTRY: OnceLock<Mutex<MediaSourceRegistry>> =
    OnceLock::new();

struct MediaSourceEntry {
    backend: Arc<dyn MediaSourceBackend>,
    last_access: Instant,
}

pub(super) struct MediaSourceRegistry {
    entries: HashMap<String, MediaSourceEntry>,
    last_cleanup: Instant,
}

impl MediaSourceRegistry {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            entries: HashMap::new(),
            last_cleanup: now,
        }
    }

    pub(super) fn insert(&mut self, token: String, backend: Arc<dyn MediaSourceBackend>) {
        let now = Instant::now();
        self.cleanup_if_due(now);
        self.entries.insert(
            token,
            MediaSourceEntry {
                backend,
                last_access: now,
            },
        );
        self.enforce_limit(now);
    }

    pub(super) fn get(&mut self, token: &str) -> Option<Arc<dyn MediaSourceBackend>> {
        let now = Instant::now();
        self.cleanup_if_due(now);
        let entry = self.entries.get_mut(token)?;
        entry.last_access = now;
        Some(entry.backend.clone())
    }

    pub(super) fn remove(&mut self, token: &str) -> Option<Arc<dyn MediaSourceBackend>> {
        self.entries.remove(token).map(|entry| entry.backend)
    }

    pub(super) fn find_token_matching(
        &mut self,
        matches: impl Fn(&dyn MediaSourceBackend) -> bool,
    ) -> Option<String> {
        let now = Instant::now();
        self.cleanup_if_due(now);
        for (token, entry) in self.entries.iter_mut() {
            if matches(entry.backend.as_ref()) {
                entry.last_access = now;
                return Some(token.clone());
            }
        }
        None
    }

    fn cleanup_if_due(&mut self, now: Instant) {
        if now.duration_since(self.last_cleanup) < MEDIA_SOURCE_CLEANUP_INTERVAL
            && self.entries.len() <= MEDIA_SOURCE_MAX_ENTRIES
        {
            return;
        }
        self.cleanup_idle(now);
    }

    fn cleanup_idle(&mut self, now: Instant) {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| now.duration_since(entry.last_access) <= MEDIA_SOURCE_IDLE_TIMEOUT);
        self.last_cleanup = now;
        let removed = before.saturating_sub(self.entries.len());
        if removed > 0 {
            debug!("media gateway: cleaned up {removed} idle backend token(s)");
        }
    }

    fn enforce_limit(&mut self, now: Instant) {
        if self.entries.len() <= MEDIA_SOURCE_MAX_ENTRIES {
            return;
        }
        let remove_count = self
            .entries
            .len()
            .saturating_sub(MEDIA_SOURCE_TARGET_ENTRIES);
        let mut oldest = self
            .entries
            .iter()
            .map(|(token, entry)| (token.clone(), entry.last_access))
            .collect::<Vec<_>>();
        oldest.sort_by_key(|(_, last_access)| *last_access);
        for (token, _) in oldest.into_iter().take(remove_count) {
            self.entries.remove(&token);
        }
        self.last_cleanup = now;
        debug!("media gateway: evicted {remove_count} backend token(s) to enforce registry limit");
    }
}

pub(super) fn media_source_registry() -> &'static Mutex<MediaSourceRegistry> {
    MEDIA_SOURCE_REGISTRY.get_or_init(|| Mutex::new(MediaSourceRegistry::new()))
}

pub(super) fn register_media_source(backend: Arc<dyn MediaSourceBackend>) -> Option<String> {
    let token = uuid::Uuid::now_v7().to_string();
    media_source_registry().lock().ok()?.insert(token.clone(), backend);
    Some(token)
}

pub(super) fn remove_media_sources(source_ids: impl IntoIterator<Item = String>) {
    let removed_backends = {
        let Ok(mut sources) = media_source_registry().lock() else {
            return;
        };
        source_ids
            .into_iter()
            .filter_map(|source_id| sources.remove(&source_id))
            .collect::<Vec<_>>()
    };
    for backend in &removed_backends {
        backend.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::tests::TestBackend;

    #[test]
    fn backend_registry_reuses_origin_and_removes_idle_entries() {
        let mut registry = MediaSourceRegistry::new();
        registry.insert("token-a".to_string(), Arc::new(TestBackend::new("https://example.test/a.mp4")));

        assert_eq!(
            registry
                .find_token_matching(|backend| backend.origin() == "https://example.test/a.mp4")
                .as_deref(),
            Some("token-a")
        );
        assert_eq!(registry.get("token-a").unwrap().label(), "test");

        let now = Instant::now();
        registry.entries.get_mut("token-a").unwrap().last_access = now - MEDIA_SOURCE_IDLE_TIMEOUT - Duration::from_secs(1);
        registry.cleanup_idle(now);
        assert!(registry.get("token-a").is_none());
    }
}
