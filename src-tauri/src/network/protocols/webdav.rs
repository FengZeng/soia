use crate::store::network_connection_store::NetworkConnectionRecord;
use percent_encoding::percent_decode_str;
use reqwest::{Client, Method};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

mod requests;

const PROPFIND_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
    <d:getcontentlength/>
    <d:getlastmodified/>
    <d:creationdate/>
  </d:prop>
</d:propfind>"#;

const BROWSE_CLIENT_LIMIT: usize = 16;

#[derive(PartialEq, Eq)]
enum BrowseClientPolicy {
    Strict { proxy: Option<String> },
    Pinned { certificate: String },
}

static BROWSE_CLIENTS: Mutex<VecDeque<(BrowseClientPolicy, Client)>> =
    Mutex::new(VecDeque::new());

#[derive(Clone)]
pub struct WebdavBrowseEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified_at: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Clone)]
pub struct WebdavBrowseResult {
    pub path: String,
    pub entries: Vec<WebdavBrowseEntry>,
}

pub fn normalize_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }

    let with_leading = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    };

    with_leading.trim_end_matches('/').to_string()
}

fn decode_segment(value: &str) -> String {
    percent_decode_str(value).decode_utf8_lossy().to_string()
}

fn decode_path_segments(url: &Url) -> Vec<String> {
    url.path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(decode_segment)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_base_url(connection: &NetworkConnectionRecord) -> Result<Url, String> {
    let normalized_base_url = super::normalize_http_base_url(&connection.base_url);
    let mut url =
        Url::parse(&normalized_base_url).map_err(|e| format!("Invalid WebDAV URL: {}", e))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("WebDAV URL must start with http:// or https://".into());
    }
    if url.cannot_be_a_base() {
        return Err("WebDAV URL must be hierarchical".into());
    }
    if url.path().is_empty() {
        url.set_path("/");
    }
    Ok(url)
}

fn build_target_url(base: &Url, root_segments: &[String], path: &str) -> Result<Url, String> {
    let mut url = base.clone();
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "WebDAV URL path cannot be modified".to_string())?;
        let relative = path.split('/').filter(|segment| !segment.is_empty());
        segments.clear().extend(root_segments.iter().map(String::as_str).chain(relative));
    }

    // Some WebDAV servers require these escapes. Preserve existing escapes
    // from the segment encoder, especially literal percent signs in names.
    if url.path().contains(['[', ']']) {
        let path = url.path().replace('[', "%5B").replace(']', "%5D");
        url.set_path(&path);
    }

    Ok(url)
}

fn browse_client(proxy_key: Option<&str>, certificate: Option<&str>) -> Result<Client, String> {
    let policy = match certificate {
        Some(certificate) => BrowseClientPolicy::Pinned { certificate: certificate.to_owned() },
        None => BrowseClientPolicy::Strict { proxy: proxy_key.map(str::to_owned) },
    };
    let mut clients = BROWSE_CLIENTS.lock().map_err(|error| error.to_string())?;
    if let Some(index) = clients.iter().position(|(key, _)| key == &policy) {
        if let Some(entry) = clients.remove(index) {
            let client = entry.1.clone();
            clients.push_back(entry);
            return Ok(client);
        }
    }

    let builder = Client::builder()
        .timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(4)
        .redirect(crate::network::tls::no_tls_downgrade_redirects());
    let builder = match &policy {
        BrowseClientPolicy::Strict { proxy: Some(proxy) } => {
            builder.proxy(reqwest::Proxy::all(proxy).map_err(|error| error.to_string())?)
        }
        BrowseClientPolicy::Strict { proxy: None } => builder,
        BrowseClientPolicy::Pinned { certificate } => {
            crate::network::tls::configure_pinned_client_builder(builder, Some(certificate))?
        }
    };
    let client = builder.build().map_err(|error| error.to_string())?;
    if clients.len() == BROWSE_CLIENT_LIMIT {
        clients.pop_front();
    }
    clients.push_back((policy, client.clone()));
    Ok(client)
}

