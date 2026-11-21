use crate::store::network_connection_store::NetworkConnectionRecord;
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::{Client, StatusCode};
use roxmltree::Document;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, OnceCell};
use tokio::time::{self, Instant};
use url::Url;

const SSDP_ST_MEDIA_SERVER: &str = "urn:schemas-upnp-org:device:MediaServer:1";
const DISCOVERY_DETAIL_CONCURRENCY: usize = 4;
const DISCOVERY_DETAIL_TIMEOUT: Duration = Duration::from_secs(2);
const DIRECTORY_DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(10);
const DIRECTORY_BROWSE_TIMEOUT: Duration = Duration::from_secs(15);
const DIRECTORY_SERVICE_CACHE_LIMIT: usize = 64;
const DIRECTORY_SERVICE_TTL: Duration = Duration::from_secs(60);
const DIRECTORY_SERVICE_FAILURE_TTL: Duration = Duration::from_secs(3);
const DIRECTORY_SERVICE_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct DlnaDevice {
    pub usn: String,
    pub location: String,
    pub friendly_name: Option<String>,
    pub server: Option<String>,
    pub st: String,
}

#[derive(Clone)]
pub struct DlnaBrowseEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified_at: Option<String>,
}

pub struct DlnaBrowseResult {
    pub path: String,
    pub entries: Vec<DlnaBrowseEntry>,
}

#[derive(Clone, PartialEq, Eq)]
struct ContentDirectoryService {
    service_type: String,
    control_url: Url,
}

#[derive(Clone, PartialEq, Eq)]
struct DirectoryServiceKey {
    description_url: Url,
    proxy: Option<String>,
}

struct DirectoryServiceLookup {
    service: Result<ContentDirectoryService, String>,
    expires_at: Instant,
}

struct DirectoryServiceSlot {
    lookup: OnceCell<DirectoryServiceLookup>,
    refresh_after: Option<Instant>,
}

type DirectoryServiceEntry = Arc<DirectoryServiceSlot>;

#[derive(Default)]
struct DlnaHttpState {
    client: Option<(Option<String>, Client)>,
    directory_services: VecDeque<(DirectoryServiceKey, DirectoryServiceEntry)>,
}

impl DlnaHttpState {
    fn directory_service_entry(&mut self, key: &DirectoryServiceKey) -> DirectoryServiceEntry {
        let now = Instant::now();
        self.directory_services
            .retain(|(_, entry)| entry.lookup.get().is_none_or(|lookup| now < lookup.expires_at));
        if let Some((_, entry)) = self.directory_services.iter().find(|(cached, _)| cached == key) {
            return Arc::clone(entry);
        }
        self.insert_directory_service(key, None)
    }

    fn refresh_directory_service(
        &mut self,
        key: &DirectoryServiceKey,
        failed: &DirectoryServiceEntry,
    ) -> Option<DirectoryServiceEntry> {
        if let Some((_, current)) = self.directory_services.iter().find(|(cached, _)| cached == key) {
            if !Arc::ptr_eq(current, failed) {
                return Some(Arc::clone(current));
            }
        }
        let now = Instant::now();
        if failed.refresh_after.is_some_and(|refresh_after| now < refresh_after) {
            return None;
        }
        self.invalidate_directory_service(failed);
        Some(self.insert_directory_service(key, Some(now + DIRECTORY_SERVICE_REFRESH_INTERVAL)))
    }

    fn invalidate_directory_service(&mut self, failed: &DirectoryServiceEntry) {
        self.directory_services.retain(|(_, entry)| !Arc::ptr_eq(entry, failed));
    }

    fn insert_directory_service(
        &mut self,
        key: &DirectoryServiceKey,
        refresh_after: Option<Instant>,
    ) -> DirectoryServiceEntry {
        if self.directory_services.len() == DIRECTORY_SERVICE_CACHE_LIMIT {
            self.directory_services.pop_front();
        }
        let entry = Arc::new(DirectoryServiceSlot { lookup: OnceCell::new(), refresh_after });
        self.directory_services.push_back((key.clone(), Arc::clone(&entry)));
        entry
    }
}

fn http_state() -> &'static Mutex<DlnaHttpState> {
    static STATE: OnceLock<Mutex<DlnaHttpState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DlnaHttpState::default()))
}

