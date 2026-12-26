use super::{read_origin_request_raw, send_lan_media_request, CastMediaLease};
use crate::media_gateway::backends::HttpMediaSourceBackend;
use crate::media_gateway::cast::{cast_media_leases, CastMediaEndpoint};
use crate::media_gateway::http::request::send_http_request;
use crate::media_gateway::listener::LOOPBACK_MEDIA_BASE_URL;
use crate::media_gateway::playback::{
    begin_download_speed_activation, PlaybackEntries, PlaybackEntryEnd, PLAYBACK_TEST_LOCK,
};
use crate::media_gateway::registry::{
    register_cast_media_source, remove_media_sources, simulate_idle_cleanup, simulate_registry_pressure,
};
use crate::media_gateway::router::lookup_media_source;
use crate::media_gateway::{
    create_loopback_http_media_url_with_options, revoke_cast_media_session, HttpSourceOptions, HttpUpstream,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use url::Url;

const CERTIFICATE: &[u8] = include_bytes!("../../network/fixtures/webdav_tls/self-signed-server.der");
const TEST_CA: &[u8] = include_bytes!("../../network/fixtures/webdav_tls/test-ca.der");
const TRUSTED_SERVER: &[u8] = include_bytes!("../../network/fixtures/webdav_tls/trusted-server.der");
const KEY: &[u8] = include_bytes!("../../network/fixtures/webdav_tls/test-server-key.der");
const BASIC_AUTH: &str = "Basic Zml4dHVyZTpzZWNyZXQ=";
const COOKIE: &str = "session=fixture";
const SIGNED_REFERER: &str = "https://fixture.invalid/page?token=fixture-referer";
const HLS_MIME: &str = "application/vnd.apple.mpegurl";
const CAST_RECEIVER_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));

fn tls_acceptor(certificate: &'static [u8]) -> TlsAcceptor {
    let config = rustls::ServerConfig::builder_with_provider(
        Arc::new(rustls::crypto::ring::default_provider()),
    )
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(certificate)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY)),
    )
    .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

fn pinned_hls_options() -> HttpSourceOptions {
    HttpSourceOptions {
        tls_certificate: Some(CERTIFICATE.iter().map(|byte| format!("{byte:02x}")).collect()),
        ..hls_auth_options()
    }
}

fn hls_auth_options() -> HttpSourceOptions {
    HttpSourceOptions {
        basic_auth: Some(("fixture".to_string(), "secret".to_string())),
        headers: vec![
            ("Cookie".to_string(), COOKIE.to_string()),
            ("Referer".to_string(), SIGNED_REFERER.to_string()),
        ],
        ..HttpSourceOptions::default()
    }
}

fn request_header<'a>(request: &'a str, header: &str) -> Option<&'a str> {
    request.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case(header))
        .map(|(_, value)| value.trim())
}

fn assert_origin_auth(request: &str) {
    assert_eq!(request_header(request, "authorization"), Some(BASIC_AUTH));
    assert_eq!(request_header(request, "cookie"), Some(COOKIE));
    assert_eq!(request_header(request, "referer"), Some(SIGNED_REFERER));
}

fn assert_no_origin_auth(request: &str) {
    assert_eq!(request_header(request, "authorization"), None);
    assert_eq!(request_header(request, "cookie"), None);
    assert_eq!(request_header(request, "referer"), None);
}

async fn reply(socket: &mut (impl AsyncWrite + Unpin), status: &str, headers: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len(),
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

fn response_body(response: &str) -> &str {
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    response.split_once("\r\n\r\n").unwrap().1
}

fn loopback_fixture_url(upstream_url: &str, options: HttpSourceOptions) -> Url {
    LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".to_string());
    Url::parse(&create_loopback_http_media_url_with_options(upstream_url, options).unwrap()).unwrap()
}

fn cast_fixture(url: Url, options: HttpSourceOptions) -> CastMediaLease {
    let session_id = uuid::Uuid::new_v4().to_string();
    let token = uuid::Uuid::new_v4().to_string();
    let endpoint = CastMediaEndpoint {
        public_base_url: "http://192.0.2.10:39002".to_string(),
        lease_token: token.clone(),
    };
    let backend = HttpMediaSourceBackend::for_cast(url, endpoint, options);
    let source_id = register_cast_media_source(Arc::new(backend)).unwrap();
    let lease = CastMediaLease::new_with_token(
        token, session_id, source_id, CAST_RECEIVER_IP, Duration::from_secs(60),
    );
    cast_media_leases().lock().unwrap().insert(lease.clone()).unwrap();
    lease
}

async fn get_cast_source(path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nHost: receiver\r\n\r\n");
    send_lan_media_request(CAST_RECEIVER_IP, &request).await
}

async fn get_loopback_source(path: &str) -> String {
    loopback_request(path, "GET", None).await
}

async fn loopback_request(path: &str, method: &str, range: Option<&str>) -> String {
    assert!(path.starts_with("/stream/"));
    let source = lookup_media_source(path).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut player = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut gateway, _) = listener.accept().await.unwrap();
    let serve = async move { source.handle(None, &mut gateway, method, range).await.unwrap() };
    let read = async {
        let mut response = String::new();
        player.read_to_string(&mut response).await.unwrap();
        response
    };
    let ((), response) = tokio::join!(serve, read);
    response
}

