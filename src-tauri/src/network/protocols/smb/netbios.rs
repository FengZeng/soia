use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};

use futures_util::stream::{FuturesUnordered, StreamExt};
use if_addrs::IfAddr;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{self, Instant};

use super::SmbDevice;

const NBNS_PORT: u16 = 137;
const NB: u16 = 0x0020;
const NBSTAT: u16 = 0x0021;
const CLASS_IN: u16 = 1;
const MAX_INTERFACES: usize = 16;
const MAX_CANDIDATES_PER_INTERFACE: usize = 256;
const MAX_PACKET_SIZE: usize = 1472;

struct BroadcastInterface {
    local: Ipv4Addr,
    netmask: u32,
    broadcast: Ipv4Addr,
}

impl BroadcastInterface {
    fn contains_peer(&self, ip: Ipv4Addr) -> bool {
        let network = u32::from(self.local) & self.netmask;
        (u32::from(ip) & self.netmask) == network
            && u32::from(ip) != network
            && ip != self.local
            && ip != self.broadcast
            && !ip.is_unspecified()
            && !ip.is_multicast()
    }
}

fn broadcast_interfaces() -> io::Result<Vec<BroadcastInterface>> {
    let mut seen = HashSet::new();
    let mut interfaces = Vec::new();
    for interface in if_addrs::get_if_addrs()? {
        if !interface.is_oper_up() || interface.is_loopback() {
            continue;
        }
        let IfAddr::V4(address) = interface.addr else {
            continue;
        };
        if !(1..=30).contains(&address.prefixlen)
            || address.ip.is_unspecified()
            || address.ip.is_multicast()
        {
            continue;
        }
        let netmask = u32::MAX << (32 - address.prefixlen);
        let directed = Ipv4Addr::from(u32::from(address.ip) | !netmask);
        // Windows exposes an on-link prefix even when its adapter prefix list has no broadcast.
        // On POSIX, the broadcast field represents IFF_BROADCAST and the configured destination.
        #[cfg(windows)]
        let broadcast = directed;
        #[cfg(not(windows))]
        let Some(broadcast) = address.broadcast.filter(|_| u32::from(address.netmask) == netmask) else {
            continue;
        };
        if broadcast.is_broadcast()
            || broadcast != directed
            || !seen.insert((interface.index, interface.name, broadcast))
        {
            continue;
        }
        interfaces.push(BroadcastInterface { local: address.ip, netmask, broadcast });
        if interfaces.len() == MAX_INTERFACES {
            break;
        }
    }
    Ok(interfaces)
}

pub(super) async fn discover_devices_with_callback<F>(
    deadline: Instant,
    mut on_device: F,
) -> Result<(), String>
where
    F: FnMut(SmbDevice),
{
    if Instant::now() >= deadline {
        return Ok(());
    }
    let interfaces = broadcast_interfaces().map_err(|error| format!("List NetBIOS interfaces: {error}"))?;
    let mut scans = FuturesUnordered::new();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let interface_count = interfaces.len();
    for interface in interfaces {
        let sender = sender.clone();
        scans.push(async move {
            let local = interface.local;
            (local, discover_interface(interface, NBNS_PORT, deadline, sender).await)
        });
    }
    drop(sender);

    let mut seen = HashSet::new();
    let mut completed = 0;
    let mut first_error = None;
    let mut publish = |ip: Ipv4Addr, name: String| {
        if seen.insert(ip) {
            on_device(SmbDevice {
                instance_name: name.clone(),
                location: format!("smb://{ip}/"),
                friendly_name: Some(name),
                server: Some(ip.to_string()),
                service_type: "netbios".to_string(),
                smb_aliases: Vec::new(),
            });
        }
    };
    while !scans.is_empty() {
        tokio::select! {
            Some((local, result)) = scans.next() => match result {
                Ok(()) => completed += 1,
                Err(error) => {
                    log::debug!("SMB NetBIOS interface scan failed on {local}: {error}");
                    if first_error.is_none() {
                        first_error = Some(format!("NetBIOS on {local}: {error}"));
                    }
                }
            },
            Some((ip, name)) = receiver.recv() => publish(ip, name),
        }
    }
    while let Ok((ip, name)) = receiver.try_recv() {
        publish(ip, name);
    }
    log::info!(
        "SMB NetBIOS scan finished: interfaces={completed}/{interface_count}, discovered={}",
        seen.len()
    );
    match first_error {
        Some(error) if completed == 0 && seen.is_empty() => Err(error),
        _ => Ok(()),
    }
}

