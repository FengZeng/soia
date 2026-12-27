//! A playback-scoped loopback origin. mpv never receives the controller's URL.
//! Redirects and HLS child resources go through the same DNS and address policy.
mod diagnostics;
mod resume;
#[cfg(test)]
mod regression;

use diagnostics::{RelayState, Transfer};
use super::soap::Fault;
use axum::body::Body;
use axum::http::{header, HeaderMap, Method, Response, StatusCode};
use axum::response::IntoResponse;
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::{timeout, timeout_at, Instant};
use url::{Host, Url};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_PLAYLIST: usize = 2 * 1024 * 1024;
const MAX_RESOURCES: usize = 16384;

pub(super) fn parse_uri(raw: &str) -> Result<Url, Fault> {
    if raw.len() > 8192 || raw.chars().any(|c| c.is_control() || c == '\\') { return Err(716); }
    let url = Url::parse(raw).map_err(|_| 716u16)?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty()
        || url.password().is_some() || url.port() == Some(0) || url.fragment().is_some() {
        return Err(716);
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if permitted_ip(ip) => {}
        Some(Host::Domain(name)) if name.trim_end_matches('.') != "localhost"
            && !name.trim_end_matches('.').ends_with(".localhost") => {}
        _ => return Err(716),
    }
    Ok(url)
}

fn permitted_ip(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_link_local() && (1..224).contains(&ip.octets()[0])
}

async fn addresses(url: &Url) -> Result<Vec<SocketAddr>, ()> {
    let local = if_addrs::get_if_addrs().map_err(|_| ())?;
    let host = url.host_str().ok_or(())?;
    let port = url.port_or_known_default().ok_or(())?;
    let resolved = tokio::net::lookup_host((host, port)).await.map_err(|_| ())?;
    let allowed: Vec<_> = resolved.filter(|addr| match addr.ip() {
        IpAddr::V4(ip) => permitted_ip(ip) && !local.iter().any(|nic| nic.ip() == ip),
        _ => false,
    }).collect();
    if allowed.is_empty() { return Err(()); }
    Ok(allowed)
}

pub(super) async fn validate(url: &Url) -> Result<(), Fault> {
    timeout(Duration::from_secs(2), addresses(url)).await.ok()
        .and_then(Result::ok).map(|_| ()).ok_or(716)
}

type Fetch = Arc<dyn Fn(Url, HeaderMap, usize) -> futures_util::future::BoxFuture<'static, Result<reqwest::Response, ()>> + Send + Sync>;

async fn fetch(mut url: Url, mut headers: HeaderMap, id: usize) -> Result<reqwest::Response, ()> {
    for _ in 0..=4 {
        // Pin this request to the checked addresses. Do not trust a second DNS
        // resolution, proxy settings, browser credentials or ambient cookies.
        let addrs = addresses(&url).await.inspect_err(|_| {
            log::debug!("DLNA relay address validation failed id={id}");
        })?;
        let client = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(url.host_str().ok_or(())?, &addrs)
            .connect_timeout(Duration::from_secs(5)).read_timeout(TIMEOUT)
            .build().map_err(|_| ())?;
        let response = client.get(url.clone()).headers(headers.clone()).send().await.map_err(|error| {
            log::debug!("DLNA relay send failed id={id} kind={}", diagnostics::error_kind(&error));
        })?;
        if !response.status().is_redirection() { return Ok(response); }
        // A validator belongs to the resource that supplied it.
        headers.remove(header::IF_RANGE);
        let target = response.headers().get(header::LOCATION).ok_or(())?.to_str().map_err(|_| ())?;
        url = parse_uri(url.join(target).map_err(|_| ())?.as_str()).map_err(|_| ())?;
    }
    Err(())
}