async fn serve_redirected_hls(origin: TcpListener) {
    let acceptor = tls_acceptor(CERTIFICATE);
    let manifest_headers = format!("Content-Type: {HLS_MIME}\r\n");
    let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/session.key\"\nsegments/1.ts";
    for (path, status, headers, body) in [
        ("/entry/master.m3u8", "302 Found", "Location: /library/master.m3u8\r\n", ""),
        ("/library/master.m3u8", "200 OK", &manifest_headers, manifest),
        ("/library/keys/session.key", "200 OK", "", "fixture-key"),
        ("/library/segments/1.ts", "200 OK", "", "fixture-segment"),
    ] {
        let (socket, _) = origin.accept().await.unwrap();
        let mut socket = acceptor.accept(socket).await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next().unwrap(), format!("GET {path} HTTP/1.1"));
        assert_origin_auth(&request);
        reply(&mut socket, status, headers, body).await;
    }
}

fn key_and_segment_urls(response: &str) -> [Url; 2] {
    let mut lines = response_body(response).lines();
    assert_eq!(lines.next(), Some("#EXTM3U"));
    let key = lines.next().unwrap().split('"').nth(1).unwrap();
    let segment = lines.next().unwrap();
    [key, segment].map(|url| Url::parse(url).unwrap())
}

#[tokio::test]
async fn loopback_leaves_non_playlist_bodies_untouched_despite_hls_hints() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let base = format!("http://{}", origin.local_addr().unwrap());
    let body = "ftypisom\r\nmedia bytes\r\n";
    let cases = [
        ("/movie.mp4?next=master.m3u8", "video/mp4", ""),
        ("/archive.m3u8/movie.mp4", "application/octet-stream", ""),
        ("/movie.m3u8.bak", "video/mp4; name=mpegurl", ""),
        ("/movie.mp4", "application/x-mpegurl-extra", ""),
        ("/encoded.m3u8", HLS_MIME, "Content-Encoding: gzip\r\n"),
    ];
    let serve = async {
        for (path, mime, encoding) in cases {
            let (mut socket, _) = origin.accept().await.unwrap();
            let request = read_origin_request_raw(&mut socket).await;
            assert_eq!(request.lines().next().unwrap(), format!("GET {path} HTTP/1.1"));
            reply(&mut socket, "200 OK", &format!("Content-Type: {mime}\r\n{encoding}"), body).await;
        }
    };
    let playback = async {
        for (path, _, _) in cases {
            let gateway = loopback_fixture_url(&format!("{base}{path}"), HttpSourceOptions::default());
            let response = get_loopback_source(gateway.path()).await;
            assert_eq!(response_body(&response), body, "{path}");
            remove_media_sources([gateway.path().strip_prefix("/stream/").unwrap().to_string()]);
        }
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
}

#[tokio::test]
async fn loopback_hls_refresh_reuses_children_for_path_and_mime_playlists() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let base = format!("http://{}", origin.local_addr().unwrap());
    let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"session.key\"\nsegment.ts";
    let cases = [
        ("/master.M3U8?sig=1", "application/octet-stream"),
        ("/download?file=master.m3u8", "application/octet-stream"),
        ("/live", "Application/Vnd.Apple.MpegURL; charset=utf-8"),
        ("/stream", "audio/x-mpegurl"),
    ];
    let serve = async {
        for (_, mime) in cases {
            for _ in 0..2 {
                let (mut socket, _) = origin.accept().await.unwrap();
                let request = read_origin_request_raw(&mut socket).await;
                assert_origin_auth(&request);
                reply(&mut socket, "200 OK", &format!("Content-Type: {mime}\r\n"), manifest).await;
            }
        }
    };
    let playback = async {
        for (path, _) in cases {
            let gateway = loopback_fixture_url(&format!("{base}{path}"), hls_auth_options());
            let first = get_loopback_source(gateway.path()).await;
            let refreshed = get_loopback_source(gateway.path()).await;
            let [key, segment] = key_and_segment_urls(&first);
            assert_eq!(key.origin(), gateway.origin());
            assert_eq!(segment.origin(), gateway.origin());
            assert_eq!(response_body(&first), response_body(&refreshed));
            remove_media_sources([gateway, key, segment].map(|url| {
                url.path().strip_prefix("/stream/").unwrap().to_string()
            }));
        }
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
}

