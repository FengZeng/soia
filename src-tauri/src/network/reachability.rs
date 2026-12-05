use crate::network::protocols::normalize_http_base_url;
use crate::network::service::{protocol_from_str, BrowseProtocol};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::{Host, Url};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const CONCURRENT_CHECKS: usize = 8;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkConnectionTarget {
    id: String,
    protocol: String,
    base_url: String,
}

fn endpoint(target: &NetworkConnectionTarget) -> Option<(String, u16)> {
    let protocol = protocol_from_str(&target.protocol);
    let base_url = match protocol {
        Some(BrowseProtocol::Webdav | BrowseProtocol::Dlna) => {
            Cow::Owned(normalize_http_base_url(&target.base_url))
        }
        _ => Cow::Borrowed(target.base_url.trim()),
    };
    let url = Url::parse(&base_url).ok()?;
    let port = match (protocol, url.scheme()) {
        (Some(BrowseProtocol::Webdav | BrowseProtocol::Dlna), "http" | "https") => {
            url.port_or_known_default()?
        }
        (Some(BrowseProtocol::Smb), "smb") => url.port().unwrap_or(445),
        (None, "ftp") if target.protocol.trim().eq_ignore_ascii_case("ftp") => {
            url.port_or_known_default()?
        }
        _ => return None,
    };
    if port == 0 {
        return None;
    }
    let host = match url.host()? {
        Host::Domain(host) if !host.is_empty() => host.to_ascii_lowercase(),
        Host::Domain(_) => return None,
        Host::Ipv4(address) => address.to_string(),
        Host::Ipv6(address) => address.to_string(),
    };
    Some((host, port))
}

pub(crate) async fn check_connections(targets: Vec<NetworkConnectionTarget>) -> Vec<String> {
    let mut endpoints = HashMap::<_, Vec<_>>::new();
    for target in targets {
        if let Some(address) = endpoint(&target) {
            endpoints.entry(address).or_default().push(target.id);
        }
    }

    stream::iter(endpoints)
        .map(|((host, port), ids)| async move {
            // A TCP handshake checks the port without sending credentials or requesting media.
            match timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port))).await {
                Ok(Ok(_)) => ids,
                _ => Vec::new(),
            }
        })
        .buffer_unordered(CONCURRENT_CHECKS)
        .fold(Vec::new(), |mut online, ids| async move {
            online.extend(ids);
            online
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::{check_connections, endpoint, NetworkConnectionTarget};
    use tokio::net::{TcpListener, TcpSocket};

    fn target(id: &str, protocol: &str, base_url: &str) -> NetworkConnectionTarget {
        NetworkConnectionTarget {
            id: id.into(),
            protocol: protocol.into(),
            base_url: base_url.into(),
        }
    }

    #[test]
    fn resolves_connection_host_and_port() {
        for (protocol, url, host, port) in [
            ("webdav", "nas.local:5244/dav", "nas.local", 5244),
            ("http-dlna", "https://media.local/device.xml", "media.local", 443),
            ("smb", "smb://user:password@nas.local/share", "nas.local", 445),
            ("samba", "smb://[2001:db8::1]:1445/share", "2001:db8::1", 1445),
            ("ftp", "ftp://files.local/archive", "files.local", 21),
        ] {
            assert_eq!(endpoint(&target("test", protocol, url)), Some((host.into(), port)));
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
            assert!(endpoint(&target("test", protocol, url)).is_none());
        }
    }

    #[tokio::test]
    async fn returns_ids_for_ports_accepting_tcp_connections() {
        let open = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let closed = TcpSocket::new_v4().unwrap();
        closed.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let open_addr = open.local_addr().unwrap();
        let closed_addr = closed.local_addr().unwrap();
        let mut online = check_connections(vec![
            target("dav", "webdav", &format!("http://{open_addr}/dav")),
            target("smb", "smb", &format!("smb://{open_addr}/share")),
            target("closed", "webdav", &format!("http://{closed_addr}/dav")),
        ])
        .await;
        online.sort_unstable();
        assert_eq!(online, ["dav", "smb"]);
    }
}