#[derive(Default)]
struct Resources {
    paths: HashMap<(Url, u8, &'static str), String>,
    targets: HashMap<String, (Url, u8)>,
}

// Restrict the root to the binary formats advertised by GetProtocolInfo.
// Text formats such as concat, DASH and arbitrary playlists must never be
// passed through to a second, unrestricted resolver.
// FLV v1, audio and/or video, nine-byte header and PreviousTagSize0.
// Do not trust a .flv suffix or an HTTP content type in place of the bytes.
fn flv_header(data: &[u8]) -> bool {
    matches!(data, [b'F', b'L', b'V', 1, 1 | 4 | 5, 0, 0, 0, 9, 0, 0, 0, 0, ..])
}

fn media_header(data: &[u8]) -> bool {
    matches!(data.get(4..8), Some(b"ftyp" | b"moov" | b"free" | b"mdat" | b"wide"))
        || matches!(data.get(..4), Some(b"OggS" | b"fLaC" | b"RIFF"))
        || data.starts_with(b"ID3") || data.first() == Some(&0x47)
        || (data.first() == Some(&0xff) && data.get(1).is_some_and(|b| b & 0xe0 == 0xe0))
}

struct Origin {
    base: String,
    resources: Mutex<Resources>,
    live: Arc<AtomicBool>,
    stats: RelayState,
    fetch: Fetch,
}

impl Origin {
    fn register(&self, url: Url, depth: u8, suffix: &'static str) -> Result<String, ()> {
        let mut resources = self.resources.lock().map_err(|_| ())?;
        // Live playlists repeat most segments on every reload.
        let key = (url.clone(), depth, suffix);
        if let Some(path) = resources.paths.get(&key) { return Ok(format!("{}{path}", self.base)); }
        if resources.targets.len() >= MAX_RESOURCES { return Err(()); }
        let path = format!("/{}.{suffix}", Uuid::new_v4().simple());
        resources.paths.insert(key, path.clone());
        resources.targets.insert(path.clone(), (url, depth));
        Ok(format!("{}{path}", self.base))
    }

    fn child(&self, parent: &Url, reference: &str, depth: u8, playlist: bool) -> Result<String, ()> {
        if reference.is_empty() || reference.contains("{$") { return Err(()); }
        let url = parent.join(reference).map_err(|_| ())?;
        let url = parse_uri(url.as_str()).map_err(|_| ())?;
        let suffix = if playlist { "m3u8" } else {
            match url.path().rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
                "mp4" => "mp4", "m4s" => "m4s", "m4a" => "m4a", "aac" => "aac",
                "mp3" => "mp3", "vtt" => "vtt", "key" => "key", _ => "ts",
            }
        };
        self.register(url, depth + 1, suffix)
    }