#[tokio::test]
async fn loopback_hls_uses_redirected_paths_and_keeps_same_origin_auth_and_pin() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("https://{}/entry/master.m3u8", origin.local_addr().unwrap());
    let gateway_url = loopback_fixture_url(&url, pinned_hls_options());
    let playback = async {
        let response = get_loopback_source(gateway_url.path()).await;
        let children = key_and_segment_urls(&response);
        let mut paths = vec![gateway_url.path().trim_start_matches("/stream/").to_string()];
        for (url, expected) in children.into_iter().zip(["fixture-key", "fixture-segment"]) {
            assert_eq!(url.origin(), gateway_url.origin());
            let response = get_loopback_source(url.path()).await;
            assert_eq!(response_body(&response), expected);
            paths.push(url.path().strip_prefix("/stream/").unwrap().to_string());
        }
        remove_media_sources(paths);
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve_redirected_hls(origin), playback) })
        .await.unwrap();
}

#[test]
fn only_a_delivered_complete_get_replaces_the_active_playlist_window() {
    let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let upstream = format!("http://{}/master.m3u8", origin.local_addr().unwrap());
        let master = loopback_fixture_url(&upstream, HttpSourceOptions::default());
        let manifest = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\nvideo.ts\n#EXT-X-ENDLIST";
        let full = format!("Content-Range: bytes 0-{}/{}\r\n", manifest.len() - 1, manifest.len());
        let partial = format!("Content-Range: bytes 0-7/{}\r\n", manifest.len());
        let serve = async {
            for (range, status, headers, body) in [
                (Some("bytes=0-"), "206 Partial Content", full.as_str(), manifest),
                (Some("bytes=0-7"), "206 Partial Content", partial.as_str(), &manifest[..8]),
                (Some("bytes=0-"), "206 Partial Content", full.as_str(), &manifest[..8]),
                (None, "200 OK", "", "#EXTM3U\nhead-only.ts"),
                (None, "200 OK", "", "#EXTM3U\nundelivered.ts"),
                (None, "200 OK", "", "key"),
                (None, "200 OK", "", "media"),
            ] {
                let (mut socket, _) = origin.accept().await.unwrap();
                let request = read_origin_request_raw(&mut socket).await;
                assert_eq!(request_header(&request, "range"), range);
                reply(&mut socket, status, headers, body).await;
            }
        };
        let playback = async {
            begin_download_speed_activation(master.as_str()).commit(Some(43));
            let mut entries = PlaybackEntries::default();
            entries.start(Some(43));
            let get = loopback_request(master.path(), "GET", Some("bytes=0-")).await;
            assert_eq!(request_header(&get, "content-range"), None);
            let [key, segment] = key_and_segment_urls(&get);
            let urls = [master.as_str(), key.as_str(), segment.as_str()];
            simulate_registry_pressure(&urls);

            let part = loopback_request(master.path(), "GET", Some("bytes=0-7")).await;
            assert!(part.starts_with("HTTP/1.1 206 "));
            assert!(part.contains(&partial));
            assert_eq!(part.split_once("\r\n\r\n").unwrap().1, &manifest[..8]);
            simulate_registry_pressure(&urls);
            let short = loopback_request(master.path(), "GET", Some("bytes=0-")).await;
            assert!(short.starts_with("HTTP/1.1 502 "));
            let head = loopback_request(master.path(), "HEAD", None).await;
            assert_eq!(response_body(&head), "");
            assert_eq!(request_header(&head, "content-length"), None);
            simulate_idle_cleanup(&urls);

            // Force a downstream write error after the origin supplies a new manifest.
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let _player = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (mut gateway, _) = listener.accept().await.unwrap();
            gateway.shutdown().await.unwrap();
            let source = lookup_media_source(master.path()).unwrap();
            assert!(source.handle(None, &mut gateway, "GET", None).await.is_err());
            drop(source);
            simulate_idle_cleanup(&urls);
            assert!(lookup_media_source(master.path()).is_some());
            assert_eq!(response_body(&get_loopback_source(key.path()).await), "key");
            assert_eq!(response_body(&get_loopback_source(segment.path()).await), "media");
            entries.end(43, PlaybackEntryEnd::Finished);
            simulate_idle_cleanup(&urls);
            for url in [master, key, segment] {
                assert!(lookup_media_source(url.path()).is_none());
            }
        };
        timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
    });
}

