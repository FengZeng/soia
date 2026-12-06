use super::ffi::{soia_utils_register_stream_protocol, SoiaStreamCbInfo, SoiaUtils};
use crate::media_gateway::{send_blocking_http_request, HttpSourceOptions, HttpUpstream};
use log::{info, warn};
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, CONTENT_LENGTH, CONTENT_RANGE};
use reqwest::{Method, StatusCode};
use std::collections::VecDeque;
use std::ffi::{c_void, CStr, CString};
use std::io::Read;
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::AppHandle;
use url::Url;
use uuid::Uuid;

const MPV_ERROR_LOADING_FAILED: c_int = -13;
const MPV_ERROR_UNSUPPORTED: i64 = -18;
const MPV_ERROR_GENERIC: i64 = -20;
const MPV_ERROR_NOMEM: c_int = -2;
const MPV_ERROR_INVALID_PARAMETER: c_int = -4;
const READ_CAP: u64 = 1024 * 1024;
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);
const HTTPS_CALLBACK_TOKEN_PREFIX: &str = "soia-https://stream.soia.invalid/";
const MAX_CALLBACK_SOURCES: usize = 512;

static HTTPS_CALLBACK_SOURCES: OnceLock<Mutex<VecDeque<(Uuid, Arc<HttpsCallbackSource>)>>> =
    OnceLock::new();

pub(crate) struct HttpsStreamRegistry {
    app_handle: AppHandle,
}

struct HttpsCallbackSource {
    upstream: HttpUpstream,
    log_origin: String,
}

impl HttpsCallbackSource {
    fn new(url: Url, options: HttpSourceOptions) -> Self {
        let log_origin = url.origin().ascii_serialization();
        Self { upstream: HttpUpstream::new(url, options), log_origin }
    }
}

struct HttpsStream {
    client: Client,
    source: Arc<HttpsCallbackSource>,
    position: u64,
    size: Option<u64>,
    response: Option<Response>,
    logged_first_read: bool,
    canceled: AtomicBool,
}

fn callback_token(url: &str) -> Option<Uuid> {
    Uuid::parse_str(url.strip_prefix(HTTPS_CALLBACK_TOKEN_PREFIX)?).ok()
}

pub(crate) fn is_https_callback_token(url: &str) -> bool {
    callback_token(url).is_some()
}

pub(crate) fn rewrite_https_callback_url(url: &str) -> Option<String> {
    if is_https_callback_token(url) {
        return Some(url.to_string());
    }
    rewrite_https_callback_url_with_options(url, HttpSourceOptions::default())
}

pub(crate) fn rewrite_https_callback_url_with_options(url: &str, options: HttpSourceOptions) -> Option<String> {
    let source = Arc::new(HttpsCallbackSource::new(parse_https_source_url(url)?, options));
    let mut sources = HTTPS_CALLBACK_SOURCES.get_or_init(Mutex::default).lock().ok()?;
    let token = Uuid::new_v4();
    if sources.len() == MAX_CALLBACK_SOURCES {
        sources.pop_front();
    }
    sources.push_back((token, source));
    Some(format!("{HTTPS_CALLBACK_TOKEN_PREFIX}{token}"))
}

fn parse_https_source_url(raw: &str) -> Option<Url> {
    let url = match raw.strip_prefix("soia-https://") {
        Some(suffix) => Url::parse(&format!("https://{suffix}")),
        None => Url::parse(raw),
    }.ok()?;
    (url.scheme() == "https").then_some(url)
}

fn resolve_https_callback_source(url: &str) -> Option<Arc<HttpsCallbackSource>> {
    if url.starts_with(HTTPS_CALLBACK_TOKEN_PREFIX) {
        let token = callback_token(url)?;
        let mut sources = HTTPS_CALLBACK_SOURCES.get()?.lock().ok()?;
        let index = sources.iter().position(|(key, _)| *key == token)?;
        let entry = sources.remove(index)?;
        let source = entry.1.clone();
        sources.push_back(entry);
        return Some(source);
    }
    // Open URLs in the original callback form as well as newly issued tokens.
    let url = parse_https_source_url(url)?;
    Some(Arc::new(HttpsCallbackSource::new(url, HttpSourceOptions::default())))
}

