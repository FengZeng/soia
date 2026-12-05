use crate::network::protocols::normalize_http_base_url;
use crate::network::service::{protocol_from_str, BrowseProtocol};
use crate::store::network_connection_store::{list_network_connections, NetworkConnectionRecord};
use futures_util::stream::{self, StreamExt};
use hyper_util::client::proxy::matcher::Matcher;
use reqwest::header::{HeaderMap, PROXY_AUTHENTICATE};
use reqwest::{Client, ClientBuilder, StatusCode};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::{Host, Url};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const HTTP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
const CONCURRENT_CHECKS: usize = 8;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkConnectionTarget {
    id: String,
    protocol: String,
    base_url: String,
}

#[derive(Debug, Eq, Hash, PartialEq)]
enum Endpoint {
    Http {
        url: Url,
        certificate: Option<String>,
    },
    Tcp(String, u16),
}

fn saved_certificate<'a>(
    connections: &'a [NetworkConnectionRecord],
    id: &str,
    url: &Url,
) -> Option<&'a str> {
    let saved = connections.iter().find(|item| item.id == id)?;
    if protocol_from_str(&saved.protocol) != Some(BrowseProtocol::Webdav) {
        return None;
    }

    let certificate = saved.tls_certificate_der.as_deref()?.trim();
    let saved_url = Url::parse(&normalize_http_base_url(&saved.base_url)).ok()?;
    (!certificate.is_empty() && saved_url.origin() == url.origin()).then_some(certificate)
}

fn endpoint(
    target: &NetworkConnectionTarget,
    saved_connections: Option<&[NetworkConnectionRecord]>,
) -> Option<Endpoint> {
    let protocol = protocol_from_str(&target.protocol);
    let base_url = match protocol {
        Some(BrowseProtocol::Webdav | BrowseProtocol::Dlna) => {
            Cow::Owned(normalize_http_base_url(&target.base_url))
        }
        _ => Cow::Borrowed(target.base_url.trim()),
    };
    let mut url = Url::parse(&base_url).ok()?;
    if url.port() == Some(0) {
        return None;
    }

    let port = match (protocol, url.scheme()) {
        (Some(BrowseProtocol::Webdav | BrowseProtocol::Dlna), "http" | "https") => {
            // Probing the origin avoids sending shared paths or URL tokens in the background.
            url.set_password(None).ok()?;
            url.set_username("").ok()?;
            url.set_path("/");
            url.set_query(None);
            url.set_fragment(None);

            let certificate = if protocol == Some(BrowseProtocol::Webdav) {
                // A storage error cannot tell us whether this WebDAV server requires a TLS pin.
                saved_certificate(saved_connections?, &target.id, &url).map(str::to_owned)
            } else {
                None
            };
            return Some(Endpoint::Http { url, certificate });
        }
        (Some(BrowseProtocol::Smb), "smb") => url.port().unwrap_or(445),
        (None, "ftp") if target.protocol.trim().eq_ignore_ascii_case("ftp") => {
            url.port_or_known_default()?
        }
        _ => return None,
    };
    let host = match url.host()? {
        Host::Domain(host) if !host.is_empty() => host.to_ascii_lowercase(),
        Host::Domain(_) => return None,
        Host::Ipv4(address) => address.to_string(),
        Host::Ipv6(address) => address.to_string(),
    };
    Some(Endpoint::Tcp(host, port))
}