async fn discover_interface(
    interface: BroadcastInterface,
    port: u16,
    deadline: Instant,
    sender: mpsc::UnboundedSender<(Ipv4Addr, String)>,
) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Ok(());
    }
    let query_id = rand::random::<u16>();
    let start = async {
        let socket = UdpSocket::bind((interface.local, 0)).await?;
        socket.set_broadcast(true)?;
        socket.send_to(&query(query_id, NB), (interface.broadcast, port)).await?;
        Ok::<_, io::Error>(socket)
    };
    let Ok(socket) = time::timeout_at(deadline, start).await else {
        return Ok(());
    };
    let socket = socket?;
    let mut candidates: HashMap<Ipv4Addr, Option<u16>> = HashMap::new();
    // Receive entire datagrams so an oversized datagram cannot terminate a Windows scan.
    let mut buffer = vec![0; 65_536];
    while Instant::now() < deadline {
        let received = time::timeout_at(deadline, socket.recv_from(&mut buffer)).await;
        let (len, source) = match received {
            Ok(Ok(received)) => received,
            Ok(Err(error))
                if matches!(error.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused) =>
            {
                continue;
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        };
        let SocketAddr::V4(source) = source else { continue };
        let ip = *source.ip();
        if source.port() != port || !interface.contains_peer(ip) || len > MAX_PACKET_SIZE {
            continue;
        }
        let packet = &buffer[..len];
        if let Some(pending) = candidates.get_mut(&ip) {
            if let Some(name) = pending.and_then(|id| file_server_name(packet, id)) {
                *pending = None;
                let _ = sender.send((ip, name));
            }
        } else if candidates.len() < MAX_CANDIDATES_PER_INTERFACE
            && answers_for_source(packet, query_id, ip)
        {
            let mut status_id = rand::random::<u16>();
            if status_id == query_id {
                status_id = status_id.wrapping_add(1);
            }
            candidates.insert(ip, Some(status_id));
            let Ok(sent) = time::timeout_at(deadline, socket.send_to(&query(status_id, NBSTAT), source)).await else {
                break;
            };
            if let Err(error) = sent {
                log::debug!("SMB NetBIOS status query failed for {ip}: {error}");
            }
        }
    }
    Ok(())
}

fn query(transaction: u16, kind: u16) -> [u8; 50] {
    let mut packet = [0; 50];
    packet[..2].copy_from_slice(&transaction.to_be_bytes());
    packet[5] = 1;
    // The Quest-compatible wildcard is a '*' followed by fifteen NUL bytes, first-level encoded.
    packet[12] = 32;
    packet[13..45].fill(b'A');
    packet[13..15].copy_from_slice(b"CK");
    packet[46..48].copy_from_slice(&kind.to_be_bytes());
    packet[49] = CLASS_IN as u8;
    packet
}

fn answers_for_source(packet: &[u8], transaction: u16, source: Ipv4Addr) -> bool {
    let Some(addresses) = answer_data(packet, transaction, NB) else {
        return false;
    };
    addresses.len() % 6 == 0 && addresses.chunks_exact(6).any(|entry| entry[2..] == source.octets())
}

fn file_server_name(packet: &[u8], transaction: u16) -> Option<String> {
    let data = answer_data(packet, transaction, NBSTAT)?;
    let count = usize::from(*data.first()?);
    let names_end = 1 + count * 18;
    // A status record ends with 46 bytes of node statistics after its name table.
    if data.len() < names_end + 46 {
        return None;
    }
    data[1..names_end].chunks_exact(18).find_map(|entry| {
        if entry[15] != 0x20 || entry[16] & 0x80 != 0 {
            return None;
        }
        let name = String::from_utf8_lossy(&entry[..15]);
        let name = name.trim_end_matches([' ', '\0']);
        (!name.is_empty() && name != "*" && !name.bytes().any(|byte| byte.is_ascii_control()))
            .then(|| name.to_string())
    })
}

fn answer_data(packet: &[u8], transaction: u16, kind: u16) -> Option<&[u8]> {
    let flags = read_u16(packet, 2)?;
    // Require a successful, untruncated name-query response for this transaction.
    if read_u16(packet, 0)? != transaction || flags & 0xfa0f != 0x8000 {
        return None;
    }
    let questions = read_u16(packet, 4)?;
    let answers = read_u16(packet, 6)?;
    let mut offset = 12;
    if questions > 1 || answers == 0 {
        return None;
    }
    if questions == 1 {
        offset = skip_name(packet, offset)?;
        if read_u16(packet, offset)? != kind || read_u16(packet, offset + 2)? != CLASS_IN {
            return None;
        }
        offset += 4;
    }
    for _ in 0..answers {
        offset = skip_name(packet, offset)?;
        let record_type = read_u16(packet, offset)?;
        let record_class = read_u16(packet, offset + 2)?;
        let length = usize::from(read_u16(packet, offset + 8)?);
        offset += 10;
        let data = packet.get(offset..offset + length)?;
        if record_type == kind && record_class == CLASS_IN {
            return Some(data);
        }
        offset += length;
    }
    None
}

fn read_u16(packet: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(packet.get(offset..offset + 2)?.try_into().ok()?))
}