    fn playlist(&self, parent: &Url, bytes: &[u8], depth: u8) -> Result<String, ()> {
        if bytes.len() > MAX_PLAYLIST || depth >= 4 { return Err(()); }
        let text = std::str::from_utf8(bytes).map_err(|_| ())?.trim_start_matches('\u{feff}');
        if text.lines().next().map(str::trim) != Some("#EXTM3U") { return Err(()); }
        let mut metadata = crate::hls::ParsedPlaylistMetadata::default();
        let mut result = String::new();
        let mut variant = false;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if line.len() > 16384 || line.chars().any(|c| c.is_control()) { return Err(()); }
            if !line.starts_with('#') {
                result.push_str(&self.child(parent, line, depth, variant)?);
                variant = false;
            } else {
                metadata.observe_tag(line);
                let tag = line.split(':').next().unwrap_or("");
                match tag {
                    "#EXT-X-STREAM-INF" => variant = true,
                    "#EXT-X-KEY" | "#EXT-X-MAP" | "#EXT-X-MEDIA" |
                    "#EXT-X-I-FRAME-STREAM-INF" | "#EXT-X-SESSION-KEY" => {
                        if let Some((prefix, rest)) = line.split_once("URI=\"") {
                            let (reference, suffix) = rest.split_once('"').ok_or(())?;
                            if !prefix.ends_with([',', ':']) || prefix.to_ascii_uppercase().contains("URI") || suffix.to_ascii_uppercase().contains("URI") {
                                return Err(());
                            }
                            let child = self.child(parent, reference, depth,
                                matches!(tag, "#EXT-X-MEDIA" | "#EXT-X-I-FRAME-STREAM-INF"))?;
                            result.push_str(&format!("{prefix}URI=\"{child}\"{suffix}\n"));
                            continue;
                        }
                        if line.to_ascii_uppercase().contains("URI") { return Err(()); }
                    }
                    "#EXTM3U" | "#EXTINF" | "#EXT-X-VERSION" | "#EXT-X-TARGETDURATION" |
                    "#EXT-X-MEDIA-SEQUENCE" | "#EXT-X-ENDLIST" | "#EXT-X-PLAYLIST-TYPE" |
                    "#EXT-X-DISCONTINUITY" | "#EXT-X-DISCONTINUITY-SEQUENCE" |
                    "#EXT-X-INDEPENDENT-SEGMENTS" | "#EXT-X-PROGRAM-DATE-TIME" |
                    "#EXT-X-BYTERANGE" | "#EXT-X-GAP" => {}
                    _ => continue,
                }
                result.push_str(line);
            }
            result.push('\n');
        }
        if !metadata.has_hls_tags { return Err(()); }
        if metadata.live_status() == Some(true) { self.live.store(true, Ordering::Relaxed); }
        Ok(result)
    }

    async fn serve(&self, method: Method, path: &str, incoming: HeaderMap, transfer: &mut Transfer) -> Result<Response<Body>, ()> {
        if method != Method::GET && method != Method::HEAD { return Err(()); }
        let (url, depth) = self.resources.lock().map_err(|_| ())?.targets.get(path).cloned().ok_or(())?;
        let mut headers = HeaderMap::new();
        let mut from_start = true;
        if let Some(range) = incoming.get(header::RANGE) {
            let range = range.to_str().map_err(|_| ())?;
            if !range.starts_with("bytes=") || range.contains(',') || range.len() > 64 { return Err(()); }
            from_start = range.starts_with("bytes=0-");
            headers.insert(header::RANGE, range.parse().map_err(|_| ())?);
        }
        let media = method == Method::GET && depth == 0 && !path.ends_with(".m3u8");
        transfer.stage = "fetch";
        // Only single-file GETs supersede earlier requests. HLS reads several
        // resources concurrently and HEAD is only a probe.
        let deadline = Instant::now() + TIMEOUT;
        let opening = timeout_at(deadline, (self.fetch)(url, headers, transfer.id));
        let result = if media {
            let request = transfer.pending_media();
            let result = opening.await;
            if !matches!(&result, Ok(Ok(response)) if response.status() == StatusCode::RANGE_NOT_SATISFIABLE) {
                request.activate();
            }
            result
        } else { opening.await };
        let mut response = result.map_err(|_| transfer.timed_out = true)??;
        transfer.response(&response);
        transfer.stage = "upstream_status";
        if !response.status().is_success() {
            return Ok(response.status().into_response());
        }
        let mime = response.headers().get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
        // Snapshot the original response before a short prefix can trigger a
        // reconnect. The downstream range must never shrink on a retry.
        let status = response.status();
        let mut output = Response::builder().status(status);
        for key in [header::ACCEPT_RANGES, header::CONTENT_RANGE, header::CONTENT_LENGTH] {
            if let Some(value) = response.headers().get(&key) { output = output.header(key, value); }
        }
        let mut resume = if media {
            resume::Resume::new(&response, &self.fetch)
        } else { None };
        transfer.resumable = resume.is_some();
        // Each resumable read has its own reqwest read timeout. A total
        // deadline here would cancel recovery before the first retry.
        let resumable = resume.is_some();
        let mut prefix = Vec::new();
        let read_prefix = async {
            transfer.stage = "prefix";
            while prefix.len() < 16 {
                let Some(chunk) = resume::read(&mut response, transfer, &mut resume).await? else { break; };
                prefix.extend_from_slice(&chunk);
            }
            if path.ends_with(".m3u8") {
                transfer.stage = "playlist";
                while let Some(chunk) = transfer.read(&mut response, 0).await? {
                    if prefix.len() + chunk.len() > MAX_PLAYLIST { return Err(()); }
                    prefix.extend_from_slice(&chunk);
                }
            }
            Ok(())
        };
        if resumable { read_prefix.await?; }
        else { timeout_at(deadline, read_prefix).await.map_err(|_| transfer.timed_out = true)??; }
        if path.ends_with(".m3u8") {
            let body = self.playlist(response.url(), &prefix, depth)?;
            return Ok(([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], body).into_response());
        }
        transfer.stage = "media_header";
        if mime.contains("mpegurl") || prefix.starts_with(b"#EXTM3U") || prefix.starts_with(b"\xef\xbb\xbf#EXTM3U") {
            return Err(());
        }
        if depth == 0 && (from_start || status == StatusCode::OK) {
            if flv_header(&prefix) {
                // HTTP-FLV live servers ignore the initial bytes=0- request and
                // stream without a final size. Keep range-capable recordings seekable.
                let headers = response.headers();
                let live = response.status() == StatusCode::OK
                    && !headers.contains_key(header::CONTENT_LENGTH)
                    && !headers.contains_key(header::CONTENT_RANGE)
                    && !headers.get(header::ACCEPT_RANGES).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"bytes"));
                self.live.store(live, Ordering::Relaxed);
                log::debug!("DLNA receiver recognized HTTP-FLV live={live}");
            } else if !media_header(&prefix) {
                let kind = match prefix.as_slice() {
                    [] => "empty",
                    [b'F', b'L', b'V', ..] => "invalid FLV",
                    [0x1f, 0x8b, ..] => "gzip",
                    [b'<' | b'{' | b'[', ..] => "text",
                    _ => "unknown",
                };
                log::debug!("DLNA receiver rejected media header ({kind})");
                return Err(());
            }
        }
        transfer.stage = "body";
        let state = (response, transfer.clone(), resume);
        let chunks = stream::once(async move { Ok::<_, std::io::Error>(prefix) })
            .chain(stream::try_unfold(state, |(mut response, mut transfer, mut resume)| async move {
                let bytes = resume::read(&mut response, &mut transfer, &mut resume).await.map_err(|_| {
                    transfer.mark_failed();
                    std::io::Error::other("media read failed")
                })?;
                Ok(bytes.map(|data| (data.to_vec(), (response, transfer, resume))))
            }));
        output.body(Body::from_stream(chunks)).map_err(|_| ())
    }
}