fn http_probe_builder() -> ClientBuilder {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(HTTP_RESPONSE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
}

enum HttpProbeProxy {
    Explicit,
    System(Matcher),
}

impl HttpProbeProxy {
    fn forwards_plain_http(&self, url: &Url) -> bool {
        if url.scheme() != "http" {
            return false;
        }

        match self {
            Self::Explicit => true, // The app's proxy setting accepts only HTTP proxies.
            Self::System(matcher) => url
                .as_str()
                .parse()
                .ok()
                .and_then(|uri| matcher.intercept(&uri))
                .is_some_and(|proxy| matches!(proxy.uri().scheme_str(), Some("http" | "https"))),
        }
    }
}

struct HttpProbeClient {
    client: Client,
    proxy: HttpProbeProxy,
}

fn unpinned_client(proxy: Option<&str>) -> Result<HttpProbeClient, reqwest::Error> {
    let builder = http_probe_builder();
    let (builder, proxy) = match proxy {
        Some(proxy) => (
            builder.proxy(reqwest::Proxy::all(proxy)?),
            HttpProbeProxy::Explicit,
        ),
        // Match reqwest's automatic decisions without changing its connector.
        None => (builder, HttpProbeProxy::System(Matcher::from_system())),
    };
    Ok(HttpProbeClient {
        client: builder.build()?,
        proxy,
    })
}

fn has_proxy_status_error(headers: &HeaderMap) -> bool {
    headers.get_all("proxy-status").iter().any(|value| {
        let Ok(value) = value.to_str() else {
            return false;
        };

        // A Proxy-Status parameter starts at a semicolon outside a quoted string.
        let mut quoted = false;
        let mut characters = value.char_indices();
        while let Some((index, character)) = characters.next() {
            match character {
                '\\' if quoted => {
                    characters.next();
                }
                '"' => quoted = !quoted,
                ';' if !quoted && value[index + 1..].trim_start().starts_with("error=") => {
                    return true;
                }
                _ => {}
            }
        }
        false
    })
}

async fn is_reachable(endpoint: Endpoint, default_http_client: Option<&HttpProbeClient>) -> bool {
    match endpoint {
        Endpoint::Http { url, certificate } => {
            let (client, forwarded) = match certificate {
                Some(certificate) => (
                    crate::network::tls::configure_pinned_client_builder(
                        http_probe_builder(),
                        Some(certificate.as_str()),
                    )
                    .ok()
                    .and_then(|builder| {
                        builder.redirect(reqwest::redirect::Policy::none()).build().ok()
                    }),
                    false,
                ),
                None => {
                    let Some(client) = default_http_client else {
                        return false;
                    };
                    (
                        Some(client.client.clone()),
                        client.proxy.forwards_plain_http(&url),
                    )
                }
            };
            let Some(client) = client else {
                return false;
            };
            client.head(url).send().await.is_ok_and(|response| {
                let status = response.status();
                let headers = response.headers();
                let ambiguous_proxy_response =
                    forwarded && (status == StatusCode::FORBIDDEN || status.is_redirection());
                status != StatusCode::PROXY_AUTHENTICATION_REQUIRED
                    && !ambiguous_proxy_response
                    && (!status.is_server_error() || status == StatusCode::NOT_IMPLEMENTED)
                    && !headers.contains_key(PROXY_AUTHENTICATE)
                    && !has_proxy_status_error(headers)
            })
        }
        Endpoint::Tcp(host, port) => {
            matches!(
                timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port))).await,
                Ok(Ok(_))
            )
        }
    }
}

fn group_endpoints(
    targets: Vec<NetworkConnectionTarget>,
    saved_connections: Option<&[NetworkConnectionRecord]>,
) -> HashMap<Endpoint, Vec<String>> {
    let mut endpoints = HashMap::<_, Vec<_>>::new();
    for target in targets {
        if let Some(address) = endpoint(&target, saved_connections) {
            endpoints.entry(address).or_default().push(target.id);
        }
    }
    endpoints
}

async fn check_endpoints(
    endpoints: HashMap<Endpoint, Vec<String>>,
    default_http_client: Option<&HttpProbeClient>,
) -> Vec<String> {
    stream::iter(endpoints)
        .map(|(endpoint, ids)| async move {
            if is_reachable(endpoint, default_http_client).await {
                ids
            } else {
                Vec::new()
            }
        })
        .buffer_unordered(CONCURRENT_CHECKS)
        .fold(Vec::new(), |mut online, ids| async move {
            online.extend(ids);
            online
        })
        .await
}

pub(crate) async fn check_connections(
    app: &tauri::AppHandle,
    targets: Vec<NetworkConnectionTarget>,
) -> Vec<String> {
    let has_webdav_targets = targets
        .iter()
        .any(|target| protocol_from_str(&target.protocol) == Some(BrowseProtocol::Webdav));
    let saved = if has_webdav_targets {
        list_network_connections(app).ok()
    } else {
        None
    };
    let endpoints = group_endpoints(targets, saved.as_deref());
    let default_http_client = if endpoints
        .keys()
        .any(|endpoint| matches!(endpoint, Endpoint::Http { certificate: None, .. }))
    {
        crate::network::proxy::current_proxy_key(app)
            .ok()
            .and_then(|proxy| unpinned_client(proxy.as_deref()).ok())
    } else {
        None
    };
    check_endpoints(endpoints, default_http_client.as_ref()).await
}