#[test]
fn playback_uses_the_loaded_hls_rendition_and_isolates_repeated_loads() {
    let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let upstream = format!("http://{}/index.m3u8", origin.local_addr().unwrap());
        let mut entries = PlaybackEntries::default();
        for (entry, live, tags) in [
            (10, false, "#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-ENDLIST"),
            (11, true, "#EXT-X-MEDIA-SEQUENCE:128"),
            (12, true, "#EXT-X-PLAYLIST-TYPE:EVENT"),
            (13, false, "#EXT-X-ENDLIST"),
        ] {
            let master = loopback_fixture_url(&upstream, HttpSourceOptions::default());
            let serve = async {
                let media = format!("#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nvideo.ts\n{tags}\n");
                for (path, body) in [
                    ("/index.m3u8", "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\n2000kb/hls/index.m3u8"),
                    ("/2000kb/hls/index.m3u8", media.as_str()),
                ] {
                    let (mut socket, _) = origin.accept().await.unwrap();
                    let request = read_origin_request_raw(&mut socket).await;
                    assert_eq!(request.lines().next().unwrap(), format!("GET {path} HTTP/1.1"));
                    reply(&mut socket, "200 OK", "", body).await;
                }
            };
            let playback = async {
                begin_download_speed_activation(master.as_str()).commit(Some(entry));
                assert_eq!(entries.hls_live_status(), None);
                entries.start(Some(entry));
                let response = get_loopback_source(master.path()).await;
                assert_eq!(entries.hls_live_status(), None);
                let variant = Url::parse(response_body(&response).lines().last().unwrap()).unwrap();
                get_loopback_source(variant.path()).await;
                assert_eq!(entries.hls_live_status(), Some(live));
            };
            timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
        }
        entries.idle();
        assert_eq!(entries.hls_live_status(), None);
    });
}

#[test]
fn playing_hls_keeps_published_urls_but_releases_old_segments_and_finished_playlists() {
    let _serial = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let upstream = format!("http://{}/master.m3u8", origin.local_addr().unwrap());
        let master = loopback_fixture_url(&upstream, hls_auth_options());
        let serve = async {
            for (path, body) in [
                ("/master.m3u8", "#EXTM3U\nvariant.m3u8"),
                ("/variant.m3u8", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n1.ts"),
                ("/variant.m3u8", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n2.ts\n#EXT-X-ENDLIST"),
                ("/k", "key"),
                ("/2.ts", "video"),
            ] {
                let (mut socket, _) = origin.accept().await.unwrap();
                let request = read_origin_request_raw(&mut socket).await;
                assert_origin_auth(&request);
                assert_eq!(request.lines().next().unwrap(), format!("GET {path} HTTP/1.1"));
                reply(&mut socket, "200 OK", "", body).await;
            }
        };
        let playback = async {
            begin_download_speed_activation(master.as_str()).commit(Some(42));
            let mut entries = PlaybackEntries::default();
            entries.start(Some(42));
            let response = get_loopback_source(master.path()).await;
            let variant = Url::parse(response_body(&response).lines().nth(1).unwrap()).unwrap();
            let [key, first] = key_and_segment_urls(&get_loopback_source(variant.path()).await);
            let [same_key, last] = key_and_segment_urls(&get_loopback_source(variant.path()).await);
            assert_eq!(key, same_key);
            simulate_idle_cleanup(&[master.as_str(), variant.as_str(), key.as_str(), first.as_str(), last.as_str()]);
            assert!(lookup_media_source(first.path()).is_none());
            assert!(lookup_media_source(variant.path()).is_some());
            assert_eq!(response_body(&get_loopback_source(key.path()).await), "key");
            assert_eq!(response_body(&get_loopback_source(last.path()).await), "video");
            entries.end(42, PlaybackEntryEnd::Finished);
            simulate_idle_cleanup(&[master.as_str(), variant.as_str(), key.as_str(), last.as_str()]);
            for url in [master, variant, key, last] {
                assert!(lookup_media_source(url.path()).is_none());
            }
        };
        timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
    });
}

#[tokio::test]
async fn revoking_a_cast_aborts_an_already_authorized_get() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = Url::parse(&format!("http://{}/movie.mp4", origin.local_addr().unwrap())).unwrap();
    let lease = cast_fixture(url, HttpSourceOptions::default());
    let path = lease.media_path();
    let fetch = get_cast_source(&path);
    tokio::pin!(fetch);
    timeout(Duration::from_secs(5), async {
        let mut socket = tokio::select! {
            accepted = origin.accept() => accepted.unwrap().0,
            _ = &mut fetch => panic!("GET finished before the origin accepted it"),
        };
        assert!(read_origin_request_raw(&mut socket).await.starts_with("GET /movie.mp4 "));
        // The origin stays open without replying. Revocation must wake the LAN handler.
        revoke_cast_media_session(&lease.session_id);
        assert!(fetch.await.is_empty());
        assert!(get_cast_source(&path).await.starts_with("HTTP/1.1 404 "));
    }).await.unwrap();
}

