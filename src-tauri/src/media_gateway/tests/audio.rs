//! Both the loopback relay and the blocking FFmpeg reader must use the
//! selected track's own URL, headers and length on every subsequent request.
use super::read_origin_request;
use crate::ytdlp::AudioFallback;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use url::Url;

pub(in crate::media_gateway) async fn origin(
    steps: &'static [(&str, &str, u16)],
) -> (Url, Vec<AudioFallback>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary = Url::parse(&format!("http://{}/high", listener.local_addr().unwrap())).unwrap();
    let alternatives = ["medium", "low"].map(|track| AudioFallback {
        url: primary.join(track).unwrap(),
        headers: vec![("User-Agent".into(), format!("{track}-agent"))],
        available_at: None,
        expires_at: None,
    });
    let server = tokio::spawn(async move {
        for &(track, range, status) in steps {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await.unwrap().unwrap();
            let request = read_origin_request(&mut stream).await;
            assert!(request.starts_with(&format!("get /{track} http/1.1\r\n")), "{request}");
            if track != "high" {
                assert!(request.contains(&format!("\r\nuser-agent: {track}-agent\r\n")));
                assert!(!request.contains("\r\ncookie:"));
            }
            if range.is_empty() {
                assert!(!request.contains("\r\nrange:"));
            } else {
                assert!(request.contains(&format!("\r\nrange: bytes={range}\r\n")), "{request}");
            }
            let content = match track { "high" => "HIGHER", "medium" => "MID", _ => "lo" };
            let (head, body) = match status {
                200 => ("200 OK".into(), content),
                206 => {
                    let (start, end) = range.split_once('-').unwrap();
                    let start = start.parse::<usize>().unwrap();
                    let end = end.parse::<usize>().unwrap_or(content.len() - 1);
                    (format!("206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}", content.len()),
                        &content[start..=end])
                }
                403 => ("403 Forbidden".into(), ""),
                404 => ("404 Not Found".into(), ""),
                _ => unreachable!(),
            };
            let response = format!(
                "HTTP/1.1 {head}\r\nContent-Type: audio/mp4\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (primary, alternatives.into(), server)
}
