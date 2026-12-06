use super::super::{send_blocking_http_request, HttpSourceOptions, HttpUpstream};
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
