use super::description::{service_type, RENDERER, SERVICES};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

pub(super) const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
pub(super) const REFRESH: Duration = Duration::from_secs(60);
const ALIVE_SECONDS: u64 = REFRESH.as_secs() * 2;

pub(super) fn listener(ip: Ipv4Addr) -> io::Result<tokio::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    #[cfg(target_os = "linux")]
    socket.set_multicast_all_v4(false)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, GROUP.port()).into())?;
    socket.join_multicast_v4(GROUP.ip(), &ip)?;
    socket.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(socket.into())
}

// Bind outbound packets to the address used in LOCATION, including on a
// machine with two LAN adapters. Never reply through the wildcard listener.
pub(super) fn sender(ip: Ipv4Addr) -> io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.bind(&SocketAddrV4::new(ip, 0).into())?;
    socket.set_multicast_if_v4(&ip)?;
    socket.set_multicast_ttl_v4(2)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

pub(super) struct Search<'a> {
    pub target: &'a str,
    pub mx: u64,
}

pub(super) fn parse_search(packet: &[u8]) -> Option<Search<'_>> {
    let mut lines = std::str::from_utf8(packet).ok()?.lines();
    if !lines.next()?.trim().eq_ignore_ascii_case("M-SEARCH * HTTP/1.1") {
        return None;
    }
    let (mut target, mut mx, mut discover) = (None, None, false);
    for line in lines.take_while(|l| !l.is_empty()) {
        let (header, value) = line.split_once(':')?;
        let value = value.trim();
        match header.trim().to_ascii_lowercase().as_str() {
            "st" => target = Some(value),
            "man" => discover = value.trim_matches('"').eq_ignore_ascii_case("ssdp:discover"),
            "mx" => mx = Some(value.parse::<u64>().ok()?.clamp(1, 5)),
            _ => {}
        }
    }
    if !discover { return None; }
    Some(Search { target: target?, mx: mx.unwrap_or(1) })
}

pub(super) struct Advertisement {
    pub target: String,
    pub response: String,
    pub alive: String,
    pub byebye: String,
}

impl Advertisement {
    pub fn matches(&self, st: &str) -> bool {
        st.eq_ignore_ascii_case("ssdp:all") || self.target.eq_ignore_ascii_case(st)
    }
}

pub(super) fn advertisements(udn: &str, location: &str) -> Vec<Advertisement> {
    let server = format!("{}/1.0 UPnP/1.0 Soia/{}", std::env::consts::OS, env!("CARGO_PKG_VERSION"));
    let info = format!("CACHE-CONTROL: max-age={ALIVE_SECONDS}\r\nLOCATION: {location}\r\nSERVER: {server}\r\n");
    ["upnp:rootdevice".into(), udn.into(), RENDERER.into()].into_iter()
        .chain(SERVICES.map(service_type))
        .map(|target| {
            let usn = if target == udn { udn.to_owned() } else { format!("{udn}::{target}") };
            let notify = format!("NOTIFY * HTTP/1.1\r\nHOST: {GROUP}\r\nNT: {target}\r\nUSN: {usn}\r\n");
            Advertisement {
                response: format!("HTTP/1.1 200 OK\r\n{info}EXT:\r\nST: {target}\r\nUSN: {usn}\r\n\r\n"),
                alive: format!("{notify}NTS: ssdp:alive\r\n{info}\r\n"),
                byebye: format!("{notify}NTS: ssdp:byebye\r\n\r\n"),
                target,
            }
        }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responds_only_to_discovery_and_caps_mx() {
        let request = b"M-SEARCH * HTTP/1.1\r\nMaN: \"ssdp:discover\"\r\nST: ssdp:all\r\nMX: 99\r\n\r\n";
        let search = parse_search(request).unwrap();
        assert_eq!((search.target, search.mx), ("ssdp:all", 5));
        assert!(parse_search(b"M-SEARCH * HTTP/1.1\r\nST: ssdp:all\r\n").is_none());
        assert!(parse_search(b"NOTIFY * HTTP/1.1\r\nMAN: ssdp:discover\r\nST: ssdp:all").is_none());
        assert!(parse_search(b"HTTP/1.1 200 OK\r\n").is_none());
    }

    #[test]
    fn search_and_both_notification_types_share_all_six_identities() {
        let ads = advertisements("uuid:test", "http://192.168.1.2:1234/description.xml");
        assert_eq!(ads.iter().filter(|a| a.matches("SSDP:ALL")).count(), 6);
        for ad in &ads {
            assert_eq!(ads.iter().filter(|a| a.matches(&ad.target)).count(), 1);
            assert!(!ad.matches("urn:schemas-upnp-org:device:MediaServer:1"));
            let usn = ad.response.lines().find(|s| s.starts_with("USN: ")).unwrap();
            assert!(ad.alive.contains(usn) && ad.byebye.contains(usn));
            assert!(ad.alive.contains("NTS: ssdp:alive\r\n"));
            assert!(ad.byebye.contains("NTS: ssdp:byebye\r\n"));
            assert!(ad.response.ends_with("\r\n\r\n"));
        }
        assert!(ads[1].response.contains("USN: uuid:test\r\n"));
        assert!(ads[2].response.contains(&format!("USN: uuid:test::{RENDERER}\r\n")));
    }
}