fn skip_name(packet: &[u8], mut offset: usize) -> Option<usize> {
    let start = offset;
    while offset - start < 255 {
        let length = *packet.get(offset)?;
        match length {
            0 => return Some(offset + 1),
            1..=63 => offset += 1 + usize::from(length),
            0xc0..=0xff => {
                let pointer = usize::from(read_u16(packet, offset)? & 0x3fff);
                return (pointer >= 12 && pointer < offset).then_some(offset + 2);
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const CAT: Ipv4Addr = Ipv4Addr::new(192, 168, 123, 29);

    fn response(transaction: u16, kind: u16, data: &[u8]) -> Vec<u8> {
        let mut packet = vec![0; 12];
        packet[..2].copy_from_slice(&transaction.to_be_bytes());
        packet[2] = 0x84;
        packet[7] = 1;
        packet.extend_from_slice(&query(transaction, kind)[12..50]);
        packet.extend_from_slice(&[0; 4]);
        packet.extend_from_slice(&(data.len() as u16).to_be_bytes());
        packet.extend_from_slice(data);
        packet
    }

    fn cat_status(server_suffix: u8, server_flags: u16) -> Vec<u8> {
        let mut data = vec![3];
        for (name, suffix, flags) in [
            (b"CAT            ", 0x00, 0x0400u16),
            (b"WORKGROUP      ", 0x00, 0x8400),
            (b"CAT            ", server_suffix, server_flags),
        ] {
            data.extend_from_slice(name);
            data.push(suffix);
            data.extend_from_slice(&flags.to_be_bytes());
        }
        data.extend_from_slice(&[0; 46]);
        response(0x1235, NBSTAT, &data)
    }

    #[test]
    fn builds_quest_compatible_requests_and_recognizes_cat() {
        let packet = query(0x1234, NB);
        assert_eq!(&packet[..13], &[0x12, 0x34, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 32]);
        assert_eq!(&packet[13..45], b"CKAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        assert_eq!(&packet[45..], &[0, 0, 0x20, 0, 1]);
        assert_eq!(&query(0x1235, NBSTAT)[45..], &[0, 0, 0x21, 0, 1]);

        let name_answer = response(0x1234, NB, &[0, 0, 192, 168, 123, 29]);
        assert!(answers_for_source(&name_answer, 0x1234, CAT));
        assert_eq!(file_server_name(&cat_status(0x20, 0x0400), 0x1235).as_deref(), Some("CAT"));
    }

    #[test]
    fn rejects_wrong_peer_transaction_truncated_and_non_file_server_replies() {
        let name_answer = response(0x1234, NB, &[0, 0, 192, 168, 123, 29]);
        assert!(!answers_for_source(&name_answer, 0x1234, Ipv4Addr::new(192, 168, 123, 30)));
        assert!(!answers_for_source(&name_answer, 0x1235, CAT));
        assert!(!answers_for_source(&name_answer[..name_answer.len() - 1], 0x1234, CAT));
        assert!(!answers_for_source(&query(0x1234, NB), 0x1234, CAT));
        let status = cat_status(0x20, 0x0400);
        assert_eq!(file_server_name(&status, 0x1234), None);
        assert_eq!(file_server_name(&status[..status.len() - 1], 0x1235), None);
        assert_eq!(file_server_name(&cat_status(0x20, 0x8400), 0x1235), None);
        assert_eq!(file_server_name(&cat_status(0x00, 0x0400), 0x1235), None);

        let interface = BroadcastInterface {
            local: Ipv4Addr::new(192, 168, 123, 8),
            netmask: u32::from(Ipv4Addr::new(255, 255, 255, 0)),
            broadcast: Ipv4Addr::new(192, 168, 123, 255),
        };
        assert!(interface.contains_peer(CAT));
        assert!(!interface.contains_peer(Ipv4Addr::new(192, 168, 122, 29)));
        assert!(!interface.contains_peer(interface.local));
        assert!(!interface.contains_peer(interface.broadcast));
    }

    #[tokio::test]
    async fn no_responses_finishes_at_the_scan_deadline() {
        let sink = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = sink.local_addr().unwrap().port();
        let interface = BroadcastInterface {
            local: Ipv4Addr::LOCALHOST,
            netmask: u32::from(Ipv4Addr::new(255, 0, 0, 0)),
            broadcast: Ipv4Addr::LOCALHOST,
        };
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let deadline = Instant::now() + Duration::from_millis(100);
        time::timeout(Duration::from_secs(1), discover_interface(interface, port, deadline, sender))
            .await
            .unwrap()
            .unwrap();
        assert!(Instant::now() >= deadline);
        assert!(receiver.try_recv().is_err());
        let mut buffer = [0; 50];
        assert_eq!(sink.try_recv_from(&mut buffer).unwrap().0, buffer.len());
    }
}