// Read-only state for playback snapshots. It never owns the relay task or
// needs the receiver lock while mpv is publishing progress.
#[derive(Clone)]
pub(crate) struct ReceiverNavigation {
    live: Arc<AtomicBool>,
    stats: RelayState,
}

impl ReceiverNavigation {
    pub(crate) fn can_advance(&self, duration: f64, loading: bool) -> bool {
        !loading && duration.is_finite() && duration >= 1.0
            && !self.live.load(Ordering::Relaxed) && self.stats.failed_request().is_none()
    }
}

pub(super) struct Relay {
    pub url: String,
    pub live: Arc<AtomicBool>,
    stats: RelayState,
    task: tokio::task::JoinHandle<()>,
}

impl Relay {
    pub fn navigation(&self) -> ReceiverNavigation {
        ReceiverNavigation { live: self.live.clone(), stats: self.stats.clone() }
    }

    pub fn failed_request(&self) -> Option<usize> {
        self.stats.failed_request()
    }

    pub fn start(url: Url, hls: bool) -> Result<Self, Fault> {
        Self::with_fetch(url, hls, Arc::new(|url, headers, id| Box::pin(fetch(url, headers, id)))).map_err(|_| 501)
    }

    fn with_fetch(url: Url, hls: bool, fetch: Fetch) -> Result<Self, ()> {
        let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| ())?;
        socket.set_nonblocking(true).map_err(|_| ())?;
        let listener = TcpListener::from_std(socket).map_err(|_| ())?;
        let live = Arc::new(AtomicBool::new(false));
        let stats = RelayState::default();
        let origin = Origin {
            stats: stats.clone(),
            base: format!("http://{}", listener.local_addr().map_err(|_| ())?),
            resources: Mutex::default(), live: live.clone(), fetch,
        };
        let url = origin.register(url, 0, if hls { "m3u8" } else { "media" })?;
        let task = tokio::spawn(async move {
            let mut connections = FuturesUnordered::new();
            let origin = &origin;
            loop {
                tokio::select! {
                    incoming = listener.accept(), if connections.len() < 24 => {
                        let Ok((stream, _)) = incoming else { break; };
                        let handler = service_fn(move |req: hyper::Request<hyper::body::Incoming>| async move {
                            let (parts, _) = req.into_parts();
                            let mut transfer = Transfer::new(&parts.headers, &origin.stats);
                            let response = origin.serve(parts.method, parts.uri.path(), parts.headers, &mut transfer).await
                                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
                            if !response.status().is_success() && response.status() != StatusCode::RANGE_NOT_SATISFIABLE
                                && transfer.mark_failed() {
                                log::warn!("DLNA relay request failed id={} stage={} response_status={} serve_timeout={} timeout_ms={}",
                                    transfer.id, transfer.stage, response.status().as_u16(), transfer.timed_out, TIMEOUT.as_millis());
                            }
                            Ok::<_, Infallible>(response)
                        });
                        connections.push(http1::Builder::new().keep_alive(false).max_buf_size(16384)
                            .serve_connection(TokioIo::new(stream), handler));
                    }
                    _ = connections.next(), if !connections.is_empty() => {}
                }
            }
        });
        Ok(Self { url, live, stats, task })
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
        log::info!("DLNA receiver session summary {}", self.stats);
    }
}

