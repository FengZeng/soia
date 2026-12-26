pub(super) mod audio;
mod blocking_http;
mod http_hls;
mod http_responses;

use super::backends::LocalFileMediaSourceBackend;
use super::cast::{cast_media_leases, cleanup_expired_cast_media_leases};
use super::lease::{CastMediaLease, ResourceRegistration};
use super::registry::{media_source_registry, register_cast_media_source};
use super::router::handle_lan_connection_with_context;
use super::{revoke_cast_media_session, DownloadSpeedMeter, DownloadSpeedMeterHandle, MediaSourceBackend};
use futures_util::future::BoxFuture;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::AppHandle;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub(super) struct TestBackend {
    origin: String,
    meter: DownloadSpeedMeterHandle,
    pub(super) children: Vec<String>,
    remux_tail: Option<(u64, i64)>,
    remux_failure: Option<u64>,
}

impl TestBackend {
    pub(super) fn new(origin: &str) -> Self {
        Self {
            origin: origin.to_string(),
            meter: Arc::new(Mutex::new(DownloadSpeedMeter::default())),
            children: Vec::new(),
            remux_tail: None,
            remux_failure: None,
        }
    }
}

impl MediaSourceBackend for TestBackend {
    fn label(&self) -> &'static str { "test" }

    fn origin(&self) -> &str { &self.origin }

    fn download_speed_meter(&self) -> &DownloadSpeedMeterHandle { &self.meter }

    fn playlist_children(&self) -> Vec<String> { self.children.clone() }

    fn remux_tail_delivery(&self) -> Option<(u64, i64)> { self.remux_tail }

    fn remux_failure(&self) -> Option<u64> { self.remux_failure }

    fn handle<'a>(
        &'a self,
        _app_handle: Option<&'a AppHandle>,
        _stream: &'a mut TcpStream,
        _method: &'a str,
        _range: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

async fn send_lan_media_request(client_ip: IpAddr, request: &str) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(address).await.unwrap();
    let (server_stream, _) = listener.accept().await.unwrap();
    let server = tokio::spawn(async move {
        handle_lan_connection_with_context(server_stream, client_ip, None).await
    });

    client.write_all(request.as_bytes()).await.unwrap();
    client.shutdown().await.unwrap();
    let mut response = Vec::new();
    client.read_to_end(&mut response).await.unwrap();
    server.await.unwrap().unwrap();
    String::from_utf8(response).unwrap()
}

pub(super) async fn read_origin_request(socket: &mut TcpStream) -> String {
    read_origin_request_raw(socket).await.to_ascii_lowercase()
}

async fn read_origin_request_raw(socket: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(request).unwrap()
}

