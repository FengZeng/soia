use super::*;
use crate::media_gateway::{tests::read_origin_request, HttpSourceOptions, MediaSourceBackend};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const VIDEO: &str = "https://rr4---sn-example.googlevideo.com/videoplayback?id=abc&itag=137&mime=video%2Fmp4&clen=453792272&lmt=123";
const AUDIO: &str = "https://rr4---sn-example.googlevideo.com/videoplayback?id=def&itag=251&mime=audio%2Fwebm&clen=22075663";

#[test]
fn only_resolved_youtube_vod_opts_in_and_keeps_track_sizes_separate() {
    use crate::media_gateway::{listener::LOOPBACK_MEDIA_BASE_URL, registry::remove_media_sources, router::lookup_media_source};
    LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".into());
    let media = crate::ytdlp::youtube_test_media(VIDEO, AUDIO, false);
    for (retry, expected) in [(media.retry.as_ref(), [Some("video"), Some("audio")]), (None, [None, None])] {
        let urls = crate::media_gateway::create_loopback_media_urls(&media.streams, retry).unwrap();
        assert_eq!(urls.len(), 2);
        let mut tokens = vec![];
        for (url, kind) in urls.iter().zip(expected) {
            let path = Url::parse(url).unwrap().path().to_string();
            assert_eq!(lookup_media_source(&path).unwrap().youtube_track(), kind);
            tokens.push(path.strip_prefix("/stream/").unwrap().to_string());
        }
        remove_media_sources(tokens);
    }
    let direct = HttpMediaSourceBackend::new(VIDEO.parse().unwrap(), Default::default());
    assert_eq!(direct.youtube_track(), None);
    for invalid in [
        VIDEO.replace("googlevideo.com", "googlevideo.com.example.org"),
        VIDEO.replace("googlevideo.com", "bilivideo.com"),
        VIDEO.replace("/videoplayback", "/playlist.m3u8"),
        VIDEO.replace("clen=", "unknown="), VIDEO.replace("id=abc", "id="),
        format!("{VIDEO}&range=1-2"), format!("{VIDEO}&sq=10"), format!("{VIDEO}&live=1"),
    ] {
        assert!(Track::from_url(&invalid.parse().unwrap()).is_none());
    }
    let video = Track::from_url(&VIDEO.parse().unwrap()).unwrap();
    let audio = Track::from_url(&AUDIO.parse().unwrap()).unwrap();
    assert_eq!(video.plan("GET", Some("bytes=92226700-")).unwrap().first_header(), "bytes=92226700-95372427");
    assert_eq!(audio.plan("GET", None).unwrap().first_header(), "bytes=0-262143");
    assert_eq!(audio.plan("GET", Some("bytes=22075660-")).unwrap().first_header(), "bytes=22075660-22075662");
    assert!(video.plan("HEAD", None).is_none());
    for value in ["bytes=0-1", "bytes=8-3", "bytes=-12", "bytes=1-2,4-5", "bytes=453792272-"] {
        assert!(video.plan("GET", Some(value)).is_none());
    }
}

#[test]
fn youtube_speeds_follow_the_active_edl_entry_and_track() {
    use crate::media_gateway::{begin_download_speed_activation, listener::LOOPBACK_MEDIA_BASE_URL,
        playback::PLAYBACK_TEST_LOCK, registry::remove_media_sources, router::lookup_media_source,
        stop_playback_sources, PlaybackEntries};
    let _lock = PLAYBACK_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    LOOPBACK_MEDIA_BASE_URL.get_or_init(|| "http://127.0.0.1:39001".into());
    let media = crate::mpv::adapt_resolved_media(crate::ytdlp::youtube_test_media(VIDEO, AUDIO, true)).unwrap();
    let tokens: Vec<_> = media.url.split("/stream/").skip(1)
        .map(|part| part.split(';').next().unwrap().to_owned()).collect();
    begin_download_speed_activation(&media.url).commit(Some(42));
    let mut entries = PlaybackEntries::default();
    entries.start(Some(42));
    assert_eq!(entries.youtube_kbps(), (Some(0.0), Some(0.0)));
    let video = lookup_media_source(&format!("/stream/{}", tokens[0])).unwrap();
    let now = Instant::now();
    let recorder = DownloadSpeedRecorder::new(video.download_speed_meter().clone());
    recorder.record_transfer(5000, now, now);
    crate::media_gateway::begin_download_speed_generation().unwrap().commit();
    assert_eq!(entries.sampled_rates(), (Some(0.0), (Some(0.0), Some(0.0))));
    let now = Instant::now();
    recorder.record_transfer(5000, now, now);
    let (total, (kbps, _)) = entries.sampled_rates();
    assert_eq!(total.map(|v| v * 0.008), kbps);
    let (video, audio) = entries.youtube_kbps();
    assert!(video.unwrap() > 0.0);
    assert_eq!(audio, Some(0.0));
    entries.start(Some(43));
    assert_eq!(entries.youtube_kbps(), (None, None));
    stop_playback_sources();
    remove_media_sources(tokens);
}

