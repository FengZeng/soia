use super::MediaSourceBackend;
use log::debug;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const MEDIA_SOURCE_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const MEDIA_SOURCE_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
const MEDIA_SOURCE_MAX_ENTRIES: usize = 8192;
const MEDIA_SOURCE_TARGET_ENTRIES: usize = 6144;

static MEDIA_SOURCE_REGISTRY: OnceLock<Mutex<MediaSourceRegistry>> =
    OnceLock::new();

type HlsKey = (uuid::Uuid, String);

enum SourceOwner {
    Loopback,
    Playlist(Arc<HlsKey>),
    CastLease,
}

struct MediaSourceEntry {
    backend: Arc<dyn MediaSourceBackend>,
    last_access: Instant,
    owner: SourceOwner,
}

impl MediaSourceEntry {
    fn can_evict(&self) -> bool {
        // A lease retains its URLs until revoke/purge, even between range requests.
        // Playback activation and in-flight requests also hold the backend directly.
        !matches!(self.owner, SourceOwner::CastLease) && Arc::strong_count(&self.backend) == 1
    }
}

pub(super) struct MediaSourceRegistry {
    entries: HashMap<String, MediaSourceEntry>,
    playlist_tokens: HashMap<Arc<HlsKey>, String>,
    evicted: Vec<Arc<dyn MediaSourceBackend>>,
    last_cleanup: Instant,
}