fn apply_auth(
    request: reqwest::RequestBuilder,
    connection: &NetworkConnectionRecord,
) -> reqwest::RequestBuilder {
    let username = connection.username.trim();
    if username.is_empty() {
        return request;
    }
    let password = if connection.password.is_empty() {
        None
    } else {
        Some(connection.password.as_str())
    };
    request.basic_auth(username, password)
}

fn node_text(node: roxmltree::Node<'_, '_>, tag_name: &str) -> Option<String> {
    node.descendants()
        .find(|item| item.is_element() && item.tag_name().name().eq_ignore_ascii_case(tag_name))
        .and_then(|item| item.text())
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn href_to_absolute_url(request_url: &Url, href: &str) -> Option<Url> {
    Url::parse(href)
        .ok()
        .or_else(|| request_url.join(href).ok())
}

fn to_connection_path(root_segments: &[String], url: &Url) -> Option<String> {
    let segments = decode_path_segments(url);
    if segments.len() < root_segments.len() {
        return None;
    }
    if !segments
        .iter()
        .zip(root_segments.iter())
        .all(|(a, b)| a == b)
    {
        return None;
    }

    let relative = &segments[root_segments.len()..];
    if relative.is_empty() {
        return Some("/".to_string());
    }
    Some(format!("/{}", relative.join("/")))
}

pub async fn list_directory(
    app: &tauri::AppHandle,
    connection: &NetworkConnectionRecord,
    path: &str,
) -> Result<WebdavBrowseResult, String> {
    let proxy_key = if connection.tls_certificate_der.is_none() {
        crate::network::proxy::current_proxy_key(app)?
    } else {
        None
    };
    requests::share_directory_request(app, connection, normalize_path(path), proxy_key).await
}

async fn request_directory(
    app: &tauri::AppHandle,
    connection: &NetworkConnectionRecord,
    normalized_path: &str,
    proxy_key: Option<&str>,
) -> Result<WebdavBrowseResult, String> {
    let base_url = parse_base_url(connection)?;
    let root_segments = decode_path_segments(&base_url);
    let target_url = build_target_url(&base_url, &root_segments, normalized_path)?;

    let propfind = Method::from_bytes(b"PROPFIND").map_err(|e| e.to_string())?;
    let send = |client: &Client| {
        apply_auth(
            client
                .request(propfind.clone(), target_url.clone())
                .header("Depth", "1")
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(PROPFIND_BODY),
            connection,
        )
        .send()
    };
    let saved_certificate = connection.tls_certificate_der.as_deref();
    let client = browse_client(proxy_key, saved_certificate)?;
    let response = match send(&client).await {
        Ok(response) => response,
        Err(error)
            if saved_certificate.is_none()
                && proxy_key.is_none()
                && base_url.scheme() == "https"
                && crate::network::tls::is_certificate_error(&error) =>
        {
            let strict_error = error.to_string();
            let certificate = crate::network::tls::trust_local_certificate(
                app,
                connection,
                &target_url,
            )
            .await
            .map_err(|trust_error| format!("{strict_error}; {trust_error}"))?;
            let client = browse_client(proxy_key, Some(&certificate))?;
            send(&client).await.map_err(|error| error.to_string())?
        }
        Err(error) => return Err(error.to_string()),
    };

    let status = response.status();
    if !status.is_success() {
        return Err(format!("WebDAV browse failed: {}", status));
    }

    let body = response.text().await.map_err(|e| e.to_string())?;
    let document = roxmltree::Document::parse(&body).map_err(|e| e.to_string())?;

    let mut entries: Vec<WebdavBrowseEntry> = Vec::new();
    for response_node in document
        .descendants()
        .filter(|item| item.is_element() && item.tag_name().name().eq_ignore_ascii_case("response"))
    {
        let Some(href) = node_text(response_node, "href") else {
            continue;
        };
        let Some(href_url) = href_to_absolute_url(&target_url, &href) else {
            continue;
        };
        let Some(connection_path) = to_connection_path(&root_segments, &href_url) else {
            continue;
        };

        if normalize_path(&connection_path) == normalized_path {
            continue;
        }

        let is_dir = response_node.descendants().any(|item| {
            item.is_element() && item.tag_name().name().eq_ignore_ascii_case("collection")
        });
        let name = connection_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }

        let size =
            node_text(response_node, "getcontentlength").and_then(|value| value.parse().ok());
        let modified_at = node_text(response_node, "getlastmodified");
        let created_at = node_text(response_node, "creationdate");

        entries.push(WebdavBrowseEntry {
            name,
            path: connection_path,
            is_dir,
            size,
            modified_at,
            created_at,
        });
    }

    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));

    Ok(WebdavBrowseResult {
        path: normalized_path.to_owned(),
        entries,
    })
}