#[cfg(test)]
pub(crate) fn fixture_relay(directory: std::path::PathBuf, name: &str, interrupt_at: Option<usize>) -> (String, impl Drop) {
    use reqwest::ResponseBuilderExt;
    let interrupted = AtomicBool::new(false);
    let fetch: Fetch = Arc::new(move |url, headers, _| {
        let interrupt_at = interrupt_at.filter(|_| !interrupted.swap(true, Ordering::Relaxed));
        let path = directory.join(url.path_segments().unwrap().next_back().unwrap());
        Box::pin(async move {
            let bytes = std::fs::read(path).map_err(|_| ())?;
            if url.path() == "/live.flv" {
                return Ok(Response::builder().url(url).body(bytes).unwrap().into());
            }
            let mut builder = Response::builder().url(url).header(header::ACCEPT_RANGES, "bytes");
            let start = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("bytes=")).and_then(|s| s.split('-').next())
                .and_then(|s| s.parse::<usize>().ok());
            let len = bytes.len();
            if let Some(pos) = start {
                if pos >= len { return Err(()); }
                builder = builder.status(206).header(header::CONTENT_RANGE, format!("bytes {pos}-{}/{len}", len - 1));
            }
            let start = start.unwrap_or(0);
            // Advertise the entire range but drop the initial response mid-file.
            let end = if start == 0 { interrupt_at.unwrap_or(len) } else { len };
            Ok(builder.header(header::CONTENT_LENGTH, len - start).body(bytes[start..end].to_vec()).unwrap().into())
        })
    });
    let url = Url::parse(&format!("https://media.example/{name}")).unwrap();
    let relay = Relay::with_fetch(url, name.ends_with(".m3u8"), fetch).unwrap();
    (relay.url.clone(), relay)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restricts_untrusted_urls_and_rejects_non_media_documents() {
        for uri in [
            "file:///tmp/secret", "edl://video", "smb://share/name", "data:,abc",
            "http://localhost./", "http://2130706433/", "http://[::1]/",
            "http://169.254.169.254/", "http://0.0.0.0/", "http://239.255.255.250/",
            "https://name:pass@192.0.2.1/", "https://example.org/#fragment",
        ] {
            assert!(parse_uri(uri).is_err(), "{uri}");
        }
        assert!(parse_uri("https://192.0.2.1/clip?a=1&b=2").is_ok());
        for data in [b"ffconcat version 1.0".as_slice(), b"<MPD>", b"#EXTM3U", b"edl://clip"] {
            assert!(!media_header(data));
        }
    }

    #[tokio::test]
    async fn flv_is_validated_from_bytes_and_only_unbounded_streams_are_live() {
        use reqwest::ResponseBuilderExt;
        let header = b"FLV\x01\x05\0\0\0\x09\0\0\0\0";
        for flags in [1, 4, 5] {
            let mut valid = *header;
            valid[4] = flags;
            assert!(flv_header(&valid));
        }
        for index in [0, 3, 4, 8, 12] {
            let mut invalid = *header;
            invalid[index] = 0xff;
            assert!(!flv_header(&invalid));
        }
        assert!(!flv_header(&header[..10]));

        for (bounded, valid) in [(false, true), (true, true), (false, false)] {
            let mut bytes = header.to_vec();
            bytes.extend_from_slice(b"test-media-data");
            if !valid { bytes[0] = 0; }
            let body = bytes.clone();
            let fetch: Fetch = Arc::new(move |url, _, _| {
                let mut builder = Response::builder().url(url);
                if bounded {
                    builder = builder.header(header::CONTENT_LENGTH, body.len());
                }
                if !valid { builder = builder.header(header::CONTENT_TYPE, "video/x-flv"); }
                let response = builder.body(body.clone()).unwrap().into();
                Box::pin(async move { Ok(response) })
            });
            let url = Url::parse("https://media.example/stream").unwrap();
            let relay = Relay::with_fetch(url, false, fetch).unwrap();
            let response = reqwest::Client::builder().no_proxy().build().unwrap().get(&relay.url)
                .header(header::RANGE, "bytes=0-").send().await.unwrap();
            if valid {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.bytes().await.unwrap().as_ref(), bytes.as_slice());
            } else {
                assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            }
            assert_eq!(relay.live.load(Ordering::Relaxed), valid && !bounded);
        }
    }

    #[test]
    fn rewrites_hls_children_without_disclosing_or_following_their_urls() {
        let origin = Origin {
            base: "http://127.0.0.1:1111".into(), resources: Mutex::default(),
            live: Arc::default(), stats: RelayState::default(), fetch: Arc::new(|_, _, _| panic!("no network needed")),
        };
        let parent = Url::parse("https://media.example/stream/index.m3u8").unwrap();
        let master = b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=400000\nv.m3u8?secret=1\n";
        let variant = origin.playlist(&parent, master, 0).unwrap();
        assert_eq!(variant.matches("http://127.0.0.1:1111/").count(), 2);
        assert!(!variant.contains("secret") && !origin.live.load(Ordering::Relaxed));
        let child = b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2,\nsegment.m4s\n";
        let first = origin.playlist(&parent, child, 1).unwrap();
        assert_eq!(first.matches("http://127.0.0.1:1111/").count(), 3);
        assert_eq!(first, origin.playlist(&parent, child, 1).unwrap());
        assert!(origin.live.load(Ordering::Relaxed));
        assert!(origin.playlist(&parent, child, 4).is_err());
        for entry in ["file:///tmp/key", "http://127.0.0.1/",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"http://169.254.1.1/\"",
            "#EXT-X-MAP:URI=file:///tmp/x", "#EXT-X-MEDIA:URI=\"edl://file\""] {
            let playlist = format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n{entry}\n");
            assert!(origin.playlist(&parent, playlist.as_bytes(), 1).is_err());
        }
    }
}
