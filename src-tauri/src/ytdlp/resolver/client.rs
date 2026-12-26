use super::{credentials, discovery, Server};
use super::super::{ResolvedPlaylist, ResolvedPlaylistEntry};
use futures_util::{stream, StreamExt};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{collections::{HashMap, HashSet}, net::Ipv4Addr, time::Duration};
use url::Url;

const BAD: &str = "resolver:invalid_response";
const UNREACHABLE: &str = "resolver:unreachable";
const ADDRESS: &str = "resolver:address";
const MAX_RESULT: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
pub(crate) struct Info {
    pub(super) instance_id: String,
    api_version: String,
    pub(super) auth: String,
    pub(super) ready: bool,
    capabilities: Capabilities,
    #[serde(default)]
    limits: Limits,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Limits { playlist_page_size: usize, request_timeout_seconds: u64 }

#[derive(Deserialize, Default)]
#[serde(default)]
struct Capabilities {
    extract: bool, resolve: bool, playlist: bool, routes: Vec<String>,
    alternatives: bool,
}

impl Info {
    pub(super) fn default_route(&self) -> Result<String, String> {
        let routes = &self.capabilities.routes;
        if routes.iter().any(|r| r == "default") {
            return Ok("default".into());
        }
        match routes.as_slice() {
            [only] if !only.is_empty() => Ok(only.clone()),
            _ => Err("resolver:route_forbidden".into()),
        }
    }

    pub(super) fn verify(&self, server: &Server) -> Result<(), String> {
        if self.instance_id != server.instance_id || self.auth != server.auth {
            return Err("resolver:identity".into());
        }
        if !self.capabilities.routes.contains(&server.route) {
            return Err("resolver:route_forbidden".into());
        }
        Ok(())
    }
}

pub(super) fn normalize_address(input: &str) -> Result<Url, String> {
    let input = input.trim();
    if input.is_empty() || input.len() > 1024 || input.contains(['\\', '@', '?', '#'])
        || input.chars().any(char::is_whitespace) {
        return Err(ADDRESS.into());
    }
    let implicit = !input.contains("://");
    let raw = if implicit { format!("http://{input}") } else { input.to_string() };
    let mut url = Url::parse(&raw).map_err(|_| ADDRESS)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none()
        || matches!(url.host(), Some(url::Host::Ipv6(_))) || url.port() == Some(0) {
        return Err(ADDRESS.into());
    }
    if implicit && !input.split('/').next().unwrap_or("").contains(':') {
        url.set_port(Some(9800)).map_err(|_| ADDRESS)?;
    }
    Ok(url)
}

async fn ipv4(host: &str) -> Vec<Ipv4Addr> {
    if let Ok(ip) = host.parse() { return vec![ip]; }
    let Ok(Ok(addrs)) = tokio::time::timeout(Duration::from_secs(4),
        tokio::net::lookup_host((host, 0))).await else { return Vec::new(); };
    addrs.filter_map(|a| match a.ip() {
        std::net::IpAddr::V4(ip) => Some(ip), _ => None,
    }).collect()
}

fn public_ip(ip: &Ipv4Addr) -> bool {
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_multicast()
        || ip.is_documentation() || matches!(ip.octets(),
            [0 | 240..=255, ..] | [100, 64..=127, ..] | [198, 18..=19, ..]
            | [192, 0, 0, _] | [192, 88, 99, _]))
}

pub(crate) fn public_host(raw: &str) -> Option<String> {
    if raw.len() > 8192 || raw.contains('\\') || raw.chars().any(char::is_whitespace) { return None; }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some()
        || url.port() == Some(0) { return None; }
    match url.host()? {
        url::Host::Ipv4(ip) if public_ip(&ip) => Some(ip.to_string()),
        url::Host::Domain(host) if host.contains('.') && ![".local", ".localhost", ".home.arpa", ".internal"]
            .iter().any(|s| host.trim_end_matches('.').ends_with(s)) => Some(host.into()),
        _ => None,
    }
}

async fn public_addresses(host: &str) -> Option<Vec<Ipv4Addr>> {
    let ips = ipv4(host).await;
    (!ips.is_empty() && ips.iter().all(public_ip)).then_some(ips)
}

// On direct connections reqwest must use checked addresses even if DNS changes after validation.
pub(crate) struct PublicMediaDns;

impl reqwest::dns::Resolve for PublicMediaDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let ips = public_addresses(name.as_str()).await.ok_or("non-public media host")?;
            Ok(Box::new(ips.into_iter().map(|ip| (ip, 0u16).into())) as reqwest::dns::Addrs)
        })
    }
}

pub(super) async fn public_hosts<'a>(urls: impl Iterator<Item=&'a str>) -> HashSet<String> {
    let unique: HashSet<String> = urls.filter_map(public_host).collect();
    stream::iter(unique).map(|host| async move {
        public_addresses(&host).await.map(|_| host)
    }).buffer_unordered(8).filter_map(|v| async move { v }).collect().await
}