#[tokio::test]
async fn cast_hls_uses_redirected_paths_for_authenticated_segments_and_keys() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("https://{}/entry/master.m3u8", origin.local_addr().unwrap());
    let lease = cast_fixture(Url::parse(&url).unwrap(), pinned_hls_options());
    let playback = async {
        let response = get_cast_source(&lease.media_path()).await;
        let children = key_and_segment_urls(&response);
        let prefix = format!("/cast/{}/resource/", lease.token);
        for (url, expected) in children.into_iter().zip(["fixture-key", "fixture-segment"]) {
            assert!(url.path().starts_with(&prefix));
            let response = get_cast_source(url.path()).await;
            assert_eq!(response_body(&response), expected);
        }
        revoke_cast_media_session(&lease.session_id);
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve_redirected_hls(origin), playback) })
        .await.unwrap();
}

#[tokio::test]
async fn cast_hls_does_not_send_credentials_or_reuse_a_pin_across_origins() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let foreign_http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let foreign_https = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("https://{}/master.m3u8", origin.local_addr().unwrap());
    let manifest = format!(
        "#EXTM3U\nhttp://{}/external.ts\nhttps://{}/untrusted.ts",
        foreign_http.local_addr().unwrap(),
        foreign_https.local_addr().unwrap(),
    );
    let lease = cast_fixture(Url::parse(&url).unwrap(), pinned_hls_options());

    let upstream = async {
        let (socket, _) = origin.accept().await.unwrap();
        let mut socket = tls_acceptor(CERTIFICATE).accept(socket).await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_origin_auth(&request);
        let headers = format!("Content-Type: {HLS_MIME}\r\n");
        reply(&mut socket, "200 OK", &headers, &manifest).await;
    };
    let external_segment = async {
        let (mut socket, _) = foreign_http.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /external.ts HTTP/1.1"));
        assert_no_origin_auth(&request);
        reply(&mut socket, "200 OK", "", "external-segment").await;
    };
    let reject_untrusted_segment = async move {
        let (socket, _) = foreign_https.accept().await.unwrap();
        assert!(tls_acceptor(CERTIFICATE).accept(socket).await.is_err(), "the pin must be scoped to the original port");
    };
    let playback = async {
        let response = get_cast_source(&lease.media_path()).await;
        let mut lines = response_body(&response).lines();
        assert_eq!(lines.next(), Some("#EXTM3U"));
        let prefix = format!("/cast/{}/resource/", lease.token);
        let external = Url::parse(lines.next().unwrap()).unwrap();
        let untrusted = Url::parse(lines.next().unwrap()).unwrap();
        assert!(external.path().starts_with(&prefix));
        assert!(untrusted.path().starts_with(&prefix));

        let response = get_cast_source(external.path()).await;
        assert_eq!(response_body(&response), "external-segment");
        let response = get_cast_source(untrusted.path()).await;
        assert!(response.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{response}");
        revoke_cast_media_session(&lease.session_id);
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(upstream, external_segment, reject_untrusted_segment, playback)
    })
    .await.unwrap();
}

#[tokio::test]
async fn hls_auth_stays_at_its_origin_across_multiple_redirects() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let redirected = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let entry_url = format!("http://{}/entry?token=fixture-entry", origin.local_addr().unwrap());
    let redirect_url = format!("http://{}/next", redirected.local_addr().unwrap());
    let gateway_url = loopback_fixture_url(&entry_url, hls_auth_options());

    let redirect = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /entry?token=fixture-entry HTTP/1.1"));
        assert_origin_auth(&request);
        let headers = format!("Location: {redirect_url}\r\n");
        reply(&mut socket, "302 Found", &headers, "").await;
    };
    let upstream = async {
        for (path, status, headers, body) in [
            ("/next", "302 Found", "Location: /live/master.m3u8\r\n", ""),
            ("/live/master.m3u8", "200 OK", "Content-Type: application/octet-stream\r\n", "#EXTM3U\nsegment.ts"),
            ("/live/segment.ts", "200 OK", "", "redirected-segment"),
        ] {
            let (mut socket, _) = redirected.accept().await.unwrap();
            let request = read_origin_request_raw(&mut socket).await;
            assert_eq!(request.lines().next().unwrap(), format!("GET {path} HTTP/1.1"));
            assert_no_origin_auth(&request);
            reply(&mut socket, status, headers, body).await;
        }
    };
    let playback = async {
        let response = get_loopback_source(gateway_url.path()).await;
        let segment_url = Url::parse(response_body(&response).lines().nth(1).unwrap()).unwrap();
        assert_eq!(segment_url.origin(), gateway_url.origin());
        let response = get_loopback_source(segment_url.path()).await;
        assert_eq!(response_body(&response), "redirected-segment");
        remove_media_sources([&gateway_url, &segment_url].map(|url| {
            url.path().strip_prefix("/stream/").unwrap().to_string()
        }));
    };
    timeout(Duration::from_secs(5), async { tokio::join!(redirect, upstream, playback) })
        .await.unwrap();
}