fn http_client(app: &tauri::AppHandle) -> Result<(Option<String>, Client), String> {
    let proxy = crate::network::proxy::current_proxy_key(app)?;
    let mut state = http_state().lock().map_err(|error| error.to_string())?;
    if let Some((_, client)) = state.client.as_ref().filter(|(cached, _)| *cached == proxy) {
        return Ok((proxy, client.clone()));
    }
    let mut builder = Client::builder().pool_max_idle_per_host(2);
    if let Some(proxy_url) = proxy.as_deref() {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url).map_err(|error| error.to_string())?);
    }
    let client = builder.build().map_err(|error| error.to_string())?;
    state.client = Some((proxy.clone(), client.clone()));
    Ok((proxy, client))
}

pub async fn discover_devices_with_callback<F>(
    app: &tauri::AppHandle,
    deadline: Instant,
    mut on_device: F,
) -> Result<Vec<DlnaDevice>, String>
where
    F: FnMut(DlnaDevice),
{
    let client = match http_client(app) {
        Ok((_, client)) => Some(client),
        Err(error) => {
            log::debug!("DLNA discovery device details unavailable: {error}");
            None
        }
    };
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let scan = crate::casting::discovery::ssdp::discover_until(
        SSDP_ST_MEDIA_SERVER,
        deadline,
        move |response| {
            let Some(location) = response.location else {
                return;
            };
            let usn = response.usn.unwrap_or_else(|| location.clone());
            let _ = sender.send(DlnaDevice {
                usn,
                location,
                friendly_name: None,
                server: response.server,
                st: response
                    .search_target
                    .unwrap_or_else(|| SSDP_ST_MEDIA_SERVER.to_string()),
            });
        },
    );

    let mut found: Vec<DlnaDevice> = Vec::new();
    let collect = async {
        let mut receiving = true;
        let mut next_detail = 0;
        let mut details = FuturesUnordered::new();
        let time_limit = time::sleep_until(deadline);
        tokio::pin!(time_limit);
        while receiving || !details.is_empty() {
            tokio::select! {
                biased;
                _ = &mut time_limit => break,
                Some((index, name)) = details.next(), if !details.is_empty() => {
                    if let Some(name) = name {
                        let device: &mut DlnaDevice = &mut found[index];
                        device.friendly_name = Some(name);
                        on_device(device.clone());
                    }
                }
                device = receiver.recv(), if receiving => {
                    if let Some(device) = device {
                        on_device(device.clone());
                        found.push(device);
                    } else {
                        receiving = false;
                    }
                }
            }
            if let Some(client) = client.as_ref() {
                while details.len() < DISCOVERY_DETAIL_CONCURRENCY {
                    let Some(device) = found.get(next_detail) else {
                        break;
                    };
                    details.push(discover_device_name(client, next_detail, device.location.clone()));
                    next_detail += 1;
                }
            }
        }
    };

    let (scan_result, ()) = tokio::join!(scan, collect);
    scan_result?;
    while let Ok(device) = receiver.try_recv() {
        on_device(device.clone());
        found.push(device);
    }
    log::info!("DLNA MediaServer discovery finished: discovered={}", found.len());
    Ok(found)
}

async fn discover_device_name(
    client: &Client,
    index: usize,
    location: String,
) -> (usize, Option<String>) {
    (index, fetch_device_friendly_name(client, &location).await)
}

pub async fn browse_directory(
    app: &tauri::AppHandle,
    connection: &NetworkConnectionRecord,
    object_id: &str,
) -> Result<DlnaBrowseResult, String> {
    let description_url = Url::parse(&super::normalize_http_base_url(&connection.base_url))
        .map_err(|e| format!("Invalid DLNA device URL: {}", e))?;
    let (proxy, client) = http_client(app)?;
    let key = DirectoryServiceKey { description_url, proxy };
    browse_with_client(http_state(), &client, &key, object_id).await
}

