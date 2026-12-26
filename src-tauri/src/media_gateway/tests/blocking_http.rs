use super::super::{send_blocking_http_request, HttpRequestError, HttpSourceOptions, HttpUpstream};
use super::read_origin_request_raw;
use reqwest::{Method, StatusCode};
use std::io::Read;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use url::Url;

#[tokio::test]
async fn resolver_avio_refuses_private_redirects_and_fallback_tracks() {
    // A loopback proxy lets us exercise the real redirect loop without contacting the public host.
    let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = proxy.local_addr().unwrap();
    let read = tokio::task::spawn_blocking(move || {
        let client = reqwest::blocking::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{address}")).unwrap())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build().unwrap();
        let upstream = HttpUpstream::new(Url::parse("http://1.1.1.1/video").unwrap(),
            HttpSourceOptions { public_only: true, ..Default::default() });
        let fallback = upstream.audio_fallback(&crate::ytdlp::AudioFallback {
            url: Url::parse("http://127.0.0.1/audio").unwrap(), headers: vec![], available_at: None, expires_at: None,
        });
        for track in [&upstream, fallback.upstream.as_ref()] {
            let result = send_blocking_http_request(
                &client, Method::GET, track, Some("bytes=0-"), None, Duration::from_secs(2), || false,
            );
            assert!(matches!(result, Err(HttpRequestError::Policy(reason)) if reason.contains("public")));
        }
    });
    let serve = async {
        let (mut socket, _) = proxy.accept().await.unwrap();
        assert!(read_origin_request_raw(&mut socket).await.starts_with("GET http://1.1.1.1/video "));
        socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/video\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await.unwrap();
    };
    timeout(Duration::from_secs(5), async {
        let ((), read) = tokio::join!(serve, read);
        read.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn blocking_range_body_can_outlast_the_headers_deadline() {
    let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = Url::parse(&format!("http://{}/video", origin.local_addr().unwrap())).unwrap();
    let headers_timeout = Duration::from_millis(300);
    let (first_byte_read, wait_for_first_byte) = oneshot::channel();

    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let request = read_origin_request_raw(&mut socket).await;
        assert_eq!(request.lines().next(), Some("GET /video HTTP/1.1"));
        assert!(request.lines().any(|line| line.eq_ignore_ascii_case("range: bytes=4-6")));
        socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-6/7\r\nContent-Length: 3\r\nConnection: close\r\n\r\na")
            .await.unwrap();
        wait_for_first_byte.await.unwrap();

        // Body reads get the client's idle timeout even after the header deadline passes.
        for chunk in [b"b", b"c"] {
            sleep(Duration::from_millis(450)).await;
            socket.write_all(chunk).await.unwrap();
        }
    };
    let read = tokio::task::spawn_blocking(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .build()
            .unwrap();
        let upstream = HttpUpstream::new(url, HttpSourceOptions::default());
        let mut response = send_blocking_http_request(
            &client, Method::GET, &upstream, Some("bytes=4-6"), None, headers_timeout, || false,
        ).unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let mut body = vec![0];
        response.read_exact(&mut body).unwrap();
        first_byte_read.send(()).unwrap();
        response.read_to_end(&mut body).unwrap();
        assert_eq!(body, b"abc");
    });

    timeout(Duration::from_secs(5), async {
        let ((), read) = tokio::join!(serve, read);
        read.unwrap();
    }).await.unwrap();
}