#[tokio::test]
async fn returning_to_the_original_hls_origin_cannot_recover_stripped_credentials() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = origin.local_addr().unwrap();
    let entry = format!("http://{address}/master.m3u8");
    let gateway = loopback_fixture_url(&entry, hls_auth_options());
    let manifest = format!(
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://fixture:secret@{address}/key\"\nsegment.ts",
    );
    let serve = async {
        // First load is authenticated. A later refresh of the same source takes a detour.
        let (mut socket, _) = origin.accept().await.unwrap();
        assert_origin_auth(&read_origin_request_raw(&mut socket).await);
        reply(&mut socket, "200 OK", "", &manifest).await;

        let (mut socket, _) = origin.accept().await.unwrap();
        assert_origin_auth(&read_origin_request_raw(&mut socket).await);
        let location = format!("Location: http://{}/hop\r\n", other.local_addr().unwrap());
        reply(&mut socket, "302 Found", &location, "").await;
        let (mut socket, _) = other.accept().await.unwrap();
        assert_no_origin_auth(&read_origin_request_raw(&mut socket).await);
        reply(&mut socket, "302 Found", &format!("Location: {entry}\r\n"), "").await;

        let (mut socket, _) = origin.accept().await.unwrap();
        assert_no_origin_auth(&read_origin_request_raw(&mut socket).await);
        reply(&mut socket, "200 OK", "", &manifest).await;
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /segment.ts HTTP/1.1"));
        assert_no_origin_auth(&request);
        reply(&mut socket, "200 OK", "", "segment").await;
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /key HTTP/1.1"));
        assert_eq!(request_header(&request, "authorization"), Some(BASIC_AUTH));
        assert_eq!(request_header(&request, "cookie"), None);
        assert_eq!(request_header(&request, "referer"), None);
        reply(&mut socket, "200 OK", "", "key").await;
    };
    let playback = async {
        let first = get_loopback_source(gateway.path()).await;
        let refreshed = get_loopback_source(gateway.path()).await;
        let [private_key, private_segment] = key_and_segment_urls(&first);
        let [key, segment] = key_and_segment_urls(&refreshed);
        assert_ne!(private_segment, segment);
        assert_ne!(private_key, key);
        assert_eq!(response_body(&get_loopback_source(segment.path()).await), "segment");
        assert_eq!(response_body(&get_loopback_source(key.path()).await), "key");
        remove_media_sources([gateway, private_key, private_segment, key, segment].map(|url| {
            url.path().strip_prefix("/stream/").unwrap().to_string()
        }));
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
}

#[tokio::test]
async fn a_denied_hls_segment_marks_the_parent_resolver_track() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream = format!("http://{}/master.m3u8", origin.local_addr().unwrap());
    let track = crate::ytdlp::resolver::Track::test_audio();
    let master = loopback_fixture_url(&upstream, HttpSourceOptions {
        resolver_track: Some(track.clone()), ..Default::default()
    });
    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        assert!(read_origin_request_raw(&mut socket).await.starts_with("GET /master.m3u8 "));
        reply(&mut socket, "200 OK", "Content-Type: application/vnd.apple.mpegurl\r\n", "#EXTM3U\nsegment.ts\n").await;
        let (mut socket, _) = origin.accept().await.unwrap();
        assert!(read_origin_request_raw(&mut socket).await.starts_with("GET /segment.ts "));
        reply(&mut socket, "410 Gone", "", "").await;
    };
    let playback = async {
        let response = get_loopback_source(master.path()).await;
        let segment = Url::parse(response_body(&response).lines().nth(1).unwrap()).unwrap();
        assert!(!track.was_denied());
        assert!(get_loopback_source(segment.path()).await.starts_with("HTTP/1.1 410 "));
        assert!(track.was_denied());
        remove_media_sources([master, segment].map(|url| url.path().trim_start_matches("/stream/").into()));
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, playback) }).await.unwrap();
}