impl MediaSourceRegistry {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            entries: HashMap::new(),
            playlist_tokens: HashMap::new(),
            evicted: Vec::new(),
            last_cleanup: now,
        }
    }

    pub(super) fn insert(&mut self, token: String, backend: Arc<dyn MediaSourceBackend>) -> bool {
        self.insert_owned(token, backend, SourceOwner::Loopback)
    }

    fn insert_owned(
        &mut self,
        token: String,
        backend: Arc<dyn MediaSourceBackend>,
        owner: SourceOwner,
    ) -> bool {
        let now = Instant::now();
        self.cleanup_if_due(now);
        if self.entries.contains_key(&token) || !self.make_room(now) {
            return false;
        }
        if let SourceOwner::Playlist(key) = &owner {
            self.playlist_tokens.insert(key.clone(), token.clone());
        }
        self.entries.insert(token, MediaSourceEntry { backend, last_access: now, owner });
        true
    }

    fn register(&mut self, backend: Arc<dyn MediaSourceBackend>, owner: SourceOwner) -> Option<String> {
        let token = uuid::Uuid::now_v7().to_string();
        self.insert_owned(token.clone(), backend, owner).then_some(token)
    }

    // Keep all tracks pinned during insertion. A failed second track must not leave the first registered.
    pub(super) fn register_loopback_tracks(&mut self, tracks: &[Arc<dyn MediaSourceBackend>]) -> Option<Vec<String>> {
        let mut tokens: Vec<String> = Vec::with_capacity(tracks.len());
        for track in tracks {
            let Some(token) = self.register(track.clone(), SourceOwner::Loopback) else {
                for token in &tokens { self.remove(token); }
                return None;
            };
            tokens.push(token);
        }
        Some(tokens)
    }

    fn register_playlist_child(&mut self, key: HlsKey, backend: Arc<dyn MediaSourceBackend>) -> Option<(String, Arc<dyn MediaSourceBackend>)> {
        self.cleanup_if_due(Instant::now());
        if let Some(token) = self.playlist_tokens.get(&key) {
            let entry = self.entries.get_mut(token)?;
            entry.last_access = Instant::now();
            return Some((token.clone(), entry.backend.clone()));
        }
        let token = self.register(backend.clone(), SourceOwner::Playlist(Arc::new(key)))?;
        Some((token, backend))
    }

    pub(super) fn get(&mut self, token: &str) -> Option<Arc<dyn MediaSourceBackend>> {
        let now = Instant::now();
        self.cleanup_if_due(now);
        let entry = self.entries.get_mut(token)?;
        entry.last_access = now;
        Some(entry.backend.clone())
    }

    pub(super) fn get_loopback(&mut self, token: &str) -> Option<Arc<dyn MediaSourceBackend>> {
        if matches!(self.entries.get(token)?.owner, SourceOwner::CastLease) {
            return None;
        }
        self.get(token)
    }

    pub(super) fn remove(&mut self, token: &str) -> Option<Arc<dyn MediaSourceBackend>> {
        let entry = self.entries.remove(token)?;
        if let SourceOwner::Playlist(key) = entry.owner {
            self.playlist_tokens.remove(&key);
        }
        Some(entry.backend)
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
        if now.duration_since(self.last_cleanup) < MEDIA_SOURCE_CLEANUP_INTERVAL {
            return;
        }
        self.cleanup_idle(now);
    }

    // Only walk the current playlist graph at cleanup time. A playing master
    // can reference variants, keys and segments which have no open GET yet.
    fn eviction_candidates(&self) -> impl Iterator<Item = (&String, &MediaSourceEntry)> {
        let mut protected = HashSet::new();
        let mut pending = Vec::new();
        // Capture all in-flight pins before reading the published child lists.
        // A concurrent refresh publishes its list before dropping those pins.
        for (token, entry) in &self.entries {
            if !entry.can_evict() {
                protected.insert(token.as_str());
                pending.push(&entry.backend);
            }
        }
        while let Some(backend) = pending.pop() {
            for child in backend.playlist_children() {
                let Some((token, entry)) = self.entries.get_key_value(&child) else { continue; };
                if protected.insert(token.as_str()) {
                    pending.push(&entry.backend);
                }
            }
        }
        self.entries.iter().filter(move |(token, _)| !protected.contains(token.as_str()))
    }

    fn cleanup_idle(&mut self, now: Instant) {
        let idle = self.eviction_candidates()
            .filter(|(_, entry)| now.duration_since(entry.last_access) > MEDIA_SOURCE_IDLE_TIMEOUT)
            .map(|(token, _)| token.clone())
            .collect::<Vec<_>>();
        let removed = idle.len();
        self.evict(idle);
        self.last_cleanup = now;
        if removed > 0 {
            debug!("cleaned up {removed} idle backend token(s)");
        }
    }

    fn evict(&mut self, tokens: impl IntoIterator<Item = String>) {
        for token in tokens {
            if let Some(backend) = self.remove(&token) {
                self.evicted.push(backend);
            }
        }
    }

    fn make_room(&mut self, now: Instant) -> bool {
        if self.entries.len() < MEDIA_SOURCE_MAX_ENTRIES {
            return true;
        }
        let mut oldest = self.eviction_candidates()
            .map(|(token, entry)| (token.clone(), entry.last_access))
            .collect::<Vec<_>>();
        // Never return a token that was immediately evicted or displace a live source.
        if oldest.is_empty() {
            return false;
        }
        let remove_count = (self.entries.len() + 1 - MEDIA_SOURCE_TARGET_ENTRIES).min(oldest.len());
        oldest.sort_by_key(|(_, last_access)| *last_access);
        self.evict(oldest.into_iter().take(remove_count).map(|(token, _)| token));
        self.last_cleanup = now;
        debug!("evicted {remove_count} backend token(s) to enforce registry limit");
        true
    }
}

pub(super) fn media_source_registry() -> &'static Mutex<MediaSourceRegistry> {
    MEDIA_SOURCE_REGISTRY.get_or_init(|| Mutex::new(MediaSourceRegistry::new()))
}

/// Dropping an evicted SMB backend can close a network file synchronously.
/// Release the registry lock before dropping the last reference.
pub(super) fn with_media_sources<T>(
    operation: impl FnOnce(&mut MediaSourceRegistry) -> Option<T>,
) -> Option<T> {
    let mut sources = media_source_registry().lock().ok()?;
    let result = operation(&mut sources);
    let evicted = std::mem::take(&mut sources.evicted);
    drop(sources);
    drop(evicted);
    result
}

pub(super) fn register_media_source(backend: Arc<dyn MediaSourceBackend>) -> Option<String> {
    with_media_sources(|sources| sources.register(backend, SourceOwner::Loopback))
}