impl HttpsStreamRegistry {
    pub(crate) fn new(app_handle: AppHandle) -> Self {
        Self { app_handle }
    }

    pub(crate) fn register(&mut self, utils: *mut SoiaUtils) -> Result<(), String> {
        register_protocol(utils, "soia-https", self)
    }
}

fn register_protocol(
    utils: *mut SoiaUtils,
    protocol: &str,
    registry: &mut HttpsStreamRegistry,
) -> Result<(), String> {
    let c_protocol = CString::new(protocol).map_err(|_| "Invalid stream protocol".to_string())?;
    let ret = unsafe {
        soia_utils_register_stream_protocol(
            utils,
            c_protocol.as_ptr(),
            registry as *mut HttpsStreamRegistry as *mut c_void,
            Some(https_stream_open_ro),
        )
    };
    match ret {
        Some(code) if code < 0 => Err(format!(
            "Failed to register {protocol} stream callback: {code}"
        )),
        Some(_) => {
            info!("https stream: registered Rust mpv stream callback protocol={protocol}");
            Ok(())
        }
        None => {
            Err("https stream: soia_utils_register_stream_protocol is unavailable; rebuild soia_utils".to_string())
        }
    }
}

fn build_client(app_handle: &AppHandle) -> Result<Client, String> {
    let builder = Client::builder()
        .timeout(STREAM_TIMEOUT)
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .referer(false);
    crate::network::proxy::configure_blocking_client_builder(app_handle, builder)
        .map_err(|_| "Could not configure HTTPS stream proxy".to_string())?
        .build()
        .map_err(|_| "Could not initialize HTTPS stream client".to_string())
}

fn parse_content_range_size(value: &str) -> Option<u64> {
    let size_part = value.rsplit_once('/')?.1.trim();
    if size_part == "*" {
        None
    } else {
        size_part.parse::<u64>().ok()
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

fn content_range_size(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range_size)
}

impl HttpsStream {
    fn open(app_handle: &AppHandle, source: Arc<HttpsCallbackSource>) -> Result<Self, String> {
        let client = build_client(app_handle)?;
        Ok(Self::open_with_client(client, source))
    }

    fn open_with_client(client: Client, source: Arc<HttpsCallbackSource>) -> Self {
        info!("https stream: Rust open callback origin={}", source.log_origin);
        let size = send_blocking_http_request(
            &client,
            Method::HEAD,
            &source.upstream,
            None,
            None,
            STREAM_TIMEOUT,
            || false,
        ).ok().and_then(|response| {
            response.status().is_success().then(|| content_length(response.headers())).flatten()
        });

        Self {
            client,
            source,
            position: 0,
            size,
            response: None,
            logged_first_read: false,
            canceled: AtomicBool::new(false),
        }
    }

    fn ensure_response(&mut self) -> Result<(), String> {
        if self.response.is_some() {
            return Ok(());
        }
        if self.canceled.load(Ordering::Acquire) {
            return Err("HTTPS stream was canceled".to_string());
        }

        let range = (self.position > 0).then(|| format!("bytes={}-", self.position));
        let response = send_blocking_http_request(
            &self.client,
            Method::GET,
            &self.source.upstream,
            range.as_deref(),
            None,
            STREAM_TIMEOUT,
            || self.canceled.load(Ordering::Acquire),
        ).map_err(|error| error.message())?;

        let status = response.status();
        if status == StatusCode::PARTIAL_CONTENT {
            self.size = self.size.or_else(|| content_range_size(response.headers()));
            info!(
                "https stream: opened Rust response origin={} position={} status={} size={:?}",
                self.source.log_origin, self.position, status, self.size
            );
            self.response = Some(response);
            return Ok(());
        }
        if status == StatusCode::OK && self.position == 0 {
            self.size = self.size.or_else(|| content_length(response.headers()));
            info!(
                "https stream: opened Rust response origin={} position={} status={} size={:?}",
                self.source.log_origin, self.position, status, self.size
            );
            self.response = Some(response);
            return Ok(());
        }

        Err(format!(
            "HTTP request failed: status={status} range={} position={}",
            if range.is_some() { "yes" } else { "no" },
            self.position
        ))
    }

    fn read_into(&mut self, buf: *mut c_char, nbytes: u64) -> i64 {
        if buf.is_null() {
            return MPV_ERROR_GENERIC;
        }
        if nbytes == 0 {
            return 0;
        }
        if self.canceled.load(Ordering::Acquire) {
            return MPV_ERROR_GENERIC;
        }
        if let Err(error) = self.ensure_response() {
            warn!("https stream: read setup failed for {}: {}", self.source.log_origin, error);
            return MPV_ERROR_GENERIC;
        }

        let count = nbytes.min(READ_CAP) as usize;
        let slice = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), count) };
        let read_result = self
            .response
            .as_mut()
            .map(|response| response.read(slice))
            .unwrap_or_else(|| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "missing response",
                ))
            });

        match read_result {
            Ok(bytes_read) => {
                if !self.logged_first_read {
                    info!(
                        "https stream: Rust read active origin={} bytes={} position={}",
                        self.source.log_origin, bytes_read, self.position
                    );
                    self.logged_first_read = true;
                }
                self.position = self.position.saturating_add(bytes_read as u64);
                bytes_read as i64
            }
            Err(error) => {
                warn!("https stream: read failed for {}: {:?}", self.source.log_origin, error.kind());
                MPV_ERROR_GENERIC
            }
        }
    }

    fn seek(&mut self, offset: i64) -> i64 {
        if offset < 0 {
            return MPV_ERROR_GENERIC;
        }
        if self.canceled.load(Ordering::Acquire) {
            return MPV_ERROR_GENERIC;
        }
        info!("https stream: Rust seek origin={} offset={}", self.source.log_origin, offset);
        self.position = offset as u64;
        self.response = None;
        offset
    }
}