async fn browse_with_client(
    state: &Mutex<DlnaHttpState>,
    client: &Client,
    key: &DirectoryServiceKey,
    object_id: &str,
) -> Result<DlnaBrowseResult, String> {
    let entry = state.lock().map_err(|error| error.to_string())?.directory_service_entry(key);
    let cache_hit = entry.lookup.initialized();
    let lookup = lookup_directory_service(&entry, client, &key.description_url).await;
    let service = lookup.service.as_ref().map_err(Clone::clone)?;
    let report_error = |entry: &DirectoryServiceEntry, error: SoapBrowseError| {
        if matches!(error, SoapBrowseError::TimedOut(_)) {
            // Let the next browse resolve the description without retrying a slow request here.
            if let Ok(mut state) = state.lock() {
                state.invalidate_directory_service(entry);
            }
        }
        error.into_message()
    };
    let error = match soap_browse(client, service, object_id).await {
        Ok(result) => return parse_browse_result(object_id, &result),
        Err(SoapBrowseError::EndpointUnavailable(message)) if cache_hit => message,
        Err(error) => return Err(report_error(&entry, error)),
    };

    let Some(refreshed_entry) = state.lock().map_err(|error| error.to_string())?
        .refresh_directory_service(key, &entry)
    else {
        return Err(error);
    };
    let refreshed = lookup_directory_service(&refreshed_entry, client, &key.description_url).await;
    let service = match &refreshed.service {
        Ok(refreshed) if refreshed != service => refreshed,
        Ok(_) => return Err(error),
        Err(refresh_error) => return Err(format!("{error}; {refresh_error}")),
    };
    let result_xml = soap_browse(client, service, object_id)
        .await
        .map_err(|error| report_error(&refreshed_entry, error))?;

    parse_browse_result(object_id, &result_xml)
}

async fn lookup_directory_service<'a>(
    entry: &'a DirectoryServiceEntry,
    client: &Client,
    base_url: &Url,
) -> &'a DirectoryServiceLookup {
    entry.lookup.get_or_init(|| async {
        let service = fetch_content_directory_service(client, base_url).await;
        let ttl = if service.is_ok() {
            DIRECTORY_SERVICE_TTL
        } else {
            DIRECTORY_SERVICE_FAILURE_TTL
        };
        DirectoryServiceLookup { service, expires_at: Instant::now() + ttl }
    }).await
}

async fn fetch_content_directory_service(
    client: &Client,
    base_url: &Url,
) -> Result<ContentDirectoryService, String> {
    let body = client
        .get(base_url.clone())
        .timeout(DIRECTORY_DESCRIPTION_TIMEOUT)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|e| format!("Failed to fetch DLNA device description: {}", e))?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    let doc = Document::parse(&body).map_err(|e| format!("Invalid DLNA description XML: {}", e))?;

    let service_node = doc
        .descendants()
        .find(|node| {
            node.is_element()
                && node.tag_name().name().eq_ignore_ascii_case("serviceType")
                && node
                    .text()
                    .map(|txt| txt.to_ascii_lowercase().contains("contentdirectory"))
                    .unwrap_or(false)
        })
        .and_then(|service_type_node| {
            service_type_node.ancestors().find(|node| {
                node.is_element() && node.tag_name().name().eq_ignore_ascii_case("service")
            })
        })
        .ok_or_else(|| "DLNA device has no ContentDirectory service".to_string())?;

    let service_type = child_text(service_node, "serviceType")
        .ok_or_else(|| "Missing ContentDirectory serviceType".to_string())?;
    let control_url_raw = child_text(service_node, "controlURL")
        .ok_or_else(|| "Missing ContentDirectory controlURL".to_string())?;
    let control_url = base_url
        .join(control_url_raw.trim())
        .map_err(|e| format!("Invalid DLNA control URL: {}", e))?;

    Ok(ContentDirectoryService {
        service_type,
        control_url,
    })
}

async fn fetch_device_friendly_name(client: &reqwest::Client, location: &str) -> Option<String> {
    let response = client.get(location).timeout(DISCOVERY_DETAIL_TIMEOUT).send().await.ok()?;
    let response = response.error_for_status().ok()?;
    let body = response.text().await.ok()?;
    let doc = Document::parse(&body).ok()?;
    find_doc_text(&doc, "friendlyName")
}