pub(super) fn register_cast_media_source(backend: Arc<dyn MediaSourceBackend>) -> Option<String> {
    let token = with_media_sources(|sources| sources.register(backend.clone(), SourceOwner::CastLease));
    if token.is_none() {
        backend.shutdown();
    }
    token
}

pub(super) fn register_loopback_hls_source(
    parent_id: uuid::Uuid,
    resource_key: String,
    backend: Arc<dyn MediaSourceBackend>,
) -> Option<(String, Arc<dyn MediaSourceBackend>)> {
    with_media_sources(|sources| sources.register_playlist_child((parent_id, resource_key), backend))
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
pub(super) fn simulate_registry_pressure(urls: &[&str]) {
    use super::tests::TestBackend;

    // Exercise capacity eviction on the real playlist graph without evicting
    // sources used by other tests. Cloning its Arcs would pin every child.
    let tokens: HashSet<_> = urls.iter().map(|url| url.split_once("/stream/").unwrap().1).collect();
    let mut full = MediaSourceRegistry::new();
    for i in tokens.len()..MEDIA_SOURCE_MAX_ENTRIES {
        assert!(full.insert(i.to_string(), Arc::new(TestBackend::new("other"))));
    }
    let survived = with_media_sources(|registry| {
        if !tokens.iter().all(|token| registry.entries.contains_key(*token)) {
            return None;
        }
        for &token in &tokens {
            let (id, entry) = registry.entries.remove_entry(token).unwrap();
            full.entries.insert(id, entry);
        }
        full.make_room(Instant::now());
        for &token in &tokens {
            if let Some((id, entry)) = full.entries.remove_entry(token) {
                registry.entries.insert(id, entry);
            }
        }
        Some(tokens.iter().all(|token| registry.entries.contains_key(*token)))
    });
    assert_eq!(survived, Some(true), "active HLS resources lost under registry pressure");
}

#[cfg(test)]
pub(super) fn simulate_idle_cleanup(urls: &[&str]) {
    // Age just the fixture's entries. Other tests share the process-wide registry.
    with_media_sources(|registry| {
        let now = Instant::now();
        for url in urls {
            let token = url.split_once("/stream/").unwrap().1;
            registry.entries.get_mut(token).unwrap().last_access =
                now - MEDIA_SOURCE_IDLE_TIMEOUT - Duration::from_secs(1);
        }
        registry.cleanup_idle(now);
        Some(())
    }).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::tests::TestBackend;

    #[test]
    fn playback_and_in_flight_backends_survive_pressure_until_released() {
        let mut registry = MediaSourceRegistry::new();
        registry.insert("playing".into(), Arc::new(TestBackend::new("playing")));
        let active = registry.get("playing").unwrap();
        for i in 0..MEDIA_SOURCE_MAX_ENTRIES {
            registry.insert(i.to_string(), Arc::new(TestBackend::new("other")));
        }
        assert!(Arc::ptr_eq(&active, &registry.get("playing").unwrap()));
        let later = Instant::now() + MEDIA_SOURCE_IDLE_TIMEOUT + Duration::from_secs(1);
        registry.cleanup_idle(later);
        assert!(registry.entries.contains_key("playing"));
        drop(active);
        registry.cleanup_idle(later);
        assert!(registry.entries.is_empty());
    }

    #[test]
    fn active_master_protects_nested_playlist_key_and_segment_under_pressure() {
        let mut registry = MediaSourceRegistry::new();
        for (token, children) in [
            ("master", &["variant"][..]), ("variant", &["key", "segment"][..]),
            ("key", &[]), ("segment", &[]),
        ] {
            let mut source = TestBackend::new(token);
            source.children = children.iter().map(|s| s.to_string()).collect();
            assert!(registry.insert(token.into(), Arc::new(source)));
        }
        let active = registry.get_loopback("master").unwrap();
        for i in 0..MEDIA_SOURCE_MAX_ENTRIES {
            assert!(registry.insert(i.to_string(), Arc::new(TestBackend::new("other"))));
        }
        let later = Instant::now() + MEDIA_SOURCE_IDLE_TIMEOUT + Duration::from_secs(1);
        registry.cleanup_idle(later);
        for token in ["master", "variant", "key", "segment"] {
            assert!(registry.entries.contains_key(token), "lost {token}");
        }
        drop(active);
        registry.cleanup_idle(later);
        assert!(registry.entries.is_empty());
    }

    #[test]
    fn lease_owned_primary_and_children_survive_loopback_pressure_and_idle_cleanup() {
        let mut registry = MediaSourceRegistry::new();
        let ids = ["primary", "segment"].map(|name| {
            registry.register(Arc::new(TestBackend::new(name)), SourceOwner::CastLease).unwrap()
        });
        for i in 0..MEDIA_SOURCE_MAX_ENTRIES {
            assert!(registry.insert(i.to_string(), Arc::new(TestBackend::new("loopback"))));
        }
        assert!(registry.entries.len() <= MEDIA_SOURCE_MAX_ENTRIES);
        registry.cleanup_idle(Instant::now() + MEDIA_SOURCE_IDLE_TIMEOUT + Duration::from_secs(1));
        assert_eq!(registry.entries.len(), 2);
        for id in ids {
            assert!(registry.get_loopback(&id).is_none());
            assert!(registry.get(&id).is_some());
            assert!(registry.remove(&id).is_some());
            assert!(registry.get(&id).is_none());
        }
    }

    #[test]
    fn split_registration_rolls_back_when_only_one_slot_is_free() {
        let mut registry = MediaSourceRegistry::new();
        for i in 0..MEDIA_SOURCE_MAX_ENTRIES - 1 {
            assert!(registry.insert_owned(
                i.to_string(), Arc::new(TestBackend::new("protected")), SourceOwner::CastLease,
            ));
        }
        let tracks: Vec<Arc<dyn MediaSourceBackend>> = vec![
            Arc::new(TestBackend::new("video")), Arc::new(TestBackend::new("audio")),
        ];
        assert!(registry.register_loopback_tracks(&tracks).is_none());
        assert_eq!(registry.entries.len(), MEDIA_SOURCE_MAX_ENTRIES - 1);
        registry.remove("0");
        let tokens = registry.register_loopback_tracks(&tracks).unwrap();
        assert_eq!(tokens.len(), 2);
        for (token, track) in tokens.iter().zip(&tracks) {
            assert!(Arc::ptr_eq(&registry.get_loopback(token).unwrap(), track));
        }
    }

    #[test]
    fn full_registry_rejects_new_sources_instead_of_evicting_a_live_lease() {
        let mut registry = MediaSourceRegistry::new();
        for i in 0..MEDIA_SOURCE_MAX_ENTRIES {
            assert!(registry.insert_owned(
                i.to_string(), Arc::new(TestBackend::new("protected")), SourceOwner::CastLease,
            ));
        }
        assert!(registry.register(Arc::new(TestBackend::new("new")), SourceOwner::Loopback).is_none());
        assert_eq!(registry.entries.len(), MEDIA_SOURCE_MAX_ENTRIES);
        assert!(registry.remove("0").is_some());
        assert!(registry.register(Arc::new(TestBackend::new("new")), SourceOwner::Loopback).is_some());
    }

    #[test]
    fn playlist_index_is_pruned_on_both_eviction_paths() {
        let mut registry = MediaSourceRegistry::new();
        let key = (uuid::Uuid::new_v4(), "segment".to_owned());
        let backend = || Arc::new(TestBackend::new("segment"));
        let (token, _) = registry.register_playlist_child(key.clone(), backend()).unwrap();
        for i in 0..MEDIA_SOURCE_MAX_ENTRIES {
            registry.insert(i.to_string(), backend());
        }
        assert!(registry.playlist_tokens.is_empty());
        let (replacement, _) = registry.register_playlist_child(key, backend()).unwrap();
        assert_ne!(replacement, token);
        registry.cleanup_idle(Instant::now() + MEDIA_SOURCE_IDLE_TIMEOUT + Duration::from_secs(1));
        assert!(registry.playlist_tokens.is_empty());
    }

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