pub(crate) async fn public_page(url: &str) -> bool {
    !public_hosts(std::iter::once(url)).await.is_empty()
}

fn network_error(e: reqwest::Error) -> String {
    if e.is_timeout() { "resolver:resolution_timeout".into() } else { UNREACHABLE.into() }
}

fn log_request_id(value: Option<&str>) -> &str {
    value.filter(|id| id.strip_prefix("req_").is_some_and(|hex|
        hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    )).unwrap_or("-")
}

pub(super) struct ResponseMeta {
    pub request_id: String,
    pub cache: &'static str,
}

impl ResponseMeta {
    fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
        let request_id = log_request_id(headers.get("x-request-id").and_then(|h| h.to_str().ok()));
        let cache = match headers.get("x-resolver-cache").and_then(|h| h.to_str().ok()) {
            Some("hit") => "hit",
            Some("miss") => "miss",
            Some("merged") => "merged",
            _ => "unknown",
        };
        Self { request_id: request_id.into(), cache }
    }
}

async fn send<T: DeserializeOwned>(request: RequestBuilder, operation: &str) -> Result<(T, ResponseMeta), String> {
    let started = std::time::Instant::now();
    let mut response = request.send().await.map_err(network_error)?;
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if bytes.len() + chunk.len() > MAX_RESULT { return Err("resolver:result_too_large".into()); }
        bytes.extend_from_slice(&chunk);
    }
    let meta = ResponseMeta::from_headers(response.headers());
    if matches!(operation, "extract" | "resolve" | "playlist") {
        log::info!("Resolver response backend=yt-resolver operation={operation} request_id={} status={status} cache={} elapsed_ms={}",
            meta.request_id, meta.cache, started.elapsed().as_millis());
    }
    if status != 200 {
        let problem = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
        let code = problem["code"].as_str().filter(|s| s.len() <= 48
            && s.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')).unwrap_or("unknown");
        let reason = match status {
            401 => "unauthorized",
            403 if !matches!(code,"target_forbidden" | "route_forbidden") => "source_forbidden",
            429 => "rate_limited",
            503 => "engine_unavailable",
            504 => "resolution_timeout",
            _ => code,
        };
        return Err(format!("resolver:{reason}"));
    }
    serde_json::from_slice(&bytes).map(|data| (data, meta)).map_err(|_| BAD.to_string())
}

pub(super) struct Api {
    pub(super) base: String,
    client: Client,
}

impl Api {
    pub(super) async fn connect(input: &str) -> Result<(Api, Info), String> {
        let url = normalize_address(input)?;
        let host = url.host_str().ok_or(ADDRESS)?;
        let ips = ipv4(host).await;
        let ip = *ips.first().ok_or(UNREACHABLE)?;
        if ips.iter().any(|ip| !ip.is_private() && !ip.is_loopback()) { return Err(ADDRESS.into()); }
        let port = url.port_or_known_default().ok_or(ADDRESS)?;
        // Pin the checked address for info, status and all POSTs. No system proxy or redirects.
        let client = Client::builder().no_proxy().redirect(Policy::none())
            .resolve(host, (ip, port).into()).connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(7)).build().map_err(network_error)?;
        let base = url.as_str().trim_end_matches('/').to_string();
        let (info, _): (Info, _) = send(client.get(format!("{base}/v1/info")), "info").await?;
        if info.api_version.split('.').next() != Some("1")
            || !matches!(info.auth.as_str(), "none" | "token")
            || uuid::Uuid::parse_str(&info.instance_id).is_err()
            || !(info.capabilities.extract || info.capabilities.resolve) {
            return Err("resolver:incompatible".into());
        }
        Ok((Self { base, client }, info))
    }

    pub(super) async fn status(&self, secret: &str) -> Result<(), String> {
        let _: (HashMap<String, Value>, _) = send(self.client.get(format!("{}/v1/status", self.base))
            .bearer_auth(secret), "status").await?;
        Ok(())
    }
}

// Only follow an anonymous DHCP change on the same directly attached IPv4 network.
// Manual, HTTPS, port, prefix and authenticated endpoint changes need confirmation.
fn same_lan_endpoint(old: &str, new: &str) -> bool {
    let (Ok(old), Ok(new)) = (Url::parse(old), Url::parse(new)) else { return false; };
    if old.scheme() != new.scheme() || old.port() != new.port() || old.path() != new.path() {
        return false;
    }
    let (Some(url::Host::Ipv4(a)), Some(url::Host::Ipv4(b))) = (old.host(), new.host()) else { return false; };
    if_addrs::get_if_addrs().unwrap_or_default().iter().any(|iface| {
        let if_addrs::IfAddr::V4(net) = &iface.addr else { return false; };
        let subnet = |ip| u32::from(ip) & u32::from(net.netmask);
        net.ip.is_private() && subnet(net.ip) == subnet(a) && subnet(a) == subnet(b)
    })
}