fn partial(range: &str, len: usize, body: &str) -> String {
    format!("HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: {len}\r\nContent-Range: bytes {range}/10\r\nConnection: close\r\n\r\n{body}")
}

fn forbidden() -> String {
    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
}

// Use a loopback origin with tiny chunks. The production URL gate is tested
// separately, without a test-only exception to the GoogleVideo allowlist.
async fn relay(
    request: Option<&str>, replies: &[(&str, String)],
) -> (String, Result<(), String>, Option<u16>) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/media", origin.local_addr().unwrap())).unwrap();
    let media = crate::ytdlp::youtube_test_media(url.as_str(), AUDIO, false);
    let watch = media.retry.unwrap().youtube_attempt().unwrap();
    let mut backend = HttpMediaSourceBackend::new(url, HttpSourceOptions {
        headers: vec![("User-Agent".into(), "test-player".into())],
        resolver_track: media.streams[0].resolver_track.clone(), ..Default::default()
    });
    backend.youtube = Some(Track { kind: "video", itag: 137, size: 10, chunk: 4 });
    let serve = async {
        for (range, response) in replies {
            let (mut socket, _) = origin.accept().await.unwrap();
            let req = read_origin_request(&mut socket).await;
            assert!(req.contains(&format!("\r\nrange: bytes={range}\r\n")), "{req}");
            assert!(req.contains("\r\nuser-agent: test-player\r\n"));
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        drop(origin);
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut player = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut gateway, _) = listener.accept().await.unwrap();
    let forward = async {
        let result = backend.handle(None, &mut gateway, "GET", request).await;
        drop(gateway);
        result
    };
    let mut response = String::new();
    let ((), result, read) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, forward, player.read_to_string(&mut response))
    }).await.unwrap();
    read.unwrap();
    (response, result, watch.denial_status())
}

