//! Upstream HTTP policy shared by the media relay and FFmpeg's blocking AVIO reader.
pub(super) mod client;
pub(super) mod request;
pub(super) mod stream;

use super::ProxyHeaders;
use crate::ytdlp::resolver::Track;
use percent_encoding::percent_decode_str;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_TYPE, USER_AGENT};
use reqwest::Response;
use std::sync::Arc;
use url::Url;

const HTTP_USER_AGENT: &str = "Lavf/61.7.100";

type BasicAuth = (String, String);

#[derive(Default)]
pub(crate) struct HttpSourceOptions {
    pub(crate) available_at: Option<i64>,
    pub(crate) public_only: bool,
    pub(crate) resolver_track: Option<Arc<Track>>,
    pub(crate) basic_auth: Option<BasicAuth>,
    pub(crate) tls_certificate: Option<String>,
    pub(crate) headers: ProxyHeaders,
}

pub(crate) struct HttpUpstream {
    pub(super) public_only: bool,
    pub(super) resolver_track: Option<Arc<Track>>,
    pub(super) url: Url,
    pub(super) basic_auth: Option<BasicAuth>,
    pub(super) tls_certificate: Option<String>,
    pub(super) headers: ProxyHeaders,
    pub(super) credential_scope: Option<uuid::Uuid>,
}

#[derive(Clone)]
pub(super) struct AudioUpstream {
    pub(super) upstream: Arc<HttpUpstream>,
    pub(super) available_at: Option<i64>,
}

impl HttpUpstream {
    pub(super) fn observe_final_status(&self, response: &Response) {
        if let Some(track) = &self.resolver_track {
            track.final_status(response.status().as_u16());
        }
    }

    pub(super) fn audio_fallback(&self, track: &crate::ytdlp::AudioFallback) -> AudioUpstream {
        let options = HttpSourceOptions {
            headers: track.headers.clone(), public_only: self.public_only,
            resolver_track: self.resolver_track.clone(), ..Default::default()
        };
        AudioUpstream {
            upstream: Arc::new(HttpUpstream::new(track.url.clone(), options)),
            available_at: track.available_at,
        }
    }

    pub(crate) fn new(url: Url, options: HttpSourceOptions) -> Self {
        let basic_auth = options.basic_auth.or_else(|| url_basic_auth(&url));
        let tls_certificate = options.tls_certificate
            .filter(|certificate| url.scheme() == "https" && !certificate.trim().is_empty());
        let headers = normalize_headers(&options.headers);
        let has_credentials = basic_auth.is_some()
            || tls_certificate.is_some()
            || headers.iter().any(|(name, _)| is_private_header(name));
        Self {
            url,
            basic_auth,
            tls_certificate,
            headers,
            public_only: options.public_only,
            resolver_track: options.resolver_track,
            credential_scope: has_credentials.then(uuid::Uuid::new_v4),
        }
    }

    fn request_headers(&self, forward_credentials: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        for (name, value) in &self.headers {
            if !forward_credentials && is_private_header(name) {
                continue;
            }
            if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
                headers.append(name, value);
            }
        }
        if !headers.contains_key(USER_AGENT) {
            headers.insert(USER_AGENT, HeaderValue::from_static(HTTP_USER_AGENT));
        }
        headers
    }

    fn public_bilibili_referer(&self) -> Option<HeaderValue> {
        let mut referers = self.headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("referer"));
        let (_, page) = referers.next()?;
        if referers.next().is_some() {
            return None;
        }
        // Allow the canonical page with or without the site's trailing slash.
        // Tracking parameters, fragments or repeated part selectors never cross origins.
        let canonical = crate::playback_source::bilibili::video_key(page)?;
        if page != &canonical {
            let (path, query) = canonical.split_at(canonical.find('?').unwrap_or(canonical.len()));
            if page != &format!("{path}/{query}") {
                return None;
            }
        }
        HeaderValue::from_str(page).ok()
    }

    pub(super) fn hls_child(&self, playlist_url: &Url, child_url: Url, forward_credentials: bool) -> Self {
        let playlist_origin = playlist_url.origin();
        // A redirect can change the base URL without transferring its source's credentials.
        let same_origin = forward_credentials
            && child_url.origin() == playlist_origin
            && self.url.origin() == playlist_origin;
        let basic_auth = url_basic_auth(&child_url)
            .or_else(|| self.basic_auth.clone().filter(|_| same_origin));
        let headers = self.headers
            .iter()
            .filter(|(name, _)| same_origin || !is_private_header(name))
            .cloned()
            .collect();
        Self {
            public_only: self.public_only,
            resolver_track: self.resolver_track.clone(),
            url: child_url,
            basic_auth,
            tls_certificate: if same_origin { self.tls_certificate.clone() } else { None },
            headers,
            credential_scope: self.credential_scope.filter(|_| same_origin),
        }
    }

    pub(super) fn hls_resource_key(&self) -> String {
        // Redirects and nested playlists can reference a URL with different credentials.
        match self.credential_scope {
            Some(scope) => format!("hls:{scope}:{}", self.url),
            None => format!("hls::{}", self.url),
        }
    }
}

pub(super) fn parse_http_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

pub(super) fn is_https_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
}

fn clear_url_userinfo(url: &mut Url) {
    let _ = url.set_username("");
    let _ = url.set_password(None);
}

pub(super) fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn url_basic_auth(url: &Url) -> Option<BasicAuth> {
    if !has_userinfo(url) {
        return None;
    }
    let username = percent_decode_str(url.username())
        .decode_utf8().ok()?.into_owned();
    let password = percent_decode_str(url.password().unwrap_or_default())
        .decode_utf8().ok()?.into_owned();
    Some((username, password))
}

fn is_private_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("referer")
}

fn normalize_headers(headers: &[(String, String)]) -> ProxyHeaders {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() || value.is_empty() || !should_forward_registered_header(name) {
                return None;
            }
            Some((name.to_string(), value.to_string()))
        })
        .collect()
}

fn should_forward_registered_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "user-agent"
            | "referer"
            | "cookie"
            | "origin"
            | "accept"
            | "accept-language"
            | "sec-fetch-mode"
            | "sec-fetch-site"
            | "sec-fetch-dest"
    )
}

pub(super) fn content_type(response: &Response) -> String {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string()
}
