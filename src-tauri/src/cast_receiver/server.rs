use super::{control, description, soap, ssdp, Device};
use axum::{body::Body, http::Method};
use crate::network::local_address::is_usable_private_ipv4;
use futures_util::stream::{FuturesUnordered, StreamExt};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::{interval_at, sleep, timeout, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Network {
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

impl Network {
    pub fn lan(ip: Ipv4Addr, prefix: u8) -> Option<Self> {
        (is_usable_private_ipv4(ip) && (1..=32).contains(&prefix)).then_some(Self { ip, prefix })
    }

    fn contains(self, source: SocketAddr) -> bool {
        let SocketAddr::V4(peer) = source else { return false; };
        let mask = u32::MAX << (32 - self.prefix);
        let addr = u32::from(*peer.ip());
        let local = u32::from(self.ip);
        (local & mask) == (addr & mask)
            && (self.prefix >= 31 || (addr & !mask != !mask && addr & !mask != 0))
    }
}

struct Publisher {
    socket: UdpSocket,
    ads: Vec<ssdp::Advertisement>,
}

impl Publisher {
    fn announce(&self, alive: bool) -> io::Result<()> {
        for ad in &self.ads {
            let message = if alive { &ad.alive } else { &ad.byebye };
            self.socket.send_to(message.as_bytes(), ssdp::GROUP)?;
        }
        Ok(())
    }
}

pub(super) struct Server {
    pub network: Network,
    publisher: Arc<Publisher>,
    description: Arc<RwLock<String>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    pub fn start(network: Network, device: &Device, handler: control::Handler) -> Result<Self, String> {
        let ip = network.ip;
        let http = std::net::TcpListener::bind((ip, 0)).map_err(|e| format!("HTTP bind: {e}"))?;
        http.set_nonblocking(true).map_err(|e| e.to_string())?;
        let http = TcpListener::from_std(http).map_err(|e| e.to_string())?;
        let addr = http.local_addr().map_err(|e| e.to_string())?;
        let udp = ssdp::listener(ip).map_err(|e| format!("SSDP bind/join: {e}"))?;
        let publisher = Arc::new(Publisher {
            socket: ssdp::sender(ip).map_err(|e| format!("SSDP interface: {e}"))?,
            ads: ssdp::advertisements(&device.udn, &format!("http://{addr}{}", description::DESCRIPTION)),
        });
        let description = Arc::new(RwLock::new(description::device_xml(&device.udn, &device.name)));
        let xml = description.clone();
        if let Err(error) = publisher.announce(true) {
            let _ = publisher.announce(false);
            return Err(format!("SSDP announce: {error}"));
        }
        let outgoing = publisher.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = serve(network, udp, http, &outgoing, &xml, &handler).await {
                log::warn!("DLNA listener stopped: {error}");
            }
        });
        Ok(Self { network, publisher, description, task })
    }

    pub fn rename(&self, device: &Device, in_use: bool) {
        // Reuse the control URL and keep in-flight SOAP requests alive.
        if !in_use { let _ = self.publisher.announce(false); }
        *self.description.write().unwrap_or_else(|p| p.into_inner()) =
            description::device_xml(&device.udn, &device.name);
        if let Err(error) = self.publisher.announce(true) {
            log::warn!("DLNA receiver name announcement failed: {error}");
        }
    }

    pub fn stopped(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // One task owns both listeners, pending MX timers and all connections.
        self.task.abort();
        let _ = self.publisher.announce(false);
    }
}

async fn serve(
    network: Network,
    udp: tokio::net::UdpSocket,
    http: TcpListener,
    publisher: &Publisher,
    xml: &RwLock<String>,
    handler: &control::Handler,
) -> io::Result<()> {
    let mut renew = interval_at(Instant::now() + ssdp::REFRESH, ssdp::REFRESH);
    renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut buffer = [0u8; 4096];
    let mut replies = FuturesUnordered::new();
    let mut connections = FuturesUnordered::new();
    loop {
        tokio::select! {
            _ = renew.tick() => publisher.announce(true)?,
            packet = udp.recv_from(&mut buffer) => {
                // Windows reports WSAEMSGSIZE on truncation. Other platforms
                // return the full buffer length for the same oversized packet.
                #[cfg(windows)]
                if matches!(&packet, Err(error) if error.raw_os_error() == Some(10040)) {
                    continue;
                }
                let (len, source) = packet?;
                if len == buffer.len() || !network.contains(source) || replies.len() >= 64 {
                    continue;
                }
                let Some(search) = ssdp::parse_search(&buffer[..len]) else { continue; };
                let matches: Vec<_> = publisher.ads.iter().filter(|ad| ad.matches(search.target)).collect();
                if matches.is_empty() { continue; }
                let delay = Duration::from_millis(rand::random_range(0..search.mx * 1000));
                replies.push(async move {
                    sleep(delay).await;
                    for ad in matches {
                        let _ = publisher.socket.send_to(ad.response.as_bytes(), source);
                    }
                });
            }
            _ = replies.next(), if !replies.is_empty() => {}
            incoming = http.accept(), if connections.len() < 32 => {
                let (stream, source) = incoming?;
                if !network.contains(source) { continue; }
                let std::net::IpAddr::V4(peer) = source.ip() else { continue; };
                connections.push(timeout(Duration::from_secs(5), serve_connection(stream, network, peer, xml, handler)));
            }
            _ = connections.next(), if !connections.is_empty() => {}
        }
    }
}

async fn serve_connection(
    stream: tokio::net::TcpStream, network: Network, peer: Ipv4Addr,
    xml: &RwLock<String>, handler: &control::Handler,
) {
    let delivery = soap::Delivery::default();
    let service = service_fn(|request: hyper::Request<hyper::body::Incoming>| async {
        let path = request.uri().path();
        if request.method() == Method::POST {
            if let Some(id) = description::SERVICES.iter().find(|id| path == format!("/{id}/control")) {
                let response = soap::respond(id, request.map(Body::new), &delivery, async |call| {
                    handler(network, peer, call).await
                }).await;
                return Ok(response);
            }
        }
        description::respond(request, &xml.read().unwrap_or_else(|p| p.into_inner()))
    });
    let result = http1::Builder::new().keep_alive(false).max_buf_size(16 * 1024)
        .serve_connection(TokioIo::new(stream), service).await;
    if result.is_ok() { delivery.sent(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_receiver_accepts_only_hosts_on_the_listening_subnet() {
        let lan = Network::lan(Ipv4Addr::new(192, 168, 0, 10), 23).unwrap();
        assert!(lan.contains("192.168.1.9:1900".parse().unwrap()));
        for source in ["192.168.2.9:1900", "192.168.1.255:1900", "192.168.0.0:1900", "[::1]:1900"] {
            assert!(!lan.contains(source.parse().unwrap()));
        }
        assert!(Network::lan(lan.ip, 33).is_none());
        assert!(Network::lan(Ipv4Addr::LOCALHOST, 8).is_none());
    }
}
