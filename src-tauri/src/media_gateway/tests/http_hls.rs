use super::{read_origin_request_raw, send_lan_media_request, CastMediaLease};
use crate::media_gateway::backends::HttpMediaSourceBackend;
use crate::media_gateway::cast::{cast_media_leases, CastMediaEndpoint};
use crate::media_gateway::http::request::send_http_request;
use crate::media_gateway::listener::LOOPBACK_MEDIA_BASE_URL;
use crate::media_gateway::registry::{register_media_source, remove_media_sources};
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
    let source_id = register_media_source(Arc::new(backend)).unwrap();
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
    assert!(path.starts_with("/stream/"));
    let source = lookup_media_source(path).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut player = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut gateway, _) = listener.accept().await.unwrap();
    let serve = async move { source.handle(None, &mut gateway, "GET", None).await.unwrap() };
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
