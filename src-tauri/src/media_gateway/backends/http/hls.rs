use super::{HttpMediaSourceBackend, MediaSourceBackend};
use crate::hls::ParsedPlaylistMetadata;
use crate::media_gateway::cast::cast_media_leases;
use crate::media_gateway::http::request::CredentialsStripped;
use crate::media_gateway::http::stream::read_http_chunk;
use crate::media_gateway::http::{content_type, has_userinfo};
use crate::media_gateway::lease::ResourceRegistration;
use crate::media_gateway::listener::LOOPBACK_MEDIA_BASE_URL;
use crate::media_gateway::metrics::DownloadSpeedRecorder;
use crate::media_gateway::range::{is_identity_content_encoding, parse_content_range};
use crate::media_gateway::registry::{
    register_cast_media_source, register_loopback_hls_source, remove_media_sources,
};
use reqwest::{header::CONTENT_RANGE, Response, StatusCode};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use url::Url;

pub(super) struct PlaylistBase {
    url: Url,
    forward_credentials: bool,
    pub(super) range_total: Option<u64>,
}

fn has_playlist_metadata(remote_url: &Url, response: &Response) -> bool {
    let has_playlist_extension = |url: &Url| url.path().rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("m3u8"));
    if has_playlist_extension(remote_url) || has_playlist_extension(response.url()) {
        return true;
    }
    let content_type = content_type(response);
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    matches!(mime.to_ascii_lowercase().as_str(),
        "application/vnd.apple.mpegurl" | "application/x-mpegurl" | "application/mpegurl"
        | "audio/mpegurl" | "audio/x-mpegurl" | "video/mpegurl" | "video/x-mpegurl"
    )
}

fn query_can_name_playlist(url: &Url) -> bool {
    url.query().is_some_and(|query| query.as_bytes().windows(5).any(|word| word.eq_ignore_ascii_case(b".m3u8")))
}

// Query strings may name a playlist or simply link to one from a binary stream.
// Inspect only its first line (at most nine bytes), retaining whole transport
// chunks for either the playlist parser or the original byte stream. While the
// prefix is ambiguous the upstream read timeout still applies. A slow read
// alone cannot tell us whether the bytes following "#EX" will be "TM3U".
async fn probe_playlist_header(
    response: &mut Response,
    recorder: &DownloadSpeedRecorder,
    prefix: &mut Vec<u8>,
) -> Result<bool, String> {
    const HEADERS: [&[u8]; 2] = [b"#EXTM3U\n", b"#EXTM3U\r\n"];
    while let Some(chunk) = read_http_chunk(response, recorder).await? {
        prefix.extend_from_slice(&chunk);
        if HEADERS.iter().any(|header| prefix.starts_with(header)) {
            return Ok(true);
        }
        if !HEADERS.iter().any(|header| header.starts_with(prefix)) {
            return Ok(false);
        }
    }
    Ok(false)
}