pub(super) struct Connection {
    api: Api,
    info: Info,
    token: Option<String>,
    route: String,
}

impl Connection {
    pub(super) async fn open(server: &Server) -> Result<Self, String> {
        let (api, info) = match Api::connect(&server.address).await {
            Err(e) if server.discovered && server.auth == "none" && server.address.starts_with("http://") && e == UNREACHABLE => {
                let found: Vec<_> = discovery::discover_resolvers().await?.into_iter()
                    .filter(|s| s.instance_id == server.instance_id).collect();
                if found.len() != 1 { return Err(e); }
                if found[0].auth != "none" || !same_lan_endpoint(&server.address, &found[0].address) {
                    return Err("resolver:identity".into());
                }
                Api::connect(&found[0].address).await?
            }
            result => result?,
        };
        info.verify(server)?;
        if !info.ready { return Err("resolver:engine_unavailable".into()); }
        let token = if info.auth == "token" {
            let secret = credentials::load(server).await?;
            api.status(&secret).await?;
            Some(secret)
        } else { None };
        Ok(Self { api, info, token, route: server.route.clone() })
    }

    async fn post<T: DeserializeOwned>(&self, path: &str, body: Value) -> Result<(T, ResponseMeta), String> {
        let mut request = self.api.client.post(format!("{}/v1/{path}", self.api.base))
            .timeout(Duration::from_secs(self.info.limits.request_timeout_seconds.clamp(60,600) + 5))
            .json(&body);
        if let Some(secret) = &self.token { request = request.bearer_auth(secret); }
        send(request, path).await
    }

    pub(super) async fn media(&self, url: &str, format: &super::super::YtdlpFormatSettings, cast: bool,
        refresh: bool) -> Result<(super::selection::Media, ResponseMeta), String> {
        let mut body = json!({"url":url, "route":self.route, "refresh":refresh});
        if self.info.capabilities.extract {
            let (media, meta): (super::selection::Media, _) = self.post("extract", body).await?;
            if !media.is_extract() { return Err(BAD.into()); }
            return Ok((media, meta));
        }
        body["max_height"] = json!(format.max_height);
        body["preferred_video_codec"] = json!(format.video_codec.setting_value().to_lowercase().replace('.', ""));
        if cast { body["preferred_audio_codec"] = json!("aac"); }
        if self.info.capabilities.alternatives { body["include_alternatives"] = json!(true); }
        let (media, meta): (super::selection::Media, _) = self.post("resolve", body).await?;
        if media.is_extract() { return Err(BAD.into()); }
        Ok((media, meta))
    }
}

#[derive(Deserialize)]
struct Page { title: Option<String>, entries: Vec<Entry>, next_offset: Option<usize> }
#[derive(Deserialize)]
struct Entry { url: String, title: Option<String> }

pub(super) async fn playlist(server: Server, url: &str) -> Result<ResolvedPlaylist, String> {
    if !public_page(url).await { return Err("resolver:target_forbidden".into()); }
    let api = Connection::open(&server).await?;
    if !api.info.capabilities.playlist { return Err("resolver:no_playlist".into()); }
    let limit = match api.info.limits.playlist_page_size {
        0 => 50, size => size.min(100),
    };
    let mut result = ResolvedPlaylist { title: None, entries: Vec::new() };
    let mut offset = 0;
    loop {
        let (page, _): (Page, _) = api.post("playlist", json!({
            "url":url, "route":api.route, "offset":offset, "limit":limit,
        })).await?;
        if page.entries.len() > limit { return Err(BAD.into()); }
        if result.title.is_none() { result.title = page.title; }
        let hosts = public_hosts(page.entries.iter().map(|entry| entry.url.as_str())).await;
        for entry in page.entries {
            if public_host(&entry.url).is_some_and(|h| hosts.contains(&h)) {
                result.entries.push(ResolvedPlaylistEntry { url:entry.url, title:entry.title });
            }
        }
        match page.next_offset {
            None => break,
            Some(next) if next > offset => offset = next,
            _ => return Err("resolver:pagination".into()),
        }
    }
    if result.entries.is_empty() { return Err("resolver:empty_playlist".into()); }
    Ok(result)
}

#[test]
fn resolver_logs_only_generated_request_ids() {
    let id = "req_0123456789abcdef0123456789abcdef";
    assert_eq!(log_request_id(Some(id)), id);
    for value in [None, Some("private"), Some("req_abc"), Some("req_0123456789abcdef0123456789abcdeg")] {
        assert_eq!(log_request_id(value), "-");
    }
}