fn find_doc_text(doc: &Document<'_>, name: &str) -> Option<String> {
    doc.descendants()
        .find(|child| child.is_element() && child.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|child| child.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn child_text(node: roxmltree::Node<'_, '_>, child_name: &str) -> Option<String> {
    node.children()
        .find(|child| {
            child.is_element() && child.tag_name().name().eq_ignore_ascii_case(child_name)
        })
        .and_then(|child| child.text())
        .map(|txt| txt.trim().to_string())
        .filter(|txt| !txt.is_empty())
}

enum SoapBrowseError {
    EndpointUnavailable(String),
    TimedOut(String),
    RequestFailed(String),
}

impl SoapBrowseError {
    fn from_http(error: reqwest::Error) -> Self {
        let message = format!("DLNA browse failed: {error}");
        if error.is_timeout() {
            Self::TimedOut(message)
        } else if error.is_connect()
            || matches!(error.status(), Some(StatusCode::NOT_FOUND | StatusCode::GONE))
        {
            Self::EndpointUnavailable(message)
        } else {
            Self::RequestFailed(message)
        }
    }

    fn into_message(self) -> String {
        match self {
            Self::EndpointUnavailable(message) | Self::TimedOut(message) | Self::RequestFailed(message) => message,
        }
    }
}

async fn soap_browse(
    client: &Client,
    service: &ContentDirectoryService,
    object_id: &str,
) -> Result<String, SoapBrowseError> {
    let object_id = if object_id.trim().is_empty() {
        "0"
    } else {
        object_id.trim()
    };

    let envelope = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Browse xmlns:u="{service_type}">
      <ObjectID>{object_id}</ObjectID>
      <BrowseFlag>BrowseDirectChildren</BrowseFlag>
      <Filter>*</Filter>
      <StartingIndex>0</StartingIndex>
      <RequestedCount>0</RequestedCount>
      <SortCriteria></SortCriteria>
    </u:Browse>
  </s:Body>
</s:Envelope>"#,
        service_type = service.service_type,
        object_id = xml_escape(object_id),
    );

    let response_text = client
        .post(service.control_url.clone())
        .timeout(DIRECTORY_BROWSE_TIMEOUT)
        .header("SOAPAction", format!("\"{}#Browse\"", service.service_type))
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .body(envelope)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(SoapBrowseError::from_http)?
        .text()
        .await
        .map_err(SoapBrowseError::from_http)?;

    let doc = Document::parse(&response_text)
        .map_err(|e| SoapBrowseError::RequestFailed(format!("Invalid DLNA SOAP response: {e}")))?;
    let result_xml = doc
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case("Result"))
        .and_then(|node| node.text())
        .ok_or_else(|| SoapBrowseError::RequestFailed("DLNA browse response missing Result".into()))?
        .to_string();

    Ok(result_xml)
}

fn parse_browse_result(object_id: &str, didl_xml: &str) -> Result<DlnaBrowseResult, String> {
    if didl_xml.trim().is_empty() {
        return Ok(DlnaBrowseResult {
            path: normalize_object_id(object_id),
            entries: Vec::new(),
        });
    }

    let doc = Document::parse(didl_xml).map_err(|e| format!("Invalid DIDL-Lite XML: {}", e))?;
    let mut entries: Vec<DlnaBrowseEntry> = Vec::new();

    for node in doc.root_element().children().filter(|n| n.is_element()) {
        let name = node.tag_name().name();
        if name.eq_ignore_ascii_case("container") {
            let id = node.attribute("id").unwrap_or("").trim();
            if id.is_empty() {
                continue;
            }
            let title = find_descendant_text(node, "title").unwrap_or_else(|| id.to_string());
            entries.push(DlnaBrowseEntry {
                name: title,
                path: id.to_string(),
                is_dir: true,
                size: None,
                modified_at: find_descendant_text(node, "date"),
            });
        } else if name.eq_ignore_ascii_case("item") {
            let title = find_descendant_text(node, "title").unwrap_or_else(|| "item".to_string());
            let res_node = node.children().find(|child| {
                child.is_element() && child.tag_name().name().eq_ignore_ascii_case("res")
            });
            let Some(res) = res_node else {
                continue;
            };
            let Some(url_text) = res.text().map(|v| v.trim()).filter(|v| !v.is_empty()) else {
                continue;
            };
            let size = res.attribute("size").and_then(|v| v.parse::<u64>().ok());
            entries.push(DlnaBrowseEntry {
                name: title,
                path: url_text.to_string(),
                is_dir: false,
                size,
                modified_at: find_descendant_text(node, "date"),
            });
        }
    }

    entries.sort_by(|left, right| match (left.is_dir, right.is_dir) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => left.name.to_lowercase().cmp(&right.name.to_lowercase()),
    });

    Ok(DlnaBrowseResult {
        path: normalize_object_id(object_id),
        entries,
    })
}

