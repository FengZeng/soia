use super::{read_origin_request, send_lan_media_request};
use super::audio::origin as audio_origin;
use crate::media_gateway::backends::{HttpMediaSourceBackend, LocalFileMediaSourceBackend};
use crate::media_gateway::{HttpSourceOptions, MediaSourceBackend};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

async fn backend_response(backend: &dyn MediaSourceBackend, method: &str, range: Option<&str>) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut player = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut gateway, _) = listener.accept().await.unwrap();
    let serve = async move {
        backend.handle(None, &mut gateway, method, range).await.unwrap();
    };
    let mut response = String::new();
    let ((), read) = tokio::join!(serve, player.read_to_string(&mut response));
    read.unwrap();
    response
}

async fn relay(method: &str, range: Option<&str>, reply: &str) -> String {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/movie.mp4", origin.local_addr().unwrap()).parse().unwrap();
    let backend = HttpMediaSourceBackend::new(url, HttpSourceOptions::default());
    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request(&mut socket).await;
        assert!(request.starts_with("get /movie.mp4 http/1.1\r\n"));
        if let Some(range) = range {
            assert!(request.contains(&format!("range: {range}\r\n")));
        }
        socket.write_all(reply.as_bytes()).await.unwrap();
    };
    timeout(Duration::from_secs(5), async {
        let ((), response) = tokio::join!(serve, backend_response(&backend, method, range));
        response
    }).await.unwrap()
}

#[tokio::test]
async fn youtube_video_reconnect_denial_reaches_playback_while_audio_is_still_readable() {
    use crate::media_gateway::{listener::LOOPBACK_MEDIA_BASE_URL, registry::remove_media_sources, router::lookup_media_source};
    LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".into());
    let (video, _, video_server) = audio_origin(&[("high", "0-2", 206), ("high", "3-", 403)]).await;
    let (audio, _, audio_server) = audio_origin(&[("high", "0-1", 206), ("high", "2-", 206)]).await;
    let media = crate::ytdlp::youtube_test_media(video.as_str(), audio.as_str(), false);
    let media = crate::mpv::adapt_resolved_media(media).unwrap();
    let watch = media.retry.unwrap().youtube_attempt().unwrap();
    let tokens: Vec<_> = media.url.split("/stream/").skip(1)
        .map(|part| part.split(';').next().unwrap().to_owned()).collect();
    assert_eq!(tokens.len(), 2);
    let [video, audio] = [0, 1].map(|index| lookup_media_source(&format!("/stream/{}", tokens[index])).unwrap());
    assert!(backend_response(&*video, "GET", Some("bytes=0-2")).await.contains("206 Partial Content"));
    assert!(backend_response(&*audio, "GET", Some("bytes=0-1")).await.contains("206 Partial Content"));
    assert_eq!(watch.denial_status(), None);
    assert!(backend_response(&*video, "GET", Some("bytes=3-")).await.starts_with("HTTP/1.1 403 "));
    assert_eq!(watch.denial_status(), Some(403));
    assert!(backend_response(&*audio, "GET", Some("bytes=2-")).await.contains("206 Partial Content"));
    assert_eq!(watch.denial_status(), Some(403));
    remove_media_sources(tokens);
    video_server.await.unwrap();
    audio_server.await.unwrap();
}

#[tokio::test]
async fn loopback_pins_the_first_playable_audio_for_concurrent_opens_and_seeks() {
    let (url, tracks, server) = audio_origin(&[
        ("high", "0-", 403), ("medium", "0-", 403), ("low", "0-", 206),
        ("low", "0-", 206), ("low", "1-", 206),
    ]).await;
    let track = crate::ytdlp::resolver::Track::test_audio();
    let backend = HttpMediaSourceBackend::new(url, HttpSourceOptions {
        headers: vec![("Cookie".into(), "only=primary".into())],
        resolver_track: Some(track.clone()), ..Default::default()
    }).with_audio_fallbacks(&tracks);
    let (head, get) = tokio::join!(
        backend_response(&backend, "HEAD", Some("bytes=0-")),
        backend_response(&backend, "GET", Some("bytes=0-")),
    );
    assert!(!track.was_denied());
    assert!(head.contains("Content-Length: 2\r\n"));
    assert!(get.ends_with("\r\n\r\nlo"), "{get}");
    let seek = backend_response(&backend, "GET", Some("bytes=1-")).await;
    assert!(seek.contains("Content-Range: bytes 1-1/2\r\n"));
    assert!(seek.ends_with("\r\n\r\no"));
    server.await.unwrap();
}

#[tokio::test]
async fn loopback_returns_403_when_every_audio_choice_is_forbidden() {
    let (url, tracks, server) = audio_origin(&[
        ("high", "", 403), ("medium", "", 403), ("low", "", 403),
    ]).await;
    let track = crate::ytdlp::resolver::Track::test_audio();
    let backend = HttpMediaSourceBackend::new(url, HttpSourceOptions {
        resolver_track: Some(track.clone()), ..Default::default()
    }).with_audio_fallbacks(&tracks);
    assert!(backend_response(&backend, "GET", None).await.starts_with("HTTP/1.1 403 "));
    assert!(track.was_denied());
    server.await.unwrap();
}