#[tokio::test]
async fn contiguous_ranges_without_etag_preserve_full_seek_and_bounded_framing() {
    let (full, result, denied) = relay(None, &[
        ("0-3", partial("0-3", 4, "0123")), ("4-7", partial("4-7", 4, "4567")),
        ("8-9", partial("8-9", 2, "89")),
    ]).await;
    result.unwrap();
    assert_eq!(denied, None);
    assert!(full.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(full.contains("Content-Length: 10\r\n") && !full.contains("Content-Range:"));
    assert!(full.ends_with("\r\n\r\n0123456789"));
    for (range, last, end, data) in [("bytes=3-", "7-9", 9, "3456789"), ("bytes=3-8", "7-8", 8, "345678")] {
        let (seek, result, _) = relay(Some(range), &[
            ("3-6", partial("3-6", 4, "3456")), (last, partial(last, data.len()-4, &data[4..])),
        ]).await;
        result.unwrap();
        assert!(seek.starts_with("HTTP/1.1 206 Partial Content\r\n"));
        assert!(seek.contains(&format!("Content-Range: bytes 3-{end}/10\r\n")));
        assert!(seek.contains(&format!("Content-Length: {}\r\n", data.len())));
        assert!(seek.ends_with(&format!("\r\n\r\n{data}")));
    }
}

#[tokio::test]
async fn malformed_first_range_falls_back_before_sending_headers() {
    let (response, result, _) = relay(Some("bytes=2-"), &[
        ("2-5", partial("3-6", 4, "WRNG")), ("2-", partial("2-9", 8, "23456789")),
    ]).await;
    result.unwrap();
    assert!(response.ends_with("\r\n\r\n23456789"));
    assert_eq!(response.matches("HTTP/1.1").count(), 1);
}

#[tokio::test]
async fn truncated_segment_resumes_at_first_unwritten_byte_once() {
    let (response, result, _) = relay(Some("bytes=1-"), &[
        ("1-4", partial("1-4", 4, "1234")), ("5-8", partial("5-8", 4, "56")),
        ("7-", partial("7-9", 3, "789")),
    ]).await;
    result.unwrap();
    assert!(response.ends_with("\r\n\r\n123456789"));
}

#[tokio::test]
async fn inconsistent_segments_and_resume_never_append_unverified_bytes() {
    for invalid in [
        partial("4-7", 4, "FAIL").replace("/10", "/11"),
        partial("4-7", 4, "FAIL").replace("video/mp4", "audio/webm"),
        partial("4-7", 4, "FAIL").replace("Connection:", "ETag: \"new\"\r\nConnection:"),
        partial("4-7", 4, "FAIL").replace("Connection:", "Content-Encoding: gzip\r\nConnection:"),
    ] {
        let (response, result, _) = relay(None, &[
            ("0-3", partial("0-3", 4, "0123")), ("4-7", invalid),
            ("4-", partial("3-9", 7, "INVALID")),
        ]).await;
        assert!(result.is_err());
        assert!(response.ends_with("\r\n\r\n0123"));
    }
}

#[tokio::test]
async fn initial_and_midstream_denials_reach_the_original_attempt() {
    let (response, result, denied) = relay(None, &[("0-3", forbidden())]).await;
    result.unwrap();
    assert_eq!(denied, Some(403));
    assert!(response.starts_with("HTTP/1.1 403 "));
    let (response, result, denied) = relay(None, &[
        ("0-3", partial("0-3", 4, "0123")), ("4-7", forbidden()),
    ]).await;
    assert!(result.is_err());
    assert_eq!(denied, Some(403));
    assert!(response.ends_with("\r\n\r\n0123"));
}

#[tokio::test]
async fn range_probe_and_fallback_retries_share_one_diagnostic_without_disclosing_urls() {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/private", origin.local_addr().unwrap())).unwrap();
    let mut backend = HttpMediaSourceBackend::new(url, HttpSourceOptions::default());
    backend.youtube = Some(Track { kind: "video", itag: 137, size: 10, chunk: 4 });
    let log = std::sync::Arc::new(crate::diagnostics::PlaybackDiagnostics::new(drop, "1", None, None));
    log.requested(1, "local", None, None);
    let trace = log.gateway(1);
    let serve = async {
        let retry = "HTTP/1.1 503 Busy\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        for response in [retry.to_string(), partial("3-6", 4, "WRNG"), retry.to_string(), partial("2-9", 8, "23456789")] {
            let (mut socket, _) = origin.accept().await.unwrap();
            read_origin_request(&mut socket).await;
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    };
    let fetch = backend.fetch(None, "GET", Some("bytes=2-"), Some(&trace));
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(serve, fetch) }).await.unwrap();
    assert_eq!(result.unwrap().2.status().as_u16(), 206);
    let report = log.report();
    assert!(!report.contains("private"));
    let rows: Vec<serde_json::Value> = report.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let response = rows.iter().find(|r| r["event"] == "gateway.response").unwrap();
    assert_eq!(response["status"], 206);
    assert_eq!(response["retry_count"], 2);
    assert_eq!(response["last_retry_reason"], "retry_after");
    assert!(response["error_kind"].is_null() && response["gateway_status"].is_null());
    assert!(rows.iter().any(|r| r["event"] == "gateway.range_recovery" && r["reason"] == "range_rejected"));
}