unsafe extern "C" fn https_stream_open_ro(
    userdata: *mut c_void,
    uri: *mut c_char,
    info: *mut SoiaStreamCbInfo,
) -> c_int {
    if userdata.is_null() || uri.is_null() || info.is_null() {
        return MPV_ERROR_INVALID_PARAMETER;
    }

    let registry = &*(userdata as *mut HttpsStreamRegistry);
    let Some(source) = CStr::from_ptr(uri).to_str().ok().and_then(resolve_https_callback_source) else {
        return MPV_ERROR_INVALID_PARAMETER;
    };
    let stream = match HttpsStream::open(&registry.app_handle, source) {
        Ok(stream) => stream,
        Err(error) => {
            warn!("https stream: open failed: {}", error);
            return MPV_ERROR_LOADING_FAILED;
        }
    };
    let cookie = Box::into_raw(Box::new(stream));
    if cookie.is_null() {
        return MPV_ERROR_NOMEM;
    }

    (*info).cookie = cookie.cast::<c_void>();
    (*info).read_fn = Some(https_stream_read);
    (*info).seek_fn = Some(https_stream_seek);
    (*info).size_fn = Some(https_stream_size);
    (*info).close_fn = Some(https_stream_close);
    (*info).cancel_fn = Some(https_stream_cancel);
    0
}

unsafe extern "C" fn https_stream_read(cookie: *mut c_void, buf: *mut c_char, nbytes: u64) -> i64 {
    if cookie.is_null() {
        return MPV_ERROR_GENERIC;
    }
    let stream = &mut *(cookie as *mut HttpsStream);
    stream.read_into(buf, nbytes)
}

unsafe extern "C" fn https_stream_seek(cookie: *mut c_void, offset: i64) -> i64 {
    if cookie.is_null() {
        return MPV_ERROR_GENERIC;
    }
    let stream = &mut *(cookie as *mut HttpsStream);
    stream.seek(offset)
}

unsafe extern "C" fn https_stream_size(cookie: *mut c_void) -> i64 {
    if cookie.is_null() {
        return MPV_ERROR_UNSUPPORTED;
    }
    let stream = &*(cookie as *mut HttpsStream);
    stream
        .size
        .and_then(|size| i64::try_from(size).ok())
        .unwrap_or(MPV_ERROR_UNSUPPORTED)
}

