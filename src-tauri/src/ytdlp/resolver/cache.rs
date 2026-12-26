//! Keep the current page's validated /extract candidates in memory. Never retain a
//! selected combination: the next reader might have a different codec or height preference.
use super::{client::Connection, selection::Media, Server};
use super::super::YtdlpFormatSettings;
use std::{sync::{Arc, Mutex}, time::Instant};

struct Entry {
    server: Server,
    page: String,
    until: Instant,
    media: Arc<Media>,
}

struct Current {
    revision: u64,
    entry: Option<Entry>,
}

static CURRENT: Mutex<Current> = Mutex::new(Current { revision: 0, entry: None });

pub(super) fn clear() {
    let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    cache.revision += 1;
    cache.entry = None;
}

pub(super) async fn extract(
    server: &Server, page: &str, format: &YtdlpFormatSettings, cast: bool, refresh: bool,
) -> Result<Arc<Media>, String> {
    let revision = {
        let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if !refresh {
            if let Some(hit) = &cache.entry {
                if hit.server == *server && hit.page == page && hit.until > Instant::now() {
                    log::info!("Reusing resolved media backend=yt-resolver cache=client cast={cast}");
                    return Ok(hit.media.clone());
                }
            }
        }
        // An older response cannot resurrect a rejected link after refresh or a server change.
        cache.revision += 1;
        cache.entry = None;
        cache.revision
    };
    let connection = Connection::open(server).await?;
    let mut data = connection.media(page, format, cast, refresh).await?;
    data.validate().await?;
    let media = Arc::new(data);
    if let Some(lifetime) = media.cache_lifetime() {
        let mut cache = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if cache.revision == revision {
            cache.entry = Some(Entry {
                server: server.clone(), page: page.to_owned(),
                until: Instant::now() + lifetime, media: media.clone(),
            });
        }
    }
    Ok(media)
}