pub fn build_playback_url(
    connection: &NetworkConnectionRecord,
    file_path: &str,
) -> Result<String, String> {
    let base_url = parse_base_url(connection)?;
    let root_segments = decode_path_segments(&base_url);
    build_target_url(&base_url, &root_segments, &normalize_path(file_path))
        .map(|target| target.to_string())
}

#[cfg(test)]
mod tests {
    use super::{apply_auth, browse_client, build_playback_url, parse_base_url};
    use crate::store::network_connection_store::NetworkConnectionRecord;

    fn connection(base_url: &str) -> NetworkConnectionRecord {
        NetworkConnectionRecord {
            id: "connection".to_string(),
            label: "WebDAV".to_string(),
            protocol: "webdav".to_string(),
            base_url: base_url.to_string(),
            username: String::new(),
            password: String::new(),
            smb_use_explicit_credentials: None,
            default_path: "/".to_string(),
            tls_certificate_der: None,
            added_order: None,
        }
    }

    #[test]
    fn keeps_custom_ports_when_the_scheme_is_missing() {
        for base_url in ["192.168.31.25:5244/dav", "nas:5244/dav", "nas.local:5244"] {
            let url = parse_base_url(&connection(base_url))
                .unwrap_or_else(|error| panic!("{base_url}: {error}"));
            assert_eq!(url.scheme(), "http");
            assert_eq!(url.port(), Some(5244));
        }
    }

    #[test]
    fn keeps_explicit_schemes_and_ports() {
        let url = parse_base_url(&connection("https://example.com:8443/webdav")).unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.port(), Some(8443));
        assert_eq!(url.path(), "/webdav");
    }

    #[test]
    fn rejects_non_http_schemes() {
        let error = parse_base_url(&connection("smb://nas/media")).unwrap_err();
        assert!(error.contains("http://"), "unexpected error: {error}");
    }

    #[test]
    fn playback_url_keeps_the_custom_port() {
        let url = build_playback_url(&connection("192.168.31.25:5244/dav"), "/movies/a b[1].mkv")
            .unwrap();
        assert_eq!(url, "http://192.168.31.25:5244/dav/movies/a%20b%5B1%5D.mkv");
    }

    #[test]
    fn playback_url_preserves_literal_escapes_in_webdav_names() {
        let connection = connection("https://example.test/dav%2520");
        let url = build_playback_url(&connection, "/movies/clip%20 [中字].mkv").unwrap();
        assert_eq!(
            url,
            "https://example.test/dav%2520/movies/clip%2520%20%5B%E4%B8%AD%E5%AD%97%5D.mkv"
        );
    }

    #[tokio::test]
    async fn reuses_the_http_connection_with_authentication_set_per_request() {
        use axum::extract::ConnectInfo;
        use axum::http::{header, HeaderMap};
        use std::net::SocketAddr;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(
            |ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap| async move {
                let auth = headers.get(header::AUTHORIZATION).unwrap().to_str().unwrap();
                format!("{} {auth}", peer.port())
            },
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap();
        });

        let mut connection = connection(&url);
        let mut responses = Vec::new();
        for username in ["one", "two"] {
            connection.username = username.to_owned();
            let request = browse_client(None, None).unwrap().request(
                reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
                &url,
            );
            responses.push(apply_auth(request, &connection).send().await.unwrap().text().await.unwrap());
        }
        server.abort();
        let (first_peer, first_auth) = responses[0].split_once(' ').unwrap();
        let (second_peer, second_auth) = responses[1].split_once(' ').unwrap();
        assert_eq!(first_peer, second_peer);
        assert_eq!(first_auth, "Basic b25lOg==");
        assert_eq!(second_auth, "Basic dHdvOg==");
    }
}