#[tokio::test]
async fn lan_local_file_endpoint_enforces_lease_and_range_contract() {
    let media_path = std::env::temp_dir().join(format!("soia-cast-{}.mp4", uuid::Uuid::new_v4()));
    std::fs::write(&media_path, b"0123456789abcdef").unwrap();
    let source_id = uuid::Uuid::new_v4().to_string();
    let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
    let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
    media_source_registry()
        .lock()
        .unwrap()
        .insert(source_id.clone(), Arc::new(LocalFileMediaSourceBackend::new(&media_path).unwrap()));
    let lease = CastMediaLease::new(
        session_id.clone(),
        source_id.clone(),
        receiver_ip,
        Duration::from_secs(60),
    );
    let media_path_url = lease.media_path();
    cast_media_leases().lock().unwrap().insert(lease).unwrap();

    let head = send_lan_media_request(
        receiver_ip,
        &format!("HEAD {media_path_url} HTTP/1.1\r\nHost: receiver\r\n\r\n"),
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(head.contains("Content-Length: 16\r\n"));
    assert!(head.ends_with("\r\n\r\n"));

    let range = send_lan_media_request(
        receiver_ip,
        &format!("GET {media_path_url} HTTP/1.1\r\nHost: receiver\r\nRange: bytes=4-7\r\n\r\n"),
    )
    .await;
    assert!(range.starts_with("HTTP/1.1 206 Partial Content\r\n"));
    assert!(range.contains("Content-Range: bytes 4-7/16\r\n"));
    assert!(range.ends_with("\r\n\r\n4567"));

    let unsatisfiable = send_lan_media_request(
        receiver_ip,
        &format!("GET {media_path_url} HTTP/1.1\r\nHost: receiver\r\nRange: bytes=16-\r\n\r\n"),
    )
    .await;
    assert!(unsatisfiable.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert!(unsatisfiable.contains("Content-Range: bytes */16\r\n"));

    let rejected = send_lan_media_request(
        IpAddr::V4(Ipv4Addr::new(192, 0, 2, 21)),
        &format!("GET {media_path_url} HTTP/1.1\r\nHost: receiver\r\n\r\n"),
    )
    .await;
    assert!(rejected.starts_with("HTTP/1.1 404 Not Found\r\n"));

    cast_media_leases().lock().unwrap().revoke_session(&session_id);
    media_source_registry().lock().unwrap().remove(&source_id);
    std::fs::remove_file(media_path).unwrap();
}

#[test]
fn remux_tail_delivery_only_uses_the_active_lease_primary() {
    let receiver = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let register = |tail| {
        let mut backend = TestBackend::new("https://example.test/video");
        backend.remux_tail = tail;
        register_cast_media_source(Arc::new(backend)).unwrap()
    };
    let evidence = Some((27, 555_000_000));
    let primary = register(evidence);
    let lease = CastMediaLease::new(
        uuid::Uuid::new_v4().to_string(), primary.clone(), receiver, Duration::from_secs(60),
    );
    let other = CastMediaLease::new(
        uuid::Uuid::new_v4().to_string(), register(None), receiver, Duration::from_secs(60),
    );
    {
        let mut leases = cast_media_leases().lock().unwrap();
        leases.insert(lease.clone()).unwrap();
        leases.insert(other.clone()).unwrap();
        assert!(matches!(leases.register_resource(
            &other.token, "test-child".to_string(), primary,
        ), ResourceRegistration::Registered));
    }
    assert_eq!(super::cast_remux_tail_delivery(&lease.session_id), evidence);
    assert_eq!(super::cast_local_file_tail_delivery(&lease.session_id), None);
    assert_eq!(super::cast_remux_tail_delivery(&other.session_id), None);
    revoke_cast_media_session(&lease.session_id);
    assert_eq!(super::cast_remux_tail_delivery(&lease.session_id), None);
    revoke_cast_media_session(&other.session_id);
}

fn remux_lease(session_id: &str, failure: Option<u64>, lifetime: Duration) -> CastMediaLease {
    let mut backend = TestBackend::new("https://example.test/media");
    backend.remux_failure = failure;
    let source = register_cast_media_source(Arc::new(backend)).unwrap();
    CastMediaLease::new(session_id.to_string(), source, IpAddr::V4(Ipv4Addr::LOCALHOST), lifetime)
}

pub(crate) fn register_failed_remux_for_test(session_id: &str, id: u64) {
    let active = remux_lease(session_id, Some(id), Duration::from_secs(60));
    cast_media_leases().lock().unwrap().insert(active).unwrap();
}

#[test]
fn remux_failure_requires_the_active_primary_and_cannot_follow_a_replaced_lease() {
    let session_id = uuid::Uuid::new_v4().to_string();
    register_failed_remux_for_test(&session_id, 31);
    assert_eq!(super::cast_remux_failure(&session_id), Some(31));
    assert_eq!(super::cast_remux_tail_delivery(&session_id), None);
    revoke_cast_media_session(&session_id);
    assert_eq!(super::cast_remux_failure(&session_id), None);

    let replacement = remux_lease(&session_id, None, Duration::from_secs(60));
    let mut child = TestBackend::new("https://example.test/child");
    child.remux_failure = Some(32);
    let child = register_cast_media_source(Arc::new(child)).unwrap();
    {
        let mut leases = cast_media_leases().lock().unwrap();
        leases.insert(replacement.clone()).unwrap();
        assert!(matches!(leases.register_resource(
            &replacement.token, "failed-child".to_string(), child,
        ), ResourceRegistration::Registered));
    }
    assert_eq!(super::cast_remux_failure(&session_id), None);
    revoke_cast_media_session(&session_id);

    let expired = remux_lease(&session_id, Some(33), Duration::ZERO);
    cast_media_leases().lock().unwrap().insert(expired).unwrap();
    assert_eq!(super::cast_remux_failure(&session_id), None);
    revoke_cast_media_session(&session_id);
}

#[test]
fn cast_session_revocation_releases_primary_and_child_media_sources() {
    let primary_source = uuid::Uuid::new_v4().to_string();
    let child_source = uuid::Uuid::new_v4().to_string();
    let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
    let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
    {
        let mut sources = media_source_registry().lock().unwrap();
        sources.insert(primary_source.clone(), Arc::new(TestBackend::new("https://example.test/master.m3u8")));
        sources.insert(child_source.clone(), Arc::new(TestBackend::new("https://example.test/segment.ts")));
    }
    let lease = CastMediaLease::new(
        session_id.clone(),
        primary_source.clone(),
        receiver_ip,
        Duration::from_secs(60),
    );
    let lease_token = lease.token.clone();
    cast_media_leases().lock().unwrap().insert(lease).unwrap();
    assert!(matches!(cast_media_leases()
        .lock()
        .unwrap()
        .register_resource(
            &lease_token,
            "https://example.test/segment.ts".to_string(),
            child_source.clone(),
        ),
        ResourceRegistration::Registered,
    ));

    revoke_cast_media_session(&session_id);

    let mut sources = media_source_registry().lock().unwrap();
    assert!(sources.get(&primary_source).is_none());
    assert!(sources.get(&child_source).is_none());
}

#[test]
fn expired_cast_lease_releases_its_media_source() {
    let source_id = uuid::Uuid::new_v4().to_string();
    let session_id = format!("test-session-{}", uuid::Uuid::new_v4());
    let receiver_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
    media_source_registry()
        .lock()
        .unwrap()
        .insert(source_id.clone(), Arc::new(TestBackend::new("https://example.test/expired.mp4")));
    cast_media_leases()
        .lock()
        .unwrap()
        .insert(CastMediaLease::new(
            session_id,
            source_id.clone(),
            receiver_ip,
            Duration::ZERO,
        ))
        .unwrap();

    cleanup_expired_cast_media_leases();

    assert!(media_source_registry().lock().unwrap().get(&source_id).is_none());
}

// For isolated, opt-in tests that play media through the real loopback router without Tauri.
pub(crate) async fn loopback_for_test() -> tokio::task::JoinHandle<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    super::listener::LOOPBACK_MEDIA_BASE_URL.set(url).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(super::router::handle_connection_with_context(stream, None));
        }
    })
}
