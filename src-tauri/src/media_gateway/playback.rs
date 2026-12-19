//! Translate mpv URLs into active download meters. Only playback activation
//! selects sources for the UI. Reading a source alone does not select it.
use super::registry::media_source_registry;
use super::{is_loopback_media_url, DownloadSpeedMeter, DownloadSpeedMeterHandle, MediaSourceBackend};
use std::sync::{Arc, Mutex, OnceLock};
use url::Url;

static ACTIVE_MEDIA_SOURCES: OnceLock<Mutex<Option<Vec<Arc<dyn MediaSourceBackend>>>>> =
    OnceLock::new();

pub(crate) fn network_disc_device(url: &str) -> Option<(&'static str, &str)> {
    [("dvd://longest/", "soia-dvd"), ("bluray://longest/", "soia-bluray")]
        .into_iter()
        .find_map(|(prefix, protocol)| {
            let device_url = url.strip_prefix(prefix)?;
            is_loopback_media_url(device_url).then_some((protocol, device_url))
        })
}

fn media_sources_for_playback_url(url: &str) -> Vec<Arc<dyn MediaSourceBackend>> {
    let urls = if url.starts_with("edl://") {
        edl_stream_urls(url)
    } else if let Some((_, device_url)) = network_disc_device(url) {
        vec![device_url]
    } else {
        vec![url]
    };
    urls.into_iter()
        .filter_map(media_source_for_loopback_url)
        .fold(Vec::new(), |mut backends, backend| {
            if !backends.iter().any(|existing| Arc::ptr_eq(existing, &backend)) {
                backends.push(backend);
            }
            backends
        })
}

fn media_source_for_loopback_url(url: &str) -> Option<Arc<dyn MediaSourceBackend>> {
    let target = Url::parse(url).ok()?.path().to_string();
    let token = target.strip_prefix("/stream/")?.trim();
    (!token.is_empty()).then(|| media_source_registry().lock().ok()?.get(token))?
}

fn edl_stream_urls(value: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut rest = value.strip_prefix("edl://").unwrap_or(value);
    while let Some(marker_start) = rest.find('%') {
        rest = &rest[marker_start + 1..];
        let Some(length_end) = rest.find('%') else {
            break;
        };
        let Ok(length) = rest[..length_end].parse::<usize>() else {
            continue;
        };
        rest = &rest[length_end + 1..];
        if rest.len() < length {
            break;
        }
        let (url, remaining) = rest.split_at(length);
        urls.push(url);
        rest = remaining;
    }
    urls
}

pub(crate) struct DownloadSpeedActivation {
    previous_backends: Option<Vec<Arc<dyn MediaSourceBackend>>>,
    previous_meters: Vec<(DownloadSpeedMeterHandle, DownloadSpeedMeter)>,
    committed: bool,
}

impl DownloadSpeedActivation {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DownloadSpeedActivation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (meter, previous_meter) in self.previous_meters.drain(..) {
            if let Ok(mut current_meter) = meter.lock() {
                *current_meter = previous_meter;
            }
        }
        if let Ok(mut active_backends) = ACTIVE_MEDIA_SOURCES
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *active_backends = self.previous_backends.take();
        }
    }
}

pub(crate) struct DownloadSpeedGeneration {
    previous_meters: Vec<(DownloadSpeedMeterHandle, DownloadSpeedMeter)>,
    committed: bool,
}

impl DownloadSpeedGeneration {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DownloadSpeedGeneration {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (meter, previous_meter) in self.previous_meters.drain(..) {
            if let Ok(mut current_meter) = meter.lock() {
                *current_meter = previous_meter;
            }
        }
    }
}

pub(crate) fn download_speed_bps() -> f64 {
    ACTIVE_MEDIA_SOURCES
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|backends| backends.as_ref().cloned())
        .map(|backends| {
            backends
                .iter()
                .filter_map(|backend| {
                    backend
                        .download_speed_meter()
                        .lock()
                        .ok()
                        .map(|meter| meter.speed_bps())
                })
                .sum()
        })
        .unwrap_or(0.0)
}

pub(crate) fn begin_download_speed_activation(url: &str) -> DownloadSpeedActivation {
    let backends = media_sources_for_playback_url(url);
    let previous_meters = backends
        .iter()
        .filter_map(|backend| {
            let meter = backend.download_speed_meter().clone();
            let previous_meter = meter.lock().ok().map(|mut current_meter| {
                let previous_meter = current_meter.clone();
                current_meter.begin_generation();
                previous_meter
            });
            previous_meter.map(|previous_meter| (meter, previous_meter))
        })
        .collect();
    let previous_backends = ACTIVE_MEDIA_SOURCES
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|mut active_backends| {
            std::mem::replace(&mut *active_backends, (!backends.is_empty()).then_some(backends))
        });
    DownloadSpeedActivation {
        previous_backends,
        previous_meters,
        committed: false,
    }
}

pub(crate) fn begin_download_speed_generation() -> Option<DownloadSpeedGeneration> {
    let backends = ACTIVE_MEDIA_SOURCES
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|backends| backends.as_ref().cloned())?;
    let previous_meters = backends
        .iter()
        .filter_map(|backend| {
            let meter = backend.download_speed_meter().clone();
            let previous_meter = meter.lock().ok().map(|mut current_meter| {
                let previous_meter = current_meter.clone();
                current_meter.begin_generation();
                previous_meter
            });
            previous_meter.map(|previous_meter| (meter, previous_meter))
        })
        .collect::<Vec<_>>();
    if previous_meters.is_empty() {
        return None;
    }
    Some(DownloadSpeedGeneration {
        previous_meters,
        committed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::listener::LOOPBACK_MEDIA_BASE_URL;
    use crate::media_gateway::registry::remove_media_sources;
    use crate::media_gateway::{
        create_loopback_http_media_url_with_options, create_loopback_smb_media_url,
        HttpSourceOptions,
    };

    #[test]
    fn registering_other_loopback_sources_keeps_the_active_playback_meter() {
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let player = create_loopback_smb_media_url("smb://nas.test/video/playing.mkv").unwrap();
        let active = media_source_for_loopback_url(&player).unwrap();
        let _activation = begin_download_speed_activation(&player);

        let smb = create_loopback_smb_media_url("smb://nas.test/video/other.mkv").unwrap();
        let webdav = create_loopback_http_media_url_with_options(
            "https://nas.test/dav/other.mkv",
            HttpSourceOptions {
                basic_auth: Some(("fixture".to_owned(), "secret".to_owned())),
                ..Default::default()
            },
        ).unwrap();
        for url in [&smb, &webdav] {
            let other = media_source_for_loopback_url(url).unwrap();
            assert!(!Arc::ptr_eq(active.download_speed_meter(), other.download_speed_meter()));
        }

        let generation = begin_download_speed_generation().unwrap();
        assert_eq!(generation.previous_meters.len(), 1);
        assert!(Arc::ptr_eq(&generation.previous_meters[0].0, active.download_speed_meter()));

        remove_media_sources([player, smb, webdav].map(|url| {
            Url::parse(&url).unwrap().path().strip_prefix("/stream/").unwrap().to_owned()
        }));
    }

    #[test]
    fn edl_stream_urls_extracts_each_embedded_proxy_url() {
        let video = "http://127.0.0.1:31000/stream/video-token";
        let audio = "http://127.0.0.1:31000/stream/audio-token";
        let edl = format!(
            "edl://!new_stream;%{}%{};!new_stream;%{}%{}",
            video.len(),
            video,
            audio.len(),
            audio,
        );

        assert_eq!(edl_stream_urls(&edl), vec![video, audio]);
    }
}