#[cfg(test)]
mod tests {
    use super::{
        check_endpoints, endpoint, group_endpoints, http_probe_builder, unpinned_client,
        Endpoint, HttpProbeClient, HttpProbeProxy, NetworkConnectionTarget, CONNECT_TIMEOUT,
        HTTP_RESPONSE_TIMEOUT,
    };
    use crate::store::network_connection_store::NetworkConnectionRecord;
    use hyper_util::client::proxy::matcher::Matcher;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpSocket};
    use tokio::task::JoinHandle;
    use tokio::time::{sleep, timeout};
    use url::Url;

    fn target(id: &str, protocol: &str, base_url: &str) -> NetworkConnectionTarget {
        NetworkConnectionTarget {
            id: id.into(),
            protocol: protocol.into(),
            base_url: base_url.into(),
        }
    }

    #[test]
    fn resolves_connection_host_and_port() {
        for (protocol, url, origin) in [
            ("webdav", "nas.local:5244/dav", "http://nas.local:5244/"),
            ("http-dlna", "https://media.local/device.xml", "https://media.local/"),
        ] {
            assert_eq!(
                endpoint(&target("test", protocol, url), Some(&[])),
                Some(Endpoint::Http { url: Url::parse(origin).unwrap(), certificate: None }),
            );
        }

        for (protocol, url, host, port) in [
            ("smb", "smb://user:password@nas.local/share", "nas.local", 445),
            ("samba", "smb://[2001:db8::1]:1445/share", "2001:db8::1", 1445),
            ("ftp", "ftp://files.local/archive", "files.local", 21),
        ] {
            assert_eq!(
                endpoint(&target("test", protocol, url), None),
                Some(Endpoint::Tcp(host.into(), port)),
            );
        }
    }

    #[test]
    fn skips_invalid_or_mismatched_targets() {
        for (protocol, url) in [
            ("webdav", ""),
            ("webdav", "smb://nas.local/share"),
            ("smb", "smb:///share"),
            ("smb", "smb://nas.local:0/share"),
            ("http-dlna", "https://[broken]"),
            ("other", "https://media.local"),
        ] {
            assert!(endpoint(&target("test", protocol, url), Some(&[])).is_none());
        }
    }

    #[test]
    fn pin_is_used_only_for_the_saved_webdav_id_and_origin() {
        let saved = [NetworkConnectionRecord {
            id: "dav".into(),
            label: "Local WebDAV".into(),
            protocol: "webdav".into(),
            base_url: "https://nas.local:443/dav".into(),
            username: String::new(),
            password: String::new(),
            smb_use_explicit_credentials: None,
            default_path: "/".into(),
            tls_certificate_der: Some("1234".into()),
        }];
        for (id, origin, certificate) in [
            ("dav", "https://nas.local/", Some("1234")),
            ("dav", "https://nas.local:8443/", None),
            ("copy", "https://nas.local/", None),
        ] {
            assert_eq!(
                endpoint(&target(id, "webdav", origin), Some(&saved)),
                Some(Endpoint::Http {
                    url: Url::parse(origin).unwrap(),
                    certificate: certificate.map(str::to_owned),
                }),
            );
        }
        assert!(endpoint(&target("dav", "webdav", "https://nas.local/"), None).is_none());
    }

    #[tokio::test]
    async fn returns_ids_for_ports_accepting_tcp_connections_without_http_client() {
        let open = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let closed = TcpSocket::new_v4().unwrap();
        closed.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let open_addr = open.local_addr().unwrap();
        let closed_addr = closed.local_addr().unwrap();
        let endpoints = group_endpoints(vec![
            target("ftp", "ftp", &format!("ftp://{open_addr}/archive")),
            target("smb", "smb", &format!("smb://{open_addr}/share")),
            target("closed", "smb", &format!("smb://{closed_addr}/share")),
            target("dav", "webdav", &format!("http://{open_addr}/dav")),
        ], Some(&[]));
        let mut online = check_endpoints(endpoints, None).await;
        online.sort_unstable();
        assert_eq!(online, ["ftp", "smb"]);
    }

    fn reply_once(
        listener: TcpListener,
        status: &'static str,
        headers: &'static str,
        delay: Duration,
    ) -> JoinHandle<String> {
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            if !delay.is_zero() {
                sleep(delay).await;
            }
            let response =
                format!("HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n");
            socket.get_mut().write_all(response.as_bytes()).await.unwrap();
            request
        })
    }

    #[test]
    fn detects_forwarded_http_without_treating_tunnels_or_bypasses_as_forwarded() {
        let route = HttpProbeProxy::System(
            Matcher::builder()
                .all("https://proxy.invalid:3128")
                .no("direct.invalid")
                .build(),
        );
        for (url, forwarded) in [
            ("http://origin.invalid/", true),
            ("http://direct.invalid/", false),
            ("https://origin.invalid/", false),
        ] {
            assert_eq!(route.forwards_plain_http(&Url::parse(url).unwrap()), forwarded);
        }

        let socks = HttpProbeProxy::System(
            Matcher::builder().all("socks5h://proxy.invalid:1080").build(),
        );
        assert!(!socks.forwards_plain_http(&Url::parse("http://origin.invalid/").unwrap()));
    }

    #[tokio::test]
    async fn http_probe_uses_proxy_without_forwarding_credentials() {
        for (status, headers, is_online) in [
            ("302 Found", "Location: http://redirect.invalid/\r\n", false),
            ("401 Unauthorized", "", true),
            ("403 Forbidden", "", false),
            ("501 Not Implemented", "", true),
            ("407 Proxy Authentication Required", "", false),
            ("502 Bad Gateway", "", false),
            ("503 Service Unavailable", "", false),
            ("504 Gateway Timeout", "", false),
        ] {
            let proxy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
            let client = unpinned_client(Some(&proxy_url)).unwrap();
            let response = reply_once(proxy, status, headers, Duration::ZERO);
            let endpoints = group_endpoints(vec![target(
                "dav",
                "webdav",
                "http://origin-user:origin-password@origin.invalid/private-path?token=private#fragment",
            )], Some(&[]));
            let online = check_endpoints(endpoints, Some(&client)).await;
            let request = timeout(Duration::from_secs(3), response).await.unwrap().unwrap();
            assert!(request.starts_with("HEAD http://origin.invalid/ HTTP/1.1\r\n"));
            let request = request.to_ascii_lowercase();
            assert!(!request.contains("authorization"));
            assert!(!request.contains("origin-user"));
            assert!(!request.contains("origin-password"));
            assert!(!request.contains("private"));
            assert_eq!(online, if is_online { vec!["dav"] } else { vec![] });
        }
    }

    #[tokio::test]
    async fn accepts_origin_redirects_and_auth_errors_without_following_redirects() {
        let client = HttpProbeClient {
            client: http_probe_builder().no_proxy().build().unwrap(),
            proxy: HttpProbeProxy::System(Matcher::builder().build()),
        };
        for (status, headers, is_online) in [
            ("302 Found", "Location: /redirect\r\n", true),
            ("401 Unauthorized", "", true),
            ("403 Forbidden", "", true),
            (
                "403 Forbidden",
                "Proxy-Status: relay; details=\"quoted \\\"; error=example\", edge; received-status=403\r\n",
                true,
            ),
            (
                "403 Forbidden",
                "Proxy-Status: relay; received-status=403\r\nProxy-Status: edge; error=http_request_denied\r\n",
                false,
            ),
            (
                "200 OK",
                "Proxy-Status: relay; details=\"policy\"; error=proxy_internal_response\r\n",
                false,
            ),
            ("403 Forbidden", "Proxy-Authenticate: Basic realm=\"proxy\"\r\n", false),
        ] {
            let origin = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = origin.local_addr().unwrap();
            let response = reply_once(origin, status, headers, Duration::ZERO);
            let endpoints = group_endpoints(
                vec![target("dav", "webdav", &format!("http://{address}/dav"))],
                Some(&[]),
            );
            let online = check_endpoints(endpoints, Some(&client)).await;
            let request = timeout(Duration::from_secs(3), response).await.unwrap().unwrap();
            assert!(request.starts_with("HEAD / HTTP/1.1\r\n"));
            assert_eq!(online, if is_online { vec!["dav"] } else { vec![] });
        }
    }

    #[tokio::test]
    async fn accepts_delayed_http_response_and_bounds_stalled_response() {
        let client = HttpProbeClient {
            client: http_probe_builder().no_proxy().build().unwrap(),
            proxy: HttpProbeProxy::System(Matcher::builder().build()),
        };
        let delayed = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let stalled = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let delayed_address = delayed.local_addr().unwrap();
        let stalled_address = stalled.local_addr().unwrap();

        let delayed_response = reply_once(
            delayed,
            "200 OK",
            "",
            CONNECT_TIMEOUT + Duration::from_millis(250),
        );
        let stalled_response = reply_once(stalled, "200 OK", "", Duration::from_secs(30));

        let endpoints = group_endpoints(
            vec![
                target("delayed", "webdav", &format!("http://{delayed_address}/dav")),
                target("stalled", "webdav", &format!("http://{stalled_address}/dav")),
            ],
            Some(&[]),
        );
        let online = timeout(
            HTTP_RESPONSE_TIMEOUT + Duration::from_secs(2),
            check_endpoints(endpoints, Some(&client)),
        )
        .await
        .expect("a stalled HTTP probe should finish within the response timeout");

        stalled_response.abort();
        assert_eq!(online, ["delayed"]);
        assert!(delayed_response.await.unwrap().starts_with("HEAD / HTTP/1.1\r\n"));
    }
}
