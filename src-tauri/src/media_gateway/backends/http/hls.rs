use super::HttpMediaSourceBackend;
use crate::media_gateway::cast::cast_media_leases;
use crate::media_gateway::http::{content_type, has_userinfo};
use crate::media_gateway::lease::ResourceRegistration;
use crate::media_gateway::loopback::create_loopback_media_url_for_source;
use crate::media_gateway::registry::{register_media_source, remove_media_sources};
use reqwest::Response;
use std::sync::Arc;
use url::Url;

pub(super) fn should_rewrite_playlist(remote_url: &str, response: &Response) -> bool {
    remote_url.to_ascii_lowercase().contains(".m3u8")
        || response.url().path().to_ascii_lowercase().ends_with(".m3u8")
        || content_type(response).to_ascii_lowercase().contains("mpegurl")
}

pub(super) fn rewrite_playlist_for_endpoint(
    backend: &HttpMediaSourceBackend,
    base_url: &Url,
    text: &str,
) -> Result<String, String> {
    text.lines()
        .map(|line| rewrite_playlist_line(backend, base_url, line))
        .collect::<Result<Vec<_>, _>>()
        .map(|lines| lines.join("\n"))
}

fn rewrite_playlist_line(
    backend: &HttpMediaSourceBackend,
    base: &Url,
    line: &str,
) -> Result<String, String> {
    if line.trim().is_empty() {
        return Ok(line.to_string());
    }
    if line.starts_with('#') {
        return rewrite_uri_attributes(backend, base, line);
    }
    Ok(rewrite_playlist_url(backend, base, line)?
        .unwrap_or_else(|| line.to_string()))
}

fn rewrite_uri_attributes(
    backend: &HttpMediaSourceBackend,
    base: &Url,
    line: &str,
) -> Result<String, String> {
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
        rewritten.push_str(
            &rewrite_playlist_url(backend, base, uri)?
                .unwrap_or_else(|| uri.to_string()),
        );
        rest = &uri_start[end..];
    }
    rewritten.push_str(rest);
    Ok(rewritten)
}

fn rewrite_playlist_url(
    backend: &HttpMediaSourceBackend,
    base: &Url,
    value: &str,
) -> Result<Option<String>, String> {
    let Ok(resolved) = Url::parse(value).or_else(|_| base.join(value)) else {
        return Ok(None);
    };
    if !matches!(resolved.scheme(), "http" | "https") {
        return Ok(None);
    }
    let uses_own_credentials = has_userinfo(&resolved);
    let upstream = backend.upstream.hls_child(base, resolved);
    let mut child = HttpMediaSourceBackend {
        upstream,
        available_at: None,
        download_speed_meter: backend.download_speed_meter.clone(),
        cast_endpoint: backend.cast_endpoint.clone(),
    };
    if let Some(cast_endpoint) = &backend.cast_endpoint {
        let resource_key = child.upstream.hls_resource_key();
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
        if uses_own_credentials {
            child.upstream.credential_scope = Some(uuid::Uuid::new_v4());
        }
        let source_id = register_media_source(Arc::new(child))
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
    Ok(create_loopback_media_url_for_source(Arc::new(child)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_gateway::cast::CastMediaEndpoint;
    use crate::media_gateway::lease::CastMediaLease;
    use crate::media_gateway::listener::LOOPBACK_MEDIA_BASE_URL;
    use crate::media_gateway::registry::media_source_registry;
    use crate::media_gateway::router::{lookup_media_source, parse_cast_media_route};
    use crate::media_gateway::HttpSourceOptions;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    #[test]
    fn hls_rewrite_keeps_relative_segments_and_key_uris_behind_tokens() {
        LOOPBACK_MEDIA_BASE_URL
            .get_or_init(|| "http://127.0.0.1:39001".to_string());
        let base = Url::parse("https://media.example.test/live/master.m3u8").unwrap();
        let backend = HttpMediaSourceBackend::new(base.clone(), HttpSourceOptions::default());
        let playlist = rewrite_playlist_for_endpoint(
            &backend,
            &base,
            "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/0001.ts",
        ).unwrap();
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
        let base = Url::parse("https://media.example.test/live/master.m3u8").unwrap();
        let backend = HttpMediaSourceBackend::for_cast(base.clone(), endpoint, HttpSourceOptions::default());
        let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/0001.ts";
        let playlist = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap();
        let repeated = rewrite_playlist_for_endpoint(&backend, &base, manifest).unwrap();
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
