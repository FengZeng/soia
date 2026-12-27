//! Local, opaque URLs for readers such as the player and the disc probe.
//! Registering a source neither activates playback metrics nor grants LAN access.
use super::backends::{HttpMediaSourceBackend, SmbMediaSourceBackend};
use super::http::{is_https_url, parse_http_url};
use super::listener::LOOPBACK_MEDIA_BASE_URL;
use super::registry::{register_media_source, with_media_sources, MediaSourceRegistry};
use super::smb::smb_media_origin;
use super::{HttpSourceOptions, MediaSourceBackend};
use crate::logging::safe_origin;
use log::{debug, info};
use std::sync::Arc;
use url::Url;

pub(crate) fn create_loopback_media_urls(
    streams: &[crate::ytdlp::ResolvedStream],
    retry: Option<&crate::ytdlp::resolver::Retry>,
) -> Option<Vec<String>> {
    let public_only = retry.is_some_and(|retry| retry.is_remote());
    let youtube_vod = retry.and_then(|retry| retry.youtube_attempt()).is_some();
    let mut tracks: Vec<Arc<dyn MediaSourceBackend>> = Vec::with_capacity(streams.len());
    for stream in streams {
        let options = HttpSourceOptions {
            headers: stream.headers.clone(), public_only, resolver_track: stream.resolver_track.clone(),
            available_at: stream.available_at, ..Default::default()
        };
        let backend = HttpMediaSourceBackend::new(parse_http_url(&stream.url)?, options)
            .with_audio_fallbacks(&stream.audio_fallbacks);
        let backend = if youtube_vod { backend.with_youtube_vod() } else { backend };
        tracks.push(Arc::new(backend));
    }
    let base = LOOPBACK_MEDIA_BASE_URL.get()?;
    let tokens = with_media_sources(|registry| registry.register_loopback_tracks(&tracks))?;
    if !public_only {
        for stream in streams {
            info!("rewrote resolved stream origin={}", safe_origin(&stream.url));
        }
    }
    Some(tokens.into_iter().map(|token| format!("{base}/stream/{token}")).collect())
}

pub(crate) fn create_loopback_https_media_url(url: &str) -> Option<String> {
    if !is_https_url(url) {
        return None;
    }
    create_loopback_http_media_url(url)
}

pub(crate) fn create_loopback_http_media_url(url: &str) -> Option<String> {
    create_loopback_http_media_url_with_options(url, HttpSourceOptions::default())
}

pub(crate) fn create_loopback_http_media_url_with_options(
    url: &str,
    options: HttpSourceOptions,
) -> Option<String> {
    let backend = HttpMediaSourceBackend::new(parse_http_url(url)?, options);
    let proxied = create_loopback_media_url_for_source(Arc::new(backend))?;
    info!("rewrote HTTP stream origin={}", safe_origin(url));
    Some(proxied)
}

// A matching player URL shares the open file and its meter. Short-lived readers
// such as thumbnail jobs must own their reader independently of this token.
pub(crate) fn create_loopback_smb_media_url(open_url: &str) -> Option<String> {
    let origin = smb_media_origin(open_url)?;
    let base = LOOPBACK_MEDIA_BASE_URL.get()?;
    let token = with_media_sources(|registry| register_loopback_smb_source(registry, origin, open_url))?;
    Some(format!("{base}/stream/{token}"))
}

fn register_loopback_smb_source(
    registry: &mut MediaSourceRegistry,
    origin: String,
    open_url: &str,
) -> Option<String> {
    let matching_token = registry.find_token_matching(|backend| {
        backend.matches_loopback_smb_source(&origin, open_url)
    });
    if let Some(token) = matching_token {
        debug!("reused SMB backend origin={}", safe_origin(&origin));
        return Some(token);
    }
    info!("rewrote SMB stream origin={}", safe_origin(&origin));
    let token = uuid::Uuid::now_v7().to_string();
    registry.insert(
        token.clone(),
        Arc::new(SmbMediaSourceBackend::new(origin, open_url.to_string(), true)),
    ).then_some(token)
}

pub(crate) fn is_loopback_media_url(url: &str) -> bool {
    let Some(base_url) = LOOPBACK_MEDIA_BASE_URL.get() else {
        return false;
    };
    let (Ok(base), Ok(candidate)) = (Url::parse(base_url), Url::parse(url)) else {
        return false;
    };
    base.scheme() == candidate.scheme()
        && base.host_str() == candidate.host_str()
        && base.port_or_known_default() == candidate.port_or_known_default()
        && candidate.path().starts_with("/stream/")
}

pub(super) fn create_loopback_media_url_for_source(backend: Arc<dyn MediaSourceBackend>) -> Option<String> {
    let base = LOOPBACK_MEDIA_BASE_URL.get()?;
    let token = register_media_source(backend)?;
    Some(format!("{base}/stream/{token}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_smb_reuses_only_matching_credentials_and_excludes_cast_backends() {
        let origin = "smb://nas.test/share/file.mkv";
        let authenticated = "smb://fixture:secret@nas.test/share/file.mkv";
        let mut registry = MediaSourceRegistry::new();
        registry.insert(
            "cast-token".to_string(),
            Arc::new(SmbMediaSourceBackend::new(
                origin.to_string(),
                authenticated.to_string(),
                false,
            )),
        );

        let mut tokens = std::collections::HashSet::new();
        for open_url in [
            authenticated,
            origin,
            "smb://fixture:new-secret@nas.test/share/file.mkv",
            "smb://other:secret@nas.test/share/file.mkv",
            "smb://fixture:@nas.test/share/file.mkv",
        ] {
            let safe_origin = smb_media_origin(open_url).unwrap();
            assert_eq!(safe_origin, origin);
            let token = register_loopback_smb_source(&mut registry, safe_origin.clone(), open_url).unwrap();
            assert_ne!(token, "cast-token");
            assert!(tokens.insert(token.clone()));
            assert_eq!(registry.get(&token).unwrap().origin(), origin);
            assert_eq!(
                register_loopback_smb_source(&mut registry, safe_origin, open_url).unwrap(),
                token,
            );
        }
        for token in tokens {
            assert!(registry.get(&token).is_some());
        }
    }
}