#[tokio::test]
async fn loopback_never_changes_audio_after_publishing_length_or_on_other_failures() {
    let (url, tracks, server) = audio_origin(&[
        ("high", "", 200), ("high", "0-", 403),
    ]).await;
    let backend = HttpMediaSourceBackend::new(url, Default::default()).with_audio_fallbacks(&tracks);
    assert!(backend_response(&backend, "HEAD", None).await.contains("Content-Length: 6\r\n"));
    assert!(backend_response(&backend, "GET", Some("bytes=0-")).await.starts_with("HTTP/1.1 403 "));
    server.await.unwrap();

    let (url, tracks, server) = audio_origin(&[("high", "2-", 403), ("high", "", 404)]).await;
    let backend = HttpMediaSourceBackend::new(url, Default::default()).with_audio_fallbacks(&tracks);
    assert!(backend_response(&backend, "GET", Some("bytes=2-")).await.starts_with("HTTP/1.1 403 "));
    assert!(backend_response(&backend, "GET", None).await.starts_with("HTTP/1.1 404 "));
    server.await.unwrap();
}

#[tokio::test]
async fn upstream_error_head_preserves_length_without_reading_or_sending_a_body() {
    let headers = "HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\n";
    let get = relay("GET", None, &format!("{headers}missing")).await;
    assert!(get.starts_with("HTTP/1.1 404 Not Found\r\n"));
    assert!(get.ends_with("\r\n\r\nmissing"));
    let head = relay("HEAD", None, headers).await;
    assert_eq!(head, get.strip_suffix("missing").unwrap());
    assert!(head.contains("Content-Length: 7\r\n"));
}

#[tokio::test]
async fn upstream_416_preserves_range_metadata_on_get_and_head() {
    let reply = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */12\r\n\
                 Accept-Ranges: bytes\r\nContent-Length: 5\r\n\r\nrange";
    let get = relay("GET", Some("bytes=20-"), reply).await;
    assert!(get.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert!(get.contains("Content-Range: bytes */12\r\n"));
    assert!(get.contains("Accept-Ranges: bytes\r\n"));
    assert!(get.ends_with("\r\n\r\nrange"));
    let head = relay("HEAD", Some("bytes=20-"), reply).await;
    assert_eq!(head, get.strip_suffix("range").unwrap());
}

#[tokio::test]
async fn truncated_error_body_does_not_hide_the_upstream_416() {
    let reply = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */12\r\nContent-Length: 5\r\n\r\n";
    let get = relay("GET", Some("bytes=20-"), reply).await;
    assert!(get.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert!(get.contains("Content-Range: bytes */12\r\n"));
    assert!(get.contains("Content-Length: 0\r\n"));
    assert!(get.ends_with("\r\n\r\n"));
}

#[tokio::test]
async fn gateway_generated_http_502_also_respects_head() {
    let reply = "HTTP/1.1 302 Found\r\nLocation: file:///invalid\r\nContent-Length: 0\r\n\r\n";
    let head = relay("HEAD", None, reply).await;
    assert!(head.starts_with("HTTP/1.1 502 Bad Gateway\r\n"));
    assert!(head.ends_with("\r\n\r\n"));
}

#[tokio::test]
async fn unknown_length_upstream_error_has_a_bounded_body_and_correct_length() {
    let reply = format!("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n{}", "x".repeat(16 * 1024));
    let get = relay("GET", None, &reply).await;
    let (headers, body) = get.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 403 Forbidden\r\n"));
    assert_eq!(body.len(), 8 * 1024);
    assert!(headers.contains(&format!("Content-Length: {}", body.len())));
}

#[tokio::test]
async fn cast_route_head_errors_never_include_the_get_body() {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    for (request, code) in [("/missing HTTP/1.1\r\n\r\n", 404), ("/missing HTTP/1.1\r\n", 400)] {
        let get = send_lan_media_request(ip, &format!("GET {request}")).await;
        let head = send_lan_media_request(ip, &format!("HEAD {request}")).await;
        assert!(head.starts_with(&format!("HTTP/1.1 {code} ")));
        let (headers, body) = get.split_once("\r\n\r\n").unwrap();
        assert!(!body.is_empty());
        assert_eq!(head, format!("{headers}\r\n\r\n"));
    }
    let prefix = "HEAD /missing HTTP/1.1\r\nX-Long: ";
    for suffix in ["", "\r\n\r\n"] {
        let padding = "x".repeat(128 * 1024 + 1 - prefix.len() - suffix.len());
        let head = send_lan_media_request(ip, &format!("{prefix}{padding}{suffix}")).await;
        assert!(head.starts_with("HTTP/1.1 431 "));
        assert!(head.ends_with("\r\n\r\n"));
    }
}

#[tokio::test]
async fn local_file_unsatisfiable_head_keeps_the_file_size_and_no_body() {
    let path = std::env::temp_dir().join(format!("soia-range-{}.mp4", uuid::Uuid::new_v4()));
    std::fs::write(&path, b"0123456789ab").unwrap();
    let backend = LocalFileMediaSourceBackend::new(&path).unwrap();
    let head = backend_response(&backend, "HEAD", Some("bytes=20-")).await;
    std::fs::remove_file(path).unwrap();
    assert!(head.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert!(head.contains("Content-Range: bytes */12\r\n"));
    assert!(head.ends_with("\r\n\r\n"));
}
