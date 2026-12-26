//! Keep loopback source lookup separate from receiver-bound cast routes.
use super::backends::HttpMediaSourceBackend;
use super::cast::{cast_media_leases, cleanup_expired_cast_media_leases};
use super::http::parse_http_url;
use super::registry::with_media_sources;
use super::wire::{read_media_request, write_status};
use super::{HttpSourceOptions, MediaSourceBackend};
use crate::logging::safe_origin;
use log::debug;
use percent_encoding::percent_decode_str;
use std::net::IpAddr;
use std::sync::Arc;
use tauri::AppHandle;
use tokio::net::TcpStream;

pub(super) fn lookup_media_source(target: &str) -> Option<Arc<dyn MediaSourceBackend>> {
    if let Some(remote_url) = parse_remote_url(target) {
        return Some(Arc::new(HttpMediaSourceBackend::new(
            parse_http_url(&remote_url)?,
            HttpSourceOptions::default(),
        )));
    }
    let path = target.split_once('?').map(|(path, _)| path).unwrap_or(target);
    let token = path.strip_prefix("/stream/")?.trim();
    if token.is_empty() {
        return None;
    }
    with_media_sources(|sources| sources.get_loopback(token))
}

pub(super) async fn handle_lan_connection(
    stream: TcpStream,
    client_ip: IpAddr,
    app_handle: &AppHandle,
) -> Result<(), String> {
    handle_lan_connection_with_context(stream, client_ip, Some(app_handle)).await
}

pub(super) async fn handle_lan_connection_with_context(
    mut stream: TcpStream,
    client_ip: IpAddr,
    app_handle: Option<&AppHandle>,
) -> Result<(), String> {
    cleanup_expired_cast_media_leases();
    let Some((method, target, range)) = read_media_request(&mut stream).await? else {
        return Ok(());
    };
    let Some(route) = parse_cast_media_route(&target) else {
        write_status(&mut stream, &method, 404, "Not Found", b"cast media not found").await?;
        return Ok(());
    };
    let authorized = cast_media_leases()
        .lock()
        .ok()
        .and_then(|mut leases| {
            let lease = leases.authorize(route.lease_token, client_ip)?;
            let source_id = match route.source_id {
                Some(source_id) if lease.contains_source(source_id) => source_id,
                Some(_) => return None,
                None => &lease.source_id,
            };
            Some((source_id.to_owned(), lease.subscribe_revocation()))
        });
    let Some((source_id, mut revoked)) = authorized else {
        write_status(&mut stream, &method, 404, "Not Found", b"cast media not found").await?;
        return Ok(());
    };
    let Some(backend) = with_media_sources(|sources| sources.get(&source_id)) else {
        write_status(&mut stream, &method, 410, "Gone", b"cast media unavailable").await?;
        return Ok(());
    };
    // Removing the token alone cannot stop a transfer that already owns the backend.
    tokio::select! {
        biased;
        _ = revoked.changed() => Ok(()),
        result = backend.handle(app_handle, &mut stream, &method, range.as_deref()) => result,
    }
}

#[cfg(test)]
fn parse_cast_media_token(target: &str) -> Option<&str> {
    match parse_cast_media_route(target)? {
        CastMediaRoute {
            lease_token,
            source_id: None,
        } => Some(lease_token),
        CastMediaRoute { source_id: Some(_), .. } => None,
    }
}

pub(super) struct CastMediaRoute<'a> {
    pub(super) lease_token: &'a str,
    pub(super) source_id: Option<&'a str>,
}

pub(super) fn parse_cast_media_route(target: &str) -> Option<CastMediaRoute<'_>> {
    if target.contains('?') {
        return None;
    }
    let value = target.strip_prefix("/cast/")?;
    if let Some(token) = value.strip_suffix("/media") {
        return (!token.is_empty() && !token.contains('/')).then_some(CastMediaRoute {
            lease_token: token,
            source_id: None,
        });
    }
    let (token, source_id) = value.split_once("/resource/")?;
    (!token.is_empty() && !source_id.is_empty() && !token.contains('/') && !source_id.contains('/'))
        .then_some(CastMediaRoute {
            lease_token: token,
            source_id: Some(source_id),
        })
}

pub(super) async fn handle_connection(stream: TcpStream, app_handle: &AppHandle) -> Result<(), String> {
    handle_connection_with_context(stream, Some(app_handle)).await
}

pub(super) async fn handle_connection_with_context(
    mut stream: TcpStream, app_handle: Option<&AppHandle>,
) -> Result<(), String> {
    let Some((method, target, range)) = read_media_request(&mut stream).await? else {
        return Ok(());
    };

    let Some(backend) = lookup_media_source(&target) else {
        write_status(&mut stream, &method, 400, "Bad Request", b"missing stream source").await?;
        return Ok(());
    };

    debug!(
        "dispatch backend={} origin={}",
        backend.label(),
        safe_origin(backend.origin())
    );
    backend
        .handle(app_handle, &mut stream, &method, range.as_deref())
        .await
}

fn parse_remote_url(target: &str) -> Option<String> {
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        if name == "url" {
            Some(percent_decode_str(value).decode_utf8_lossy().to_string())
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_route_accepts_only_an_exact_opaque_media_path() {
        assert_eq!(
            parse_cast_media_token("/cast/01234567-89ab-cdef-0123-456789abcdef/media"),
            Some("01234567-89ab-cdef-0123-456789abcdef")
        );
        assert_eq!(parse_cast_media_token("/stream/source-token"), None);
        assert_eq!(parse_cast_media_token("/cast/token/media?url=https://example.test"), None);
        assert_eq!(parse_cast_media_token("/cast/token/other"), None);
        assert_eq!(parse_cast_media_token("/cast/token/nested/media"), None);
        let resource = parse_cast_media_route("/cast/lease-token/resource/source-token").unwrap();
        assert_eq!(resource.lease_token, "lease-token");
        assert_eq!(resource.source_id, Some("source-token"));
        assert!(parse_cast_media_route("/cast/lease-token/resource/source-token/extra").is_none());
    }
}
