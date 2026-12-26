//! Only the current page's validated /extract candidates are retained. A media
//! rejection invalidates the whole batch, including the server cache on next use.
use super::{client::{Connection, ResponseMeta}, selection::Media, Server};
use super::super::YtdlpFormatSettings;
use std::{sync::{Arc, Mutex}, time::{Duration, Instant}};

pub(super) struct PageKey {
    pub server: Server,
    pub page: String,
}

impl PageKey {
    fn matches(&self, server: &Server, page: &str) -> bool {
        self.server == *server && self.page == page
    }
}

pub(super) struct Origin {
    pub key: Arc<PageKey>,
    pub revision: u64,
    pub meta: ResponseMeta,
}

pub(super) struct Batch {
    pub origin: Arc<Origin>,
    pub media: Arc<Media>,
    pub client_hit: bool,
    pub bypassed_cache: bool,
}

struct Entry {
    origin: Arc<Origin>,
    until: Instant,
    media: Arc<Media>,
}

struct ActivePage {
    key: Arc<PageKey>,
    latest: u64,
}

struct Current {
    revision: u64,
    entry: Option<Entry>,
    // Track the latest validated batch while a request or reader still holds the key.
    active: Vec<ActivePage>,
    // Short-lived markers contain no media URLs. Bound them even if every page fails.
    rejected: Vec<(Arc<PageKey>, Instant)>,
}

static CURRENT: Mutex<Current> = Mutex::new(Current {
    revision: 0, entry: None, active: Vec::new(), rejected: Vec::new(),
});

pub(super) fn clear() {
    let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    cache.revision += 1;
    cache.entry = None;
    cache.active.clear();
    cache.rejected.clear();
}

pub(super) fn reject(origin: &Origin) -> bool {
    let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    // Retire this page's key, including requests started before the rejection.
    // A late denial must neither evict another page nor invalidate a newer batch.
    let Some(index) = cache.active.iter().position(|p|
        Arc::ptr_eq(&p.key, &origin.key) && p.latest == origin.revision
    ) else { return false; };
    cache.active.swap_remove(index);
    if cache.entry.as_ref().is_some_and(|e| e.origin.revision == origin.revision) {
        cache.entry = None;
    }
    let now = Instant::now();
    cache.rejected.retain(|(_, until)| *until > now);
    if cache.rejected.len() >= 16 { cache.rejected.remove(0); }
    cache.rejected.push((origin.key.clone(), now + Duration::from_secs(180)));
    true
}

pub(super) async fn extract(
    server: &Server, page: &str, format: &YtdlpFormatSettings, cast: bool, refresh: bool,
) -> Result<Batch, String> {
    let (key, revision, bypassed_cache) = {
        let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        cache.rejected.retain(|(_, until)| *until > now);
        let rejected = cache.rejected.iter().any(|(key, _)| key.matches(server, page));
        if !refresh && !rejected {
            if let Some(hit) = &cache.entry {
                if hit.origin.key.matches(server, page) && hit.until > now {
                    log::info!("Reusing resolved media backend=yt-resolver cache=client cast={cast} request_id={}",
                        hit.origin.meta.request_id);
                    return Ok(Batch {
                        origin: hit.origin.clone(), media: hit.media.clone(), client_hit: true, bypassed_cache: false,
                    });
                }
            }
        }
        // Only the last requested page can populate the single media entry.
        cache.revision += 1;
        cache.entry = None;
        cache.active.retain(|p| Arc::strong_count(&p.key) > 1);
        let key = if let Some(active) = cache.active.iter().find(|p| p.key.matches(server, page)) {
            active.key.clone()
        } else {
            let key = Arc::new(PageKey { server: server.clone(), page: page.to_owned() });
            cache.active.push(ActivePage { key: key.clone(), latest: 0 });
            key
        };
        (key, cache.revision, refresh || rejected)
    };
    if bypassed_cache {
        log::info!("Resolving media backend=yt-resolver refresh=true cache=bypass batch={revision}");
    }
    let connection = Connection::open(server).await?;
    let (mut data, meta) = connection.media(page, format, cast, bypassed_cache).await?;
    data.validate().await?;
    let media = Arc::new(data);
    let origin = Arc::new(Origin { key, revision, meta });
    let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    // A rejection or settings change retires the key even for in-flight requests.
    let Some(active) = cache.active.iter_mut().find(|p| Arc::ptr_eq(&p.key, &origin.key)) else {
        log::info!("Discarding invalidated media backend=yt-resolver cast={cast} batch={revision}");
        return Err("resolver:format_unavailable".into());
    };
    // Concurrent requests on a valid key may finish out of order.
    active.latest = active.latest.max(revision);
    cache.rejected.retain(|(key, _)| !key.matches(server, page));
    if cache.revision == revision {
        cache.entry = media.cache_lifetime().map(|lifetime| Entry {
            origin: origin.clone(), until: Instant::now() + lifetime, media: media.clone(),
        });
    }
    Ok(Batch { origin, media, client_hit: false, bypassed_cache })
}