#[tokio::test]
async fn a_scheme_change_drops_hls_auth_even_on_the_same_host_and_port() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = origin.local_addr().unwrap();
    let entry_url = Url::parse(&format!("http://{address}/entry?token=fixture-entry")).unwrap();
    let secure_url = Url::parse(&format!("https://{address}/live/master.m3u8")).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .add_root_certificate(reqwest::Certificate::from_der(TEST_CA).unwrap())
        .build()
        .unwrap();
    let upstream = HttpUpstream::new(entry_url, hls_auth_options());

    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /entry?token=fixture-entry HTTP/1.1"));
        assert_origin_auth(&request);
        let headers = format!("Location: {secure_url}\r\n");
        reply(&mut socket, "302 Found", &headers, "").await;

        let (socket, _) = origin.accept().await.unwrap();
        let mut socket = tls_acceptor(TRUSTED_SERVER).accept(socket).await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /live/master.m3u8 HTTP/1.1"));
        assert_no_origin_auth(&request);
        reply(&mut socket, "200 OK", "", "#EXTM3U\nsegment.ts").await;
    };
    let fetch = async {
        let response = send_http_request(&client, &upstream, None, None).await.unwrap();
        assert_eq!(response.url(), &secure_url);
        assert_eq!(response.text().await.unwrap(), "#EXTM3U\nsegment.ts");
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, fetch) }).await.unwrap();
}

#[tokio::test]
async fn sources_with_the_same_url_keep_independent_authentication() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream = format!("http://{}/segment.ts", origin.local_addr().unwrap());
    let protected = loopback_fixture_url(&upstream, hls_auth_options());
    let public = loopback_fixture_url(&upstream, HttpSourceOptions::default());
    assert_ne!(protected.path(), public.path());

    let serve = async {
        for _ in 0..2 {
            let (mut socket, _) = origin.accept().await.unwrap();
            let request = read_origin_request_raw(&mut socket).await;
            assert_eq!(request.lines().next(), Some("GET /segment.ts HTTP/1.1"));
            let body = if request_header(&request, "authorization").is_some() {
                assert_origin_auth(&request);
                "protected"
            } else {
                assert_no_origin_auth(&request);
                "public"
            };
            reply(&mut socket, "200 OK", "", body).await;
        }
    };
    let fetch = async {
        let (protected_response, public_response) = tokio::join!(
            get_loopback_source(protected.path()),
            get_loopback_source(public.path()),
        );
        assert_eq!(response_body(&protected_response), "protected");
        assert_eq!(response_body(&public_response), "public");
        remove_media_sources([&protected, &public].map(|url| {
            url.path().strip_prefix("/stream/").unwrap().to_string()
        }));
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, fetch) }).await.unwrap();
}

#[tokio::test]
async fn explicit_credentials_replace_url_userinfo_without_duplicating_authorization() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream = format!("http://unused:fixture@{}/segment.ts", origin.local_addr().unwrap());
    let gateway = loopback_fixture_url(&upstream, hls_auth_options());

    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /segment.ts HTTP/1.1"));
        assert_origin_auth(&request);
        let authorization_count = request.lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .count();
        assert_eq!(authorization_count, 1);
        reply(&mut socket, "200 OK", "", "segment").await;
    };
    let fetch = async {
        let response = get_loopback_source(gateway.path()).await;
        assert_eq!(response_body(&response), "segment");
        remove_media_sources([gateway.path().strip_prefix("/stream/").unwrap().to_string()]);
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, fetch) }).await.unwrap();
}

#[tokio::test]
async fn query_playlist_probes_only_complete_ranges_and_handles_a_split_header() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/download?file=main.M3U8", origin.local_addr().unwrap());
    let lease = cast_fixture(Url::parse(&url).unwrap(), hls_auth_options());
    let manifest = "#EXTM3U\r\nsegment.ts\r\n";
    let serve = async {
        for (range, start) in [("0-", 0), ("0-1023", 0), ("12-", 12)] {
            let (mut socket, _) = origin.accept().await.unwrap();
            let request = read_origin_request_raw(&mut socket).await;
            assert_origin_auth(&request);
            assert_eq!(request_header(&request, "range").unwrap(), format!("bytes={range}"));
            let total = start + manifest.len();
            let headers = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\n\
                 Transfer-Encoding: chunked\r\nContent-Type: application/octet-stream\r\n\r\n", total - 1,
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            for chunk in [&manifest[..3], &manifest[3..8], &manifest[8..]] {
                socket.write_all(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes()).await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
        }
    };
    let fetch = async {
        let path = lease.media_path();
        let get = |range: &str| format!("GET {path} HTTP/1.1\r\nHost: receiver\r\nRange: bytes={range}\r\n\r\n");
        let complete = send_lan_media_request(CAST_RECEIVER_IP, &get("0-")).await;
        let segment = response_body(&complete).lines().nth(1).unwrap();
        assert!(segment.starts_with(&format!("http://192.0.2.10:39002/cast/{}/resource/", lease.token)));
        let bounded = send_lan_media_request(CAST_RECEIVER_IP, &get("0-1023")).await;
        assert_eq!(response_body(&bounded), response_body(&complete));
        let suffix = send_lan_media_request(CAST_RECEIVER_IP, &get("12-")).await;
        assert!(suffix.starts_with("HTTP/1.1 206 "));
        assert!(suffix.contains("Content-Range: bytes 12-"));
        assert_eq!(suffix.split_once("\r\n\r\n").unwrap().1, manifest);
        revoke_cast_media_session(&lease.session_id);
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, fetch) }).await.unwrap();
}