unsafe extern "C" fn https_stream_close(cookie: *mut c_void) {
    if !cookie.is_null() {
        drop(Box::from_raw(cookie as *mut HttpsStream));
    }
}

unsafe extern "C" fn https_stream_cancel(cookie: *mut c_void) {
    if cookie.is_null() {
        return;
    }
    let stream = &*(cookie as *mut HttpsStream);
    stream.canceled.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::{
        is_https_callback_token, resolve_https_callback_source, rewrite_https_callback_url, Arc,
        Client, Duration, HttpSourceOptions, HttpsCallbackSource, HttpsStream, Read, Url,
    };
    use std::net::Ipv4Addr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_request(socket: &mut TcpStream) -> String {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        String::from_utf8(request).unwrap()
    }

    fn header_values<'a>(request: &'a str, name: &str) -> Vec<&'a str> {
        request.lines()
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .collect()
    }

    #[test]
    fn callback_urls_are_opaque_and_reusable() {
        let input = "soia-https://embedded:ignored@media.example/entry?token=fixture";
        let callback_url = rewrite_https_callback_url(input).unwrap();
        assert!(is_https_callback_token(&callback_url));
        assert_eq!(rewrite_https_callback_url(&callback_url), Some(callback_url.clone()));
        let first = resolve_https_callback_source(&callback_url).unwrap();
        let reopened = resolve_https_callback_source(&callback_url).unwrap();
        assert!(Arc::ptr_eq(&first, &reopened));
        assert_eq!(first.log_origin, "https://media.example");
        assert_eq!(resolve_https_callback_source(input).unwrap().log_origin, first.log_origin);
    }

    #[tokio::test]
    async fn callback_keeps_head_and_range_but_drops_credentials_on_cross_origin_redirect() {
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let redirected = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let origin_address = origin.local_addr().unwrap();
        let url = Url::parse(&format!("http://embedded:ignored@{origin_address}/entry?token=fixture")).unwrap();
        let source = Arc::new(HttpsCallbackSource::new(url, HttpSourceOptions {
            basic_auth: Some(("fixture".into(), "secret".into())),
            ..HttpSourceOptions::default()
        }));

        let location = format!("http://{}/segment", redirected.local_addr().unwrap());
        let serve_origin = async {
            let redirect = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            for (method, range, response) in [
                ("HEAD", None, "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\n"),
                ("GET", None, "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef"),
                ("GET", Some("bytes=3-"), &redirect),
            ] {
                let (mut socket, _) = origin.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                assert_eq!(request.lines().next().unwrap(), format!("{method} /entry?token=fixture HTTP/1.1"));
                assert_eq!(header_values(&request, "authorization"), ["Basic Zml4dHVyZTpzZWNyZXQ="]);
                assert_eq!(header_values(&request, "range"), range.into_iter().collect::<Vec<_>>());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        };
        let serve_redirected = async {
            let (mut socket, _) = redirected.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            assert_eq!(request.lines().next(), Some("GET /segment HTTP/1.1"));
            assert_eq!(header_values(&request, "range"), ["bytes=3-"]);
            assert!(header_values(&request, "authorization").is_empty());
            assert!(header_values(&request, "referer").is_empty());
            socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef").await.unwrap();
        };
        let playback = tokio::task::spawn_blocking(move || {
            let client = Client::builder()
                .timeout(Duration::from_secs(2))
                .redirect(reqwest::redirect::Policy::none())
                .referer(false)
                .no_proxy()
                .build().unwrap();
            let mut stream = HttpsStream::open_with_client(client, source);
            assert_eq!(stream.source.log_origin, format!("http://{origin_address}"));
            assert_eq!(stream.size, Some(6));
            stream.ensure_response().unwrap();
            let mut body = String::new();
            stream.response.as_mut().unwrap().read_to_string(&mut body).unwrap();
            assert_eq!(body, "abcdef");
            assert_eq!(stream.seek(3), 3);
            stream.ensure_response().unwrap();
            body.clear();
            stream.response.as_mut().unwrap().read_to_string(&mut body).unwrap();
            assert_eq!(body, "def");
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let ((), (), result) = tokio::join!(serve_origin, serve_redirected, playback);
            result.unwrap();
        }).await.unwrap();
    }
}