fn find_descendant_text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.descendants()
        .find(|child| child.is_element() && child.tag_name().name().eq_ignore_ascii_case(name))
        .and_then(|child| child.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn normalize_object_id(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::{get, post}, Router};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    use tokio::{net::TcpListener, task::JoinHandle};

    async fn serve_fixture(router: Router) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (address, server)
    }

    fn fixture_key(address: SocketAddr) -> DirectoryServiceKey {
        DirectoryServiceKey {
            description_url: Url::parse(&format!("http://{address}/description.xml")).unwrap(),
            proxy: None,
        }
    }

    fn description(control_url: &str) -> String {
        format!("<root><service><serviceType>urn:schemas-upnp-org:service:ContentDirectory:1</serviceType><controlURL>{control_url}</controlURL></service></root>")
    }

    fn browse_response(title: &str) -> String {
        let didl = format!(r#"<DIDL-Lite><container id="1"><title>{title}</title></container></DIDL-Lite>"#);
        format!("<Envelope><Body><Result>{}</Result></Body></Envelope>", xml_escape(&didl))
    }

    #[tokio::test]
    async fn a_refused_cached_endpoint_is_refreshed_and_retried_on_the_new_port() {
        let (old_address, old_server) = serve_fixture(Router::new().route(
            "/control",
            post(|| async { ([("connection", "close")], browse_response("Old")) }),
        )).await;
        let description_requests = Arc::new(AtomicUsize::new(0));
        let switched = Arc::new(AtomicBool::new(false));
        let router = Router::new()
            .route("/description.xml", get({
                let switched = switched.clone();
                let description_requests = description_requests.clone();
                move || {
                    let switched = switched.clone();
                    let description_requests = description_requests.clone();
                    async move {
                        description_requests.fetch_add(1, Relaxed);
                        if switched.load(Relaxed) {
                            description("/control")
                        } else {
                            description(&format!("http://{old_address}/control"))
                        }
                    }
                }
            }))
            .route("/control", post(|| async { browse_response("New") }));
        let (address, server) = serve_fixture(router).await;
        let client = Client::builder().no_proxy().pool_max_idle_per_host(0).build().unwrap();
        let state = Mutex::new(DlnaHttpState::default());
        let key = fixture_key(address);

        let old = browse_with_client(&state, &client, &key, "0").await.unwrap();
        assert_eq!(old.entries[0].name, "Old");
        switched.store(true, Relaxed);
        old_server.abort();
        assert!(old_server.await.unwrap_err().is_cancelled());

        let new = browse_with_client(&state, &client, &key, "0").await.unwrap();
        assert_eq!(new.entries[0].name, "New");
        assert_eq!(description_requests.load(Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn a_timed_out_endpoint_is_invalidated_for_the_next_browse() {
        let switched = Arc::new(AtomicBool::new(false));
        let description_requests = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/description.xml", get({
                let switched = switched.clone();
                let description_requests = description_requests.clone();
                move || {
                    let switched = switched.clone();
                    let description_requests = description_requests.clone();
                    async move {
                        description_requests.fetch_add(1, Relaxed);
                        description(if switched.load(Relaxed) { "/new" } else { "/old" })
                    }
                }
            }))
            .route("/old", post({
                let switched = switched.clone();
                move || {
                    let switched = switched.clone();
                    async move {
                        if switched.load(Relaxed) {
                            std::future::pending().await
                        } else {
                            browse_response("Old")
                        }
                    }
                }
            }))
            .route("/new", post(|| async { browse_response("New") }));
        let (address, server) = serve_fixture(router).await;
        let client = Client::builder().no_proxy().read_timeout(Duration::from_millis(500)).build().unwrap();
        let state = Mutex::new(DlnaHttpState::default());
        let key = fixture_key(address);

        browse_with_client(&state, &client, &key, "0").await.unwrap();
        switched.store(true, Relaxed);
        assert!(browse_with_client(&state, &client, &key, "0").await.is_err());
        assert_eq!(description_requests.load(Relaxed), 1);

        let new = browse_with_client(&state, &client, &key, "0").await.unwrap();
        assert_eq!(new.entries[0].name, "New");
        assert_eq!(description_requests.load(Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn endpoint_refresh_skips_cold_and_soap_errors_and_does_not_retry_the_same_url() {
        let missing = Arc::new(AtomicBool::new(true));
        let description_requests = Arc::new(AtomicUsize::new(0));
        let control_requests = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route("/description.xml", get({
                let description_requests = description_requests.clone();
                move || async move {
                    description_requests.fetch_add(1, Relaxed);
                    description("/control")
                }
            }))
            .route("/control", post({
                let missing = missing.clone();
                let control_requests = control_requests.clone();
                move || async move {
                    control_requests.fetch_add(1, Relaxed);
                    if missing.load(Relaxed) {
                        (StatusCode::NOT_FOUND, "")
                    } else {
                        (StatusCode::INTERNAL_SERVER_ERROR, "<Fault><errorCode>701</errorCode></Fault>")
                    }
                }
            }));
        let (address, server) = serve_fixture(router).await;
        let client = Client::builder().no_proxy().build().unwrap();
        let state = Mutex::new(DlnaHttpState::default());
        let key = fixture_key(address);

        assert!(browse_with_client(&state, &client, &key, "0").await.is_err());
        assert_eq!(description_requests.load(Relaxed), 1);

        missing.store(false, Relaxed);
        assert!(browse_with_client(&state, &client, &key, "invalid").await.is_err());
        assert_eq!(description_requests.load(Relaxed), 1);

        missing.store(true, Relaxed);
        assert!(browse_with_client(&state, &client, &key, "0").await.is_err());
        assert_eq!(description_requests.load(Relaxed), 2);
        assert_eq!(control_requests.load(Relaxed), 3);

        assert!(browse_with_client(&state, &client, &key, "0").await.is_err());
        assert_eq!(description_requests.load(Relaxed), 2);
        assert_eq!(control_requests.load(Relaxed), 4);
        server.abort();
    }

    #[test]
    fn an_old_endpoint_failure_does_not_invalidate_its_replacement() {
        let mut state = DlnaHttpState::default();
        let key = fixture_key("127.0.0.1:10000".parse().unwrap());
        let old = state.directory_service_entry(&key);
        let fresh = state.refresh_directory_service(&key, &old).unwrap();

        state.invalidate_directory_service(&old);
        assert!(Arc::ptr_eq(&fresh, &state.directory_service_entry(&key)));
        let joined = state.refresh_directory_service(&key, &old).unwrap();
        assert!(Arc::ptr_eq(&fresh, &joined));
        assert!(state.refresh_directory_service(&key, &fresh).is_none());
    }

    #[test]
    fn directory_service_lookups_share_in_flight_work_and_expire_per_proxy() {
        let mut state = DlnaHttpState::default();
        let direct = DirectoryServiceKey {
            description_url: Url::parse("http://nas.local/description.xml").unwrap(),
            proxy: None,
        };
        let proxied = DirectoryServiceKey {
            proxy: Some("http://proxy.local:8080".to_string()),
            ..direct.clone()
        };

        let direct_entry = state.directory_service_entry(&direct);
        let proxied_entry = state.directory_service_entry(&proxied);
        assert!(!Arc::ptr_eq(&direct_entry, &proxied_entry));
        assert!(Arc::ptr_eq(&direct_entry, &state.directory_service_entry(&direct)));

        let now = Instant::now();
        assert!(direct_entry.lookup.set(DirectoryServiceLookup {
            service: Err("expired lookup".to_string()),
            expires_at: now,
        }).is_ok());
        assert!(!Arc::ptr_eq(&direct_entry, &state.directory_service_entry(&direct)));
        assert!(Arc::ptr_eq(&proxied_entry, &state.directory_service_entry(&proxied)));
    }
}