pub(super) async fn playlist_base(
    remote_url: &Url,
    response: &mut Response,
    head: bool,
    recorder: &DownloadSpeedRecorder,
    prefix: &mut Vec<u8>,
) -> Result<Option<PlaylistBase>, String> {
    if !is_identity_content_encoding(response.headers()) {
        return Ok(None);
    }
    // A fragment cannot describe the playlist window, even on a .m3u8 path.
    let range_total = match response.status() {
        StatusCode::OK => None,
        StatusCode::PARTIAL_CONTENT => {
            let range = response.headers().get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range);
            match range {
                Some((0, end, total)) if end + 1 == total => Some(total),
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    let is_playlist = has_playlist_metadata(remote_url, response)
        || ((query_can_name_playlist(remote_url) || query_can_name_playlist(response.url()))
            && (head || probe_playlist_header(response, recorder, prefix).await?));
    Ok(is_playlist.then(|| PlaylistBase {
        url: response.url().clone(),
        forward_credentials: response.extensions().get::<CredentialsStripped>().is_none(),
        range_total,
    }))
}

pub(super) struct LoopbackPlaylist {
    id: uuid::Uuid,
    children: Mutex<Vec<String>>,
}

impl LoopbackPlaylist {
    pub(super) fn children(&self) -> Vec<String> {
        self.children.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

// Keep both the previous window and the prepared children alive during the
// downstream write. Dropping a cancelled or failed response leaves the old
// window untouched and lets normal cleanup reclaim unused registrations.
pub(super) struct PreparedPlaylist<'a> {
    pub(super) body: String,
    playlist: Option<&'a LoopbackPlaylist>,
    pending: HashMap<String, Arc<dyn MediaSourceBackend>>,
}

impl PreparedPlaylist<'_> {
    pub(super) fn publish(self) {
        if let Some(playlist) = self.playlist {
            let children = self.pending.keys().cloned().collect();
            *playlist.children.lock().unwrap_or_else(|p| p.into_inner()) = children;
        }
    }
}

pub(super) fn rewrite_playlist_for_endpoint<'a>(
    backend: &'a HttpMediaSourceBackend,
    base: &PlaylistBase,
    text: &str,
) -> Result<PreparedPlaylist<'a>, String> {
    let mut pending = HashMap::new();
    let mut metadata = ParsedPlaylistMetadata::default();
    let lines = text.lines()
        .map(|line| {
            metadata.observe_tag(line.trim().trim_start_matches('\u{feff}'));
            rewrite_playlist_line(line, |uri| {
                Ok(rewrite_playlist_url(backend, base, uri, &mut pending)?
                    .unwrap_or_else(|| uri.to_string()))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(live) = metadata.live_status() {
        // A finished alternate track must not turn an ongoing stream into a recording.
        let mut status = backend.hls_live.lock().unwrap_or_else(|p| p.into_inner());
        *status = Some(live || *status == Some(true));
    }
    Ok(PreparedPlaylist {
        body: lines.join("\n"),
        playlist: backend.loopback_playlist.get(),
        pending,
    })
}

fn rewrite_playlist_line(
    line: &str,
    mut rewrite: impl FnMut(&str) -> Result<String, String>,
) -> Result<String, String> {
    if line.trim().is_empty() {
        return Ok(line.to_string());
    }
    if !line.starts_with('#') {
        return rewrite(line);
    }

    let mut rewritten = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(index) = rest.find("URI=\"") {
        let (before, after_prefix) = rest.split_at(index);
        rewritten.push_str(before);
        rewritten.push_str("URI=\"");
        let uri_start = &after_prefix[5..];
        let Some(end) = uri_start.find('"') else {
            rewritten.push_str(uri_start);
            return Ok(rewritten);
        };
        let uri = &uri_start[..end];
        rewritten.push_str(&rewrite(uri)?);
        rest = &uri_start[end..];
    }
    rewritten.push_str(rest);
    Ok(rewritten)
}

fn rewrite_playlist_url(
    backend: &HttpMediaSourceBackend,
    base: &PlaylistBase,
    value: &str,
    pending: &mut HashMap<String, Arc<dyn MediaSourceBackend>>,
) -> Result<Option<String>, String> {
    let Ok(resolved) = Url::parse(value).or_else(|_| base.url.join(value)) else {
        return Ok(None);
    };
    if backend.upstream.public_only && crate::ytdlp::resolver::client::public_host(resolved.as_str()).is_none() {
        return Err("invalid resolver HLS target".into());
    }
    if !matches!(resolved.scheme(), "http" | "https") {
        return Ok(None);
    }
    let uses_own_credentials = has_userinfo(&resolved);
    let mut upstream = backend.upstream.hls_child(&base.url, resolved, base.forward_credentials);
    // Match refreshes in the parent's credential scope. A child's own credentials
    // start a separate scope for any nested playlist it serves.
    let resource_key = upstream.hls_resource_key();
    if uses_own_credentials {
        upstream.credential_scope = Some(uuid::Uuid::new_v4());
    }
    let child = HttpMediaSourceBackend {
        upstream,
        available_at: None,
        audio: None,
        resolver_denied: backend.resolver_denied.clone(),
        download_speed_meter: backend.download_speed_meter.clone(),
        cast_endpoint: backend.cast_endpoint.clone(),
        loopback_playlist: Default::default(),
        hls_live: backend.hls_live.clone(),
    };
    if let Some(cast_endpoint) = &backend.cast_endpoint {
        if let Some(source_id) = cast_media_leases()
            .lock()
            .ok()
            .and_then(|leases| leases.resource_source(&cast_endpoint.lease_token, &resource_key))
        {
            return Ok(Some(format!(
                "{}/cast/{}/resource/{source_id}",
                cast_endpoint.public_base_url, cast_endpoint.lease_token,
            )));
        }
        let source_id = register_cast_media_source(Arc::new(child))
            .ok_or_else(|| "failed to register cast HLS resource".to_string())?;
        let registration = cast_media_leases()
            .lock()
            .ok()
            .map(|mut leases| leases.register_resource(
                &cast_endpoint.lease_token,
                resource_key,
                source_id.clone(),
            ))
            .unwrap_or(ResourceRegistration::LeaseUnavailable);
        match registration {
            ResourceRegistration::Registered => {}
            ResourceRegistration::Existing(existing_source_id) => {
                remove_media_sources(vec![source_id]);
                return Ok(Some(format!(
                    "{}/cast/{}/resource/{existing_source_id}",
                    cast_endpoint.public_base_url, cast_endpoint.lease_token,
                )));
            }
            ResourceRegistration::LeaseUnavailable => {
                remove_media_sources(vec![source_id]);
                return Err("cast media lease is no longer available".to_string());
            }
            ResourceRegistration::AtCapacity => {
                remove_media_sources(vec![source_id]);
                return Err("cast HLS resource limit reached".to_string());
            }
        }
        return Ok(Some(format!(
            "{}/cast/{}/resource/{source_id}",
            cast_endpoint.public_base_url, cast_endpoint.lease_token,
        )));
    }
    let base = LOOPBACK_MEDIA_BASE_URL.get()
        .ok_or_else(|| "loopback media listener is unavailable".to_string())?;
    let playlist = backend.loopback_playlist.get_or_init(|| LoopbackPlaylist {
        id: uuid::Uuid::new_v4(),
        children: Mutex::new(Vec::new()),
    });
    let (source_id, source) = register_loopback_hls_source(playlist.id, resource_key, Arc::new(child))
        .ok_or_else(|| "failed to register loopback HLS resource".to_string())?;
    let url = format!("{base}/stream/{source_id}");
    pending.insert(source_id, source);
    Ok(Some(url))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::cast::CastMediaEndpoint;
    use crate::media_gateway::lease::CastMediaLease;
    use crate::media_gateway::registry::{
        media_source_registry, simulate_idle_cleanup, simulate_registry_pressure,
    };
    use crate::media_gateway::router::{lookup_media_source, parse_cast_media_route};
    use crate::media_gateway::HttpSourceOptions;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    fn playlist_fixture() -> PlaylistBase {
        PlaylistBase {
            url: Url::parse("https://media.example.test/live/master.m3u8").unwrap(),
            forward_credentials: true,
            range_total: None,
        }
    }

    #[test]
    fn hls_rewrite_keeps_relative_segments_and_key_uris_behind_tokens() {
        LOOPBACK_MEDIA_BASE_URL
            .get_or_init(|| "http://127.0.0.1:39001".to_string());
        let base = playlist_fixture();
        let backend = HttpMediaSourceBackend::new(base.url.clone(), HttpSourceOptions::default());
        let playlist = rewrite_playlist_for_endpoint(
            &backend,
            &base,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/0001.ts",
        ).unwrap().body;
        let rewritten = playlist.lines().collect::<Vec<_>>();
        let key_url = rewritten[1]
            .split("URI=\"")
            .nth(1)
            .unwrap()
            .trim_end_matches('"');
        let segment_url = rewritten[2];

        assert!(key_url.starts_with("http://127.0.0.1:39001/stream/"));
        assert!(segment_url.starts_with("http://127.0.0.1:39001/stream/"));
        let key_target = url::Url::parse(key_url).unwrap().path().to_string();
        let segment_target = url::Url::parse(segment_url).unwrap().path().to_string();
        assert_eq!(
            lookup_media_source(&key_target).unwrap().origin(),
            "https://media.example.test/live/keys/session.key"
        );
        assert_eq!(
            lookup_media_source(&segment_target).unwrap().origin(),
            "https://media.example.test/live/segments/0001.ts"
        );
        remove_media_sources([key_target, segment_target].map(|path| {
            path.strip_prefix("/stream/").unwrap().to_string()
        }));
    }

    #[test]
    fn pending_children_survive_cleanup_until_delivery_is_cancelled() {
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let base = playlist_fixture();
        let backend = HttpMediaSourceBackend::new(base.url.clone(), HttpSourceOptions::default());
        let pending = rewrite_playlist_for_endpoint(&backend, &base, "#EXTM3U\nvideo.ts").unwrap();
        let segment = Url::parse(pending.body.lines().nth(1).unwrap()).unwrap();
        assert!(backend.playlist_children().is_empty());
        simulate_registry_pressure(&[segment.as_str()]);
        simulate_idle_cleanup(&[segment.as_str()]);
        assert!(lookup_media_source(segment.path()).is_some());

        drop(pending);
        simulate_idle_cleanup(&[segment.as_str()]);
        assert!(lookup_media_source(segment.path()).is_none());
    }

    #[test]
    fn loopback_hls_concurrent_refresh_reuses_live_tokens_and_replaces_removed_ones() {
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let base = playlist_fixture();
        let backend = HttpMediaSourceBackend::new(base.url.clone(), HttpSourceOptions::default());
        let refresh = || {
            let pending = rewrite_playlist_for_endpoint(&backend, &base, "segment.ts").unwrap();
            let url = pending.body.clone();
            pending.publish();
            url
        };
        let barrier = std::sync::Barrier::new(8);
        let urls = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8).map(|_| scope.spawn(|| {
                barrier.wait();
                refresh()
            })).collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(urls.iter().all(|url| url == &urls[0]));
        let first = Url::parse(&urls[0]).unwrap();
        assert_eq!(backend.playlist_children(), [first.path().strip_prefix("/stream/").unwrap()]);
        remove_media_sources([first.path().strip_prefix("/stream/").unwrap().to_string()]);
        let next = Url::parse(&refresh()).unwrap();
        assert_ne!(next, first);
        assert_eq!(lookup_media_source(next.path()).unwrap().origin(), "https://media.example.test/live/segment.ts");
        assert_eq!(refresh(), next.as_str());
        remove_media_sources([next.path().strip_prefix("/stream/").unwrap().to_string()]);
    }

    #[test]
    fn loopback_hls_isolates_sources_credentials_and_signed_urls() {
        LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
        let base = playlist_fixture();
        let mut tokens = std::collections::HashSet::new();
        for username in [None, None, Some("first"), Some("second")] {
            let options = HttpSourceOptions {
                basic_auth: username.map(|name| (name.to_string(), "fixture".to_string())),
                ..HttpSourceOptions::default()
            };
            let backend = HttpMediaSourceBackend::new(base.url.clone(), options);
            let manifest = "segment.ts?sig=1\nsegment.ts?sig=2";
            let urls = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap().body;
            assert_eq!(rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap().body, urls);
            for line in urls.lines() {
                let url = Url::parse(line).unwrap();
                assert!(tokens.insert(url.path().strip_prefix("/stream/").unwrap().to_string()));
            }
        }
        assert_eq!(tokens.len(), 8);
        remove_media_sources(tokens);
    }

    #[test]
    fn cast_hls_rewrite_keeps_child_resources_inside_the_same_lease() {
        let lease_token = uuid::Uuid::new_v4().to_string();
        let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
        let source_id = uuid::Uuid::new_v4().to_string();
        let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        cast_media_leases()
            .lock()
            .unwrap()
            .insert(CastMediaLease::new_with_token(
                lease_token.clone(),
                session_id.clone(),
                source_id,
                receiver_ip,
                Duration::from_secs(60),
            ))
            .unwrap();
        let endpoint = CastMediaEndpoint {
            public_base_url: "http://192.0.2.10:39002".to_string(),
            lease_token: lease_token.clone(),
        };
        let base = playlist_fixture();
        let backend = HttpMediaSourceBackend::for_cast(base.url.clone(), endpoint, HttpSourceOptions::default());
        let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/0001.ts";
        let playlist = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap().body;
        let repeated = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap().body;
        assert_eq!(playlist, repeated);
        let rewritten = playlist.lines().collect::<Vec<_>>();
        let key_url = rewritten[1]
            .split("URI=\"")
            .nth(1)
            .unwrap()
            .trim_end_matches('"');
        let segment_url = rewritten[2];
        for url in [key_url, segment_url] {
            let parsed = url::Url::parse(url).unwrap();
            assert_eq!(parsed.scheme(), "http");
            assert_eq!(parsed.host_str(), Some("192.0.2.10"));
            let route = parse_cast_media_route(parsed.path()).unwrap();
            assert_eq!(route.lease_token, lease_token);
            let child_source_id = route.source_id.unwrap();
            assert!(lookup_media_source(&format!("/stream/{child_source_id}")).is_none());
            assert!(cast_media_leases()
                .lock()
                .unwrap()
                .authorize(&lease_token, receiver_ip)
                .unwrap()
                .contains_source(child_source_id));
            media_source_registry().lock().unwrap().remove(child_source_id);
        }
        cast_media_leases().lock().unwrap().revoke_session(&session_id);
    }
}