#[tokio::test]
async fn query_playlist_probe_forwards_binary_as_soon_as_the_prefix_diverges() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream = format!("http://{}/movie.mp4?next=master.m3u8", origin.local_addr().unwrap());
    let url = loopback_fixture_url(&upstream, HttpSourceOptions::default());
    let source = lookup_media_source(url.path()).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut player = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut gateway, _) = listener.accept().await.unwrap();
    let serve = async move { source.handle(None, &mut gateway, "GET", None).await.unwrap() };
    let transfer = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let _ = read_origin_request_raw(&mut socket).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n#EX").await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        socket.write_all(b"\xff").await.unwrap();
        // The rest of the binary payload and EOF have not arrived yet.
        let headers = read_origin_request_raw(&mut player).await;
        assert!(headers.contains("Content-Length: 10\r\n"));
        let mut prefix = [0; 4];
        player.read_exact(&mut prefix).await.unwrap();
        assert_eq!(&prefix, b"#EX\xff");
        socket.write_all(b"\0\xfeisom").await.unwrap();
        let mut tail = Vec::new();
        player.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"\0\xfeisom");
    };
    timeout(Duration::from_secs(5), async { tokio::join!(serve, transfer) }).await.unwrap();
    remove_media_sources([url.path().strip_prefix("/stream/").unwrap().to_string()]);
}

#[tokio::test]
async fn query_playlist_head_skips_the_body_and_does_not_advertise_the_original_length() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/download?file=master.m3u8", origin.local_addr().unwrap());
    let lease = cast_fixture(Url::parse(&url).unwrap(), HttpSourceOptions::default());
    let request = format!("HEAD {} HTTP/1.1\r\nHost: receiver\r\n\r\n", lease.media_path());
    let fetch = send_lan_media_request(CAST_RECEIVER_IP, &request);
    tokio::pin!(fetch);
    timeout(Duration::from_secs(5), async {
        let mut socket = tokio::select! {
            accepted = origin.accept() => accepted.unwrap().0,
            _ = &mut fetch => panic!("HEAD finished before the origin responded"),
        };
        let _ = read_origin_request_raw(&mut socket).await;
        let manifest = "#EXTM3U\nsegment.ts\n";
        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\n\r\n", manifest.len());
        socket.write_all(headers.as_bytes()).await.unwrap();
        let head = timeout(Duration::from_secs(1), fetch).await.unwrap();
        assert_eq!(request_header(&head, "content-length"), None);
        assert_eq!(request_header(&head, "accept-ranges"), None);
        assert_eq!(response_body(&head), "");
        drop(socket);
        let serve = async {
            let (mut socket, _) = origin.accept().await.unwrap();
            let _ = read_origin_request_raw(&mut socket).await;
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(manifest.as_bytes()).await.unwrap();
        };
        let path = lease.media_path();
        let ((), get) = tokio::join!(serve, get_cast_source(&path));
        let body = response_body(&get);
        assert!(body.contains(&format!("/cast/{}/resource/", lease.token)));
        assert_eq!(request_header(&get, "content-length").unwrap().parse::<usize>().unwrap(), body.len());
        assert_eq!(request_header(&get, "accept-ranges"), None);
    }).await.unwrap();
    revoke_cast_media_session(&lease.session_id);
}

#[tokio::test]
async fn query_playlist_waits_for_a_slow_split_header_and_rewrites_the_segment() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream = format!("http://{}/download?file=master.m3u8", origin.local_addr().unwrap());
    let master = loopback_fixture_url(&upstream, hls_auth_options());
    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        assert_origin_auth(&read_origin_request_raw(&mut socket).await);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n#EX").await.unwrap();
        tokio::time::sleep(Duration::from_millis(2250)).await;
        socket.write_all(b"TM3U\nsegment.ts\n").await.unwrap();
        socket.shutdown().await.unwrap();
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert!(request.starts_with("GET /segment.ts "));
        assert_origin_auth(&request);
        reply(&mut socket, "200 OK", "", "media").await;
    };
    let playback = async {
        let response = get_loopback_source(master.path()).await;
        let segment = Url::parse(response_body(&response).lines().nth(1).unwrap()).unwrap();
        assert_eq!(segment.origin(), master.origin());
        assert_eq!(response_body(&get_loopback_source(segment.path()).await), "media");
        remove_media_sources([master, segment].map(|url| url.path().trim_start_matches("/stream/").into()));
    };
    timeout(Duration::from_secs(6), async { tokio::join!(serve, playback) }).await.unwrap();
}
