use super::backends::{HttpMediaSourceBackend, LocalFileMediaSourceBackend};
use super::cast::cast_media_leases;
use super::lease::{CastMediaLease, ResourceRegistration};
use super::registry::{media_source_registry, register_cast_media_source};
use super::router::handle_lan_connection_with_context;
use super::{cast_local_file_tail_delivery, revoke_cast_media_session, HttpSourceOptions};
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const RECEIVER_IP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

struct LocalCastFixture {
    directory: PathBuf,
    file: PathBuf,
    lease: CastMediaLease,
}

impl LocalCastFixture {
    fn new() -> Self {
        Self::with_contents(b"0123456789abcdef")
    }

    fn with_contents(contents: &[u8]) -> Self {
        let directory = std::env::temp_dir().join(format!("soia-local-cast-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let file = directory.join("fixture.mp4");
        fs::write(&file, contents).unwrap();
        let backend = LocalFileMediaSourceBackend::new(&file).unwrap();
        let source_id = register_cast_media_source(Arc::new(backend)).unwrap();
        let lease = CastMediaLease::new(
            uuid::Uuid::new_v4().to_string(), source_id, RECEIVER_IP, Duration::from_secs(60),
        );
        cast_media_leases().lock().unwrap().insert(lease.clone()).unwrap();
        Self { directory, file, lease }
    }

    fn tail_delivery(&self) -> Option<u64> {
        cast_local_file_tail_delivery(&self.lease.session_id)
    }

    async fn request(&self, method: &str, range: Option<&str>) -> (String, Result<(), String>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut request = format!("{method} {} HTTP/1.1\r\nHost: receiver\r\n", self.lease.media_path());
        if let Some(range) = range {
            request.push_str(&format!("Range: {range}\r\n"));
        }
        request.push_str("\r\n");
        let serve = handle_lan_connection_with_context(stream, RECEIVER_IP, None);
        let transfer = async {
            client.write_all(request.as_bytes()).await.unwrap();
            client.shutdown().await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            response
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(transfer, serve) }).await.unwrap()
    }
}

impl Drop for LocalCastFixture {
    fn drop(&mut self) {
        revoke_cast_media_session(&self.lease.session_id);
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[tokio::test]
async fn local_cast_serves_head_ranges_and_unsatisfiable_range() {
    let cast = LocalCastFixture::new();
    let (head, handled) = cast.request("HEAD", None).await;
    handled.unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(head.contains("Content-Length: 16\r\n"));
    assert!(head.ends_with("\r\n\r\n"));

    let (bounded, handled) = cast.request("GET", Some("bytes=4-7")).await;
    handled.unwrap();
    assert!(bounded.starts_with("HTTP/1.1 206 Partial Content\r\n"));
    assert!(bounded.contains("Content-Range: bytes 4-7/16\r\n"));
    assert!(bounded.ends_with("\r\n\r\n4567"));

    let (suffix, handled) = cast.request("GET", Some("bytes=-3")).await;
    handled.unwrap();
    assert!(suffix.starts_with("HTTP/1.1 206 Partial Content\r\n"));
    assert!(suffix.contains("Content-Range: bytes 13-15/16\r\n"));
    assert!(suffix.ends_with("\r\n\r\ndef"));

    let (unsatisfiable, handled) = cast.request("GET", Some("bytes=16-")).await;
    handled.unwrap();
    assert!(unsatisfiable.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert!(unsatisfiable.contains("Content-Range: bytes */16\r\n"));
    assert!(unsatisfiable.ends_with("\r\n\r\n"));
}

fn mp4_contents() -> Vec<u8> {
    [
        b"\0\0\0\x20ftypisom0000isom0000mp410000".as_slice(),
        b"\0\0\0\x08free",
        b"\0\0\0\x10mdat01234567",
        b"\0\0\0\x0cmoovmeta",
    ].concat()
}

#[tokio::test]
async fn local_cast_tail_delivery_requires_complete_media_payload_and_file_tail() {
    let cast = LocalCastFixture::with_contents(&mp4_contents());
    let (head, handled) = cast.request("HEAD", Some("bytes=48-")).await;
    handled.unwrap();
    assert!(head.starts_with("HTTP/1.1 206 Partial Content\r\n"));
    assert_eq!(cast.tail_delivery(), None);

    for range in ["bytes=56-", "bytes=49-", "bytes=48-55"] {
        let (response, handled) = cast.request("GET", Some(range)).await;
        handled.unwrap();
        assert!(response.starts_with("HTTP/1.1 206 Partial Content\r\n"));
        assert_eq!(cast.tail_delivery(), None, "invalid delivery evidence for {range}");
    }

    let (response, handled) = cast.request("GET", Some("bytes=48-")).await;
    handled.unwrap();
    assert!(response.starts_with("HTTP/1.1 206 Partial Content\r\n"));
    assert!(response.ends_with("\r\n\r\n01234567\0\0\0\x0cmoovmeta"));
    let first = cast.tail_delivery().unwrap();

    cast.request("HEAD", None).await.1.unwrap();
    assert_eq!(cast.tail_delivery(), Some(first));

    let (rejected, handled) = cast.request("GET", Some("bytes=68-")).await;
    handled.unwrap();
    assert!(rejected.starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert_eq!(cast.tail_delivery(), None);

    cast.request("GET", None).await.1.unwrap();
    assert_ne!(cast.tail_delivery().unwrap(), first);
    fs::remove_file(&cast.file).unwrap();
    let (response, handled) = cast.request("GET", None).await;
    assert!(response.is_empty());
    assert_eq!(handled.unwrap_err(), "cast local media file is no longer available");
    assert_eq!(cast.tail_delivery(), None);
}

#[tokio::test]
async fn local_cast_get_invalidates_delivery_before_the_handler_is_polled() {
    let cast = LocalCastFixture::with_contents(&mp4_contents());
    cast.request("GET", Some("bytes=48-")).await.1.unwrap();
    let completed = cast.tail_delivery().unwrap();
    let backend = media_source_registry().lock().unwrap().get(&cast.lease.source_id).unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut stream, _) = listener.accept().await.unwrap();

    let head = backend.handle(None, &mut stream, "HEAD", None);
    assert_eq!(cast.tail_delivery(), Some(completed));
    drop(head);

    let abandoned_get = backend.handle(None, &mut stream, "GET", Some("bytes=48-"));
    assert_eq!(cast.tail_delivery(), None);
    drop(abandoned_get);
    assert_eq!(cast.tail_delivery(), None);

    cast.request("GET", Some("bytes=48-")).await.1.unwrap();
    assert_ne!(cast.tail_delivery().unwrap(), completed);
}

#[tokio::test]
async fn cast_tail_delivery_only_uses_the_active_lease_primary() {
    let cast = LocalCastFixture::with_contents(&mp4_contents());
    cast.request("GET", Some("bytes=48-")).await.1.unwrap();
    assert!(cast.tail_delivery().is_some());

    let http = HttpMediaSourceBackend::new(
        "https://media.example/primary.mp4".parse().unwrap(), HttpSourceOptions::default(),
    );
    let source_id = register_cast_media_source(Arc::new(http)).unwrap();
    let lease = CastMediaLease::new(
        uuid::Uuid::new_v4().to_string(), source_id, RECEIVER_IP, Duration::from_secs(60),
    );
    {
        let mut leases = cast_media_leases().lock().unwrap();
        leases.insert(lease.clone()).unwrap();
        assert!(matches!(leases.register_resource(
            &lease.token, "test-child".to_string(), cast.lease.source_id.clone(),
        ), ResourceRegistration::Registered));
    }
    assert_eq!(cast_local_file_tail_delivery(&lease.session_id), None);
    revoke_cast_media_session(&cast.lease.session_id);
    assert_eq!(cast.tail_delivery(), None);
    revoke_cast_media_session(&lease.session_id);
}
