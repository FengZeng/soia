use std::collections::{hash_map::Entry, HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;
use chrono::{DateTime, Utc};
use percent_encoding::{percent_decode_str, percent_encode, utf8_percent_encode, AsciiSet, CONTROLS};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::time::{self, Instant};
use url::Url;

use crate::network::types::DiscoveredSmbAlias;
use crate::store::network_connection_store::NetworkConnectionRecord;

mod anonymous_auth;
mod netbios;

const MDNS_MULTICAST_ADDR: &str = "224.0.0.251:5353";
const MDNS_MULTICAST_IPV4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const SMB_SERVICE_NAME: &str = "_smb._tcp.local";
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_PTR: u16 = 12;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 0x0001;
const DNS_CLASS_IN_QU: u16 = 0x8001;
const DNS_CACHE_FLUSH: u16 = 0x8000;
const MDNS_CACHE_FLUSH_GRACE: Duration = Duration::from_secs(1);
const MDNS_GOODBYE_GRACE: Duration = Duration::from_secs(1);

const SMB_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'[')
    .add(b']')
    .add(b'\\')
    .add(b'^')
    .add(b'|');
const SMB_USERINFO_ENCODE_SET: &AsciiSet = &SMB_PATH_ENCODE_SET
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'=')
    .add(b'@');

#[derive(Clone)]
pub struct SmbDevice {
    pub instance_name: String,
    pub location: String,
    pub friendly_name: Option<String>,
    pub server: Option<String>,
    pub service_type: String,
    pub(crate) smb_aliases: Vec<DiscoveredSmbAlias>,
}

#[derive(Clone)]
pub struct SmbBrowseEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified_at: Option<String>,
}

pub struct SmbBrowseResult {
    pub path: String,
    pub entries: Vec<SmbBrowseEntry>,
}

#[repr(C)]
struct SoiaSmbBrowseEntry {
    name: *mut c_char,
    is_dir: c_int,
    size: u64,
    has_size: c_int,
    modified_at: i64,
    has_modified_at: c_int,
}

#[repr(C)]
struct SoiaSmbBrowseResult {
    entries: *mut SoiaSmbBrowseEntry,
    entry_count: usize,
    error: *mut c_char,
}

#[repr(C)]
struct SoiaSmbReadResult {
    data: *mut u8,
    data_len: usize,
    file_size: u64,
    has_file_size: c_int,
    error: *mut c_char,
}

#[repr(C)]
struct SoiaSmbOpenResult {
    file: *mut SoiaSmbFile,
    file_size: u64,
    has_file_size: c_int,
    max_read_size: u32,
    error: *mut c_char,
}

#[repr(C)]
struct SoiaSmbFile {
    _private: [u8; 0],
}

#[repr(C)]
struct SoiaSmbPipelineRequest {
    offset: u64,
    length: u32,
}

#[repr(C)]
struct SoiaSmbPipelineResult {
    data: *mut u8,
    data_len: usize,
    error: *mut c_char,
}

#[link(name = "soia_utils")]
unsafe extern "C" {
    fn soia_smb_browse_directory(
        server: *const c_char,
        share: *const c_char,
        path: *const c_char,
        domain: *const c_char,
        username: *const c_char,
        password: *const c_char,
        result: *mut SoiaSmbBrowseResult,
    ) -> c_int;
    fn soia_smb_browse_result_free(result: *mut SoiaSmbBrowseResult);
    fn soia_smb_read_result_free(result: *mut SoiaSmbReadResult);
    fn soia_smb_file_open(uri: *const c_char, result: *mut SoiaSmbOpenResult) -> c_int;
    fn soia_smb_open_result_free(result: *mut SoiaSmbOpenResult);
    fn soia_smb_file_read_at(
        file: *mut SoiaSmbFile,
        offset: u64,
        length: usize,
        result: *mut SoiaSmbReadResult,
    ) -> c_int;
    fn soia_smb_file_close(file: *mut SoiaSmbFile);
    fn soia_smb_file_read_pipeline(
        file: *mut SoiaSmbFile,
        requests: *const SoiaSmbPipelineRequest,
        request_count: usize,
        result: *mut SoiaSmbPipelineResult,
    ) -> c_int;
    fn soia_smb_pipeline_result_free(result: *mut SoiaSmbPipelineResult);
}

struct ParsedSmbConnection {
    server: String,
    share: Option<String>,
    root_path: String,
    domain: String,
    username: String,
    password: String,
}

struct ResolvedSmbTarget {
    share: String,
    target_path: String,
    display_path: String,
}

#[derive(Default)]
struct SmbService {
    instance_name: String,
    ptr_expires_at: Option<Instant>,
    srv_records: Vec<MdnsSrvRecord>,
}

#[derive(Clone, Debug)]
struct MdnsSrvEndpoint {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
}

impl MdnsSrvEndpoint {
    fn same_endpoint(&self, other: &Self) -> bool {
        self.port == other.port
            && self.target.trim_end_matches('.').eq_ignore_ascii_case(other.target.trim_end_matches('.'))
    }

    fn same_record(&self, other: &Self) -> bool {
        self.same_endpoint(other) && self.priority == other.priority && self.weight == other.weight
    }
}

struct MdnsSrvRecord {
    endpoint: MdnsSrvEndpoint,
    received_at: Instant,
    expires_at: Instant,
    superseded: bool,
}

impl SmbService {
    fn record_srv(&mut self, endpoint: &MdnsSrvEndpoint, record: &MdnsRecord, now: Instant) {
        // Remember superseded bindings for this scan so late repeats cannot reintroduce them.
        self.srv_records.retain(|entry| entry.superseded || entry.expires_at > now);
        let existing = self.srv_records.iter_mut().find(|entry| entry.endpoint.same_record(endpoint));
        if record.ttl == 0 {
            if let Some(entry) = existing {
                entry.expires_at = entry.expires_at.min(now + MDNS_GOODBYE_GRACE);
            }
            return;
        }

        let expires_at = now + Duration::from_secs(u64::from(record.ttl));
        if let Some(entry) = existing {
            // A late non-flush answer cannot rescue an SRV superseded by a different binding.
            if !entry.superseded || record.cache_flush {
                entry.received_at = now;
                entry.expires_at = expires_at;
                entry.superseded = false;
            }
        } else {
            self.srv_records.push(MdnsSrvRecord {
                endpoint: endpoint.clone(),
                received_at: now,
                expires_at,
                superseded: false,
            });
        }
    }

    fn flush_older_srv(&mut self, now: Instant) {
        for entry in &mut self.srv_records {
            if now.saturating_duration_since(entry.received_at) > MDNS_CACHE_FLUSH_GRACE {
                entry.superseded = true;
            }
        }
    }

    fn resolved_srv(&self, now: Instant) -> Option<&MdnsSrvEndpoint> {
        if self.ptr_expires_at.is_none_or(|time| time <= now) {
            return None;
        }
        let mut candidates = self.srv_records.iter().filter(|entry| entry.expires_at > now && !entry.superseded);
        let endpoint = &candidates.next()?.endpoint;
        candidates.all(|entry| entry.endpoint.same_endpoint(endpoint)).then_some(endpoint)
    }
}

#[derive(Debug)]
enum MdnsRecordData {
    Ptr(String),
    Srv(MdnsSrvEndpoint),
    A(Ipv4Addr),
    Aaaa,
    Other,
}

#[derive(Debug)]
struct MdnsRecord {
    name: String,
    data: MdnsRecordData,
    cache_flush: bool,
    ttl: u32,
}

struct MdnsIpv4Record {
    address: Ipv4Addr,
    received_at: Instant,
    expires_at: Instant,
    flush_at: Option<Instant>,
    confirmed_at: Option<Instant>,
    standalone_flush_at: Option<Instant>,
}

#[derive(Default)]
struct MdnsIpv4Cache {
    hosts: HashMap<String, Vec<MdnsIpv4Record>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MdnsDiscoveryPhase {
    Live,
    Final,
}

impl MdnsIpv4Cache {
    fn record_response(&mut self, records: &[MdnsRecord], received_at: Instant) {
        let smb_targets: HashSet<_> = records
            .iter()
            .filter_map(|record| {
                let MdnsRecordData::Srv(endpoint) = &record.data else { return None };
                (record.ttl != 0 && is_smb_srv(&normalize_dns_name(&record.name), endpoint))
                    .then(|| normalize_dns_name(&endpoint.target))
            })
            .collect();
        let mut flush_hosts = HashSet::new();
        for record in records {
            let MdnsRecordData::A(address) = record.data else {
                continue;
            };
            let hostname = normalize_dns_name(&record.name);
            if record.ttl == 0 {
                if let Some(entry) = self.hosts.get_mut(&hostname).and_then(|addresses| {
                    addresses.iter_mut().find(|entry| entry.address == address)
                }) {
                    entry.expires_at = entry.expires_at.min(received_at + MDNS_GOODBYE_GRACE);
                }
                continue;
            }
            let expires_at = received_at + Duration::from_secs(u64::from(record.ttl));
            let confirmed = smb_targets.contains(&hostname);
            let confirmed_at = confirmed.then_some(received_at);
            let standalone_flush_at = (record.cache_flush && !confirmed).then_some(received_at);
            if record.cache_flush {
                flush_hosts.insert(hostname.clone());
            }
            let addresses = self.hosts.entry(hostname).or_default();
            addresses.retain(|entry| {
                entry.expires_at > received_at && entry.flush_at.is_none_or(|time| time > received_at)
            });
            if let Some(entry) = addresses
                .iter_mut()
                .find(|entry| entry.address == address && entry.flush_at.is_none())
            {
                entry.received_at = received_at;
                entry.expires_at = expires_at;
                entry.confirmed_at = confirmed_at.or(entry.confirmed_at);
                entry.standalone_flush_at = standalone_flush_at.or(entry.standalone_flush_at);
            } else {
                addresses.retain(|entry| entry.address != address);
                addresses.push(MdnsIpv4Record {
                    address,
                    received_at,
                    expires_at,
                    flush_at: None,
                    confirmed_at,
                    standalone_flush_at,
                });
            }
        }

        // Refresh the whole response first so ordering within one RRset cannot flush a member.
        // Keep records from the last second so an RRset sent as a short packet burst also survives.
        for hostname in flush_hosts {
            if let Some(addresses) = self.hosts.get_mut(&hostname) {
                for entry in addresses {
                    if received_at.saturating_duration_since(entry.received_at) > MDNS_CACHE_FLUSH_GRACE {
                        entry.flush_at.get_or_insert(received_at + MDNS_CACHE_FLUSH_GRACE);
                    }
                }
            }
        }
    }

    fn resolved_address(&self, hostname: &str, phase: MdnsDiscoveryPhase, now: Instant) -> Option<Ipv4Addr> {
        let available = self.hosts
            .get(&normalize_dns_name(hostname))?
            .iter()
            .filter(|entry| entry.expires_at > now && entry.flush_at.is_none());
        // A newer standalone cache-flush answer for a different address invalidates
        // older confirmation while both addresses remain in the cache-flush grace period.
        let standalone_flushes = available.clone()
            .filter_map(|entry| entry.standalone_flush_at.map(|time| (entry.address, time)));
        let latest_flush = standalone_flushes.clone().max_by_key(|&(_, time)| time);
        let previous_flush = latest_flush.and_then(|(latest, _)| {
            standalone_flushes.filter_map(|(address, time)| (address != latest).then_some(time)).max()
        });
        let mut confirmed = available.clone().filter(|entry| {
            let Some(confirmed_at) = entry.confirmed_at else { return false };
            let competing_flush = latest_flush.and_then(|(address, time)| {
                if address == entry.address { previous_flush } else { Some(time) }
            });
            competing_flush.is_none_or(|time| time <= confirmed_at)
        });
        if let Some(entry) = confirmed.next() {
            return confirmed.next().is_none().then_some(entry.address);
        }
        if phase == MdnsDiscoveryPhase::Live {
            return None;
        }
        let mut addresses = available;
        let address = addresses.next()?.address;
        addresses.next().is_none().then_some(address)
    }
}

type MdnsQuestions = Vec<(String, u16)>;

#[derive(Default)]
struct MdnsDiscoveryCache {
    services: HashMap<String, SmbService>,
    host_addresses: MdnsIpv4Cache,
    queried_services: HashSet<String>,
    queried_hosts: HashSet<String>,
}

impl MdnsDiscoveryCache {
    fn record_response(&mut self, records: &[MdnsRecord], now: Instant) -> (MdnsQuestions, MdnsQuestions) {
        self.host_addresses.record_response(records, now);
        let mut service_queries = Vec::new();
        let mut host_queries = Vec::new();
        let mut flushed_services = HashSet::new();

        for record in records {
            match &record.data {
                MdnsRecordData::Ptr(instance) => {
                    let key = normalize_dns_name(instance);
                    if !record.name.eq_ignore_ascii_case(SMB_SERVICE_NAME) || !is_smb_instance(&key) {
                        continue;
                    }
                    if record.ttl == 0 {
                        if let Some(service) = self.services.get_mut(&key) {
                            service.ptr_expires_at = service.ptr_expires_at.map(|time| time.min(now + MDNS_GOODBYE_GRACE));
                        }
                        continue;
                    }
                    let service = self.services.entry(key.clone()).or_insert_with(|| SmbService {
                        instance_name: instance.clone(),
                        ..Default::default()
                    });
                    service.ptr_expires_at = Some(now + Duration::from_secs(u64::from(record.ttl)));
                    if self.queried_services.insert(key) {
                        service_queries.push((instance.clone(), DNS_TYPE_SRV));
                    }
                }
                MdnsRecordData::Srv(endpoint) => {
                    let key = normalize_dns_name(&record.name);
                    if !is_smb_srv(&key, endpoint) {
                        continue;
                    }
                    if record.ttl == 0 {
                        if let Some(service) = self.services.get_mut(&key) {
                            service.record_srv(endpoint, record, now);
                        }
                        continue;
                    }
                    let service = self.services.entry(key.clone()).or_insert_with(|| SmbService {
                        instance_name: record.name.clone(),
                        ..Default::default()
                    });
                    service.record_srv(endpoint, record, now);
                    if record.cache_flush {
                        flushed_services.insert(key);
                    }
                    if self.queried_hosts.insert(normalize_dns_name(&endpoint.target)) {
                        host_queries.push((endpoint.target.clone(), DNS_TYPE_A));
                        host_queries.push((endpoint.target.clone(), DNS_TYPE_AAAA));
                    }
                }
                MdnsRecordData::A(_) | MdnsRecordData::Aaaa | MdnsRecordData::Other => {}
            }
        }

        // All members of a cache-flush RRset in this response are refreshed before aging older ones.
        for key in flushed_services {
            if let Some(service) = self.services.get_mut(&key) {
                service.flush_older_srv(now);
            }
        }
        (service_queries, host_queries)
    }
}

pub async fn discover_devices_with_callback<F>(
    deadline: Instant,
    on_device: F,
) -> Result<Vec<SmbDevice>, String>
where
    F: FnMut(SmbDevice),
{
    let live_discoveries = Mutex::new((HashMap::new(), on_device));
    let report = |device: SmbDevice| {
        let mut state = live_discoveries.lock().expect("SMB discovery state poisoned");
        let (devices, on_device) = &mut *state;
        if let Some(merged) = merge_discovered_device(devices, device) {
            on_device(merged.clone());
        }
    };
    let mut netbios_devices = Vec::new();
    let (mdns, netbios) = tokio::join!(
        discover_mdns_devices_with_callback(deadline, report),
        netbios::discover_devices_with_callback(deadline, |device| {
            report(device.clone());
            netbios_devices.push(device);
        }),
    );

    let mut devices = HashMap::new();
    for device in netbios_devices {
        merge_discovered_device(&mut devices, device);
    }
    if let Ok(mdns_devices) = &mdns {
        for device in mdns_devices {
            merge_discovered_device(&mut devices, device.clone());
        }
    }

    if let Err(error) = &mdns {
        log::warn!("SMB mDNS discovery failed: {error}");
    }
    if let Err(error) = &netbios {
        log::warn!("SMB NetBIOS discovery failed: {error}");
    }
    if let (Err(mdns), Err(netbios)) = (mdns, netbios) {
        if devices.is_empty() {
            return Err(format!("mDNS: {mdns}; NetBIOS: {netbios}"));
        }
    }

    let mut devices = devices.into_values().collect::<Vec<_>>();
    devices.sort_by(|a, b| {
        a.friendly_name
            .as_deref()
            .unwrap_or(&a.instance_name)
            .cmp(b.friendly_name.as_deref().unwrap_or(&b.instance_name))
            .then_with(|| a.location.cmp(&b.location))
    });
    Ok(devices)
}

fn merge_discovered_device(
    devices: &mut HashMap<(String, u16), SmbDevice>,
    mut device: SmbDevice,
) -> Option<&SmbDevice> {
    let url = Url::parse(&device.location).ok()?;
    if url.scheme() != "smb" || !url.username().is_empty() || url.password().is_some()
        || !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let endpoint = (normalize_dns_name(host), url.port().unwrap_or(445));
    match devices.entry(endpoint) {
        Entry::Vacant(entry) => Some(entry.insert(device)),
        Entry::Occupied(entry) => {
            let existing = entry.into_mut();
            let existing_rank = (existing.service_type != SMB_SERVICE_NAME, &existing.instance_name);
            let device_rank = (device.service_type != SMB_SERVICE_NAME, &device.instance_name);
            let replace_display = device_rank < existing_rank;
            let previous_alias_count = existing.smb_aliases.len();
            existing.smb_aliases.append(&mut device.smb_aliases);
            existing.smb_aliases.sort_unstable();
            existing.smb_aliases.dedup();
            let aliases_changed = existing.smb_aliases.len() != previous_alias_count;
            if replace_display {
                device.smb_aliases = std::mem::take(&mut existing.smb_aliases);
                *existing = device;
            }
            (replace_display || aliases_changed).then_some(existing)
        }
    }
}

async fn discover_mdns_devices_with_callback<F>(
    deadline: Instant,
    mut on_device: F,
) -> Result<Vec<SmbDevice>, String>
where
    F: FnMut(SmbDevice),
{
    log::info!(
        "SMB mDNS scan started: service={}, budget={}ms",
        SMB_SERVICE_NAME,
        deadline.saturating_duration_since(Instant::now()).as_millis()
    );

    let Ok(socket) = time::timeout_at(deadline, create_mdns_socket()).await else {
        return Ok(Vec::new());
    };
    let (socket, receives_multicast) = socket?;
    let target: SocketAddr = MDNS_MULTICAST_ADDR
        .parse()
        .map_err(|e| format!("Invalid mDNS multicast address: {}", e))?;

    let Ok(query) = time::timeout_at(
        deadline,
        send_query(
            &socket,
            target,
            &[(SMB_SERVICE_NAME, DNS_TYPE_PTR)],
            !receives_multicast,
        ),
    )
    .await else {
        return Ok(Vec::new());
    };
    query?;
    log::info!(
        "SMB mDNS PTR query sent to {} (multicast_listener={})",
        MDNS_MULTICAST_ADDR,
        receives_multicast
    );

    let mut buffer = [0u8; 9000];
    let mut cache = MdnsDiscoveryCache::default();
    let mut emitted_instances = HashSet::new();
    let mut packets = 0usize;
    let mut scan_error = None;

    while Instant::now() < deadline {
        let (len, _) = match time::timeout_at(deadline, socket.recv_from(&mut buffer)).await {
            Ok(Ok(received)) => received,
            Ok(Err(error)) => {
                scan_error = Some(format!("Failed to receive SMB mDNS response: {error}"));
                break;
            }
            Err(_) => break,
        };
        let received_at = Instant::now();
        packets += 1;

        let records = match parse_mdns_records(&buffer[..len]) {
            Ok(records) => records,
            Err(error) => {
                log::debug!("Malformed SMB mDNS response ignored: {}", error);
                continue;
            }
        };
        let (service_queries, host_queries) = cache.record_response(&records, received_at);

        if !service_queries.is_empty() {
            let queries = service_queries
                .iter()
                .map(|(name, record_type)| (name.as_str(), *record_type))
                .collect::<Vec<_>>();
            let Ok(query) = time::timeout_at(
                deadline,
                send_query(&socket, target, &queries, !receives_multicast),
            )
            .await else {
                break;
            };
            if let Err(error) = query {
                scan_error = Some(error);
                break;
            }
        }
        if !host_queries.is_empty() {
            let queries = host_queries
                .iter()
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, record_type)| (name.as_str(), *record_type))
                .collect::<Vec<_>>();
            if !queries.is_empty() {
                let Ok(query) = time::timeout_at(
                    deadline,
                    send_query(&socket, target, &queries, !receives_multicast),
                )
                .await else {
                    break;
                };
                if let Err(error) = query {
                    scan_error = Some(error);
                    break;
                }
            }
        }

        let report_time = Instant::now();
        for (instance, service) in &cache.services {
            if emitted_instances.contains(instance) {
                continue;
            }
            if let Some(device) = service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, report_time) {
                emitted_instances.insert(instance.clone());
                on_device(device);
            }
        }
    }

    let devices = finish_mdns_discovery(&cache, &emitted_instances, Instant::now(), on_device);
    log::info!(
        "SMB mDNS scan finished: discovered={}, packets={}",
        devices.len(),
        packets
    );
    if let Some(error) = scan_error {
        if devices.is_empty() {
            return Err(error);
        }
        log::warn!("SMB mDNS discovery finished with partial results: {error}");
    }
    Ok(devices)
}

fn finish_mdns_discovery(
    cache: &MdnsDiscoveryCache,
    emitted_instances: &HashSet<String>,
    now: Instant,
    mut on_device: impl FnMut(SmbDevice),
) -> Vec<SmbDevice> {
    let mut devices = Vec::new();
    for (instance, service) in &cache.services {
        if let Some(device) = service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Final, now) {
            if !emitted_instances.contains(instance) {
                on_device(device.clone());
            }
            devices.push(device);
        }
    }
    devices
}

pub async fn list_directory(
    connection: &NetworkConnectionRecord,
    path: &str,
) -> Result<SmbBrowseResult, String> {
    let connection = parse_smb_connection(connection)?;
    let normalized_path = normalize_path(path);
    let target = resolve_smb_target(&connection, &normalized_path)?;

    tauri::async_runtime::spawn_blocking(move || browse_directory_blocking(connection, target))
        .await
        .map_err(|e| format!("SMB browse task failed: {}", e))?
}

pub fn build_playback_url(
    connection: &NetworkConnectionRecord,
    file_path: &str,
) -> Result<String, String> {
    let connection = parse_smb_connection(connection)?;
    let normalized_path = normalize_path(file_path);
    let target = resolve_smb_target(&connection, &normalized_path)?;
    if target.share.is_empty() {
        return Err("SMB share is required for playback".into());
    }
    let path = encode_smb_path(&target.target_path);
    let share = encode_smb_segment(&target.share);
    let suffix = if path.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", path)
    };
    Ok(format!(
        "smb://{}/{}{}",
        connection.server, share, suffix
    ))
}

pub(crate) fn playback_open_url(
    connection: &NetworkConnectionRecord,
    playback_url: &str,
) -> Result<String, String> {
    let connection = parse_smb_connection(connection)?;
    if connection.username.is_empty() && connection.password.is_empty() {
        return Ok(playback_url.to_string());
    }
    let rest = playback_url
        .strip_prefix("smb://")
        .ok_or_else(|| "SMB playback URL must start with smb://".to_string())?;
    let (authority, suffix) = rest
        .split_once('/')
        .map(|(authority, suffix)| (authority, format!("/{suffix}")))
        .unwrap_or((rest, "/".to_string()));
    let authority = authority.rsplit_once('@').map(|(_, value)| value).unwrap_or(authority);
    let domain = if connection.domain.is_empty() {
        String::new()
    } else {
        format!("{};", encode_smb_userinfo(&connection.domain))
    };
    let username = if connection.username.is_empty() {
        percent_encode(&default_smb_username(), SMB_USERINFO_ENCODE_SET).to_string()
    } else {
        encode_smb_userinfo(&connection.username)
    };
    Ok(format!(
        "smb://{}{}:{}@{}{}",
        domain,
        username,
        encode_smb_userinfo(&connection.password),
        authority,
        suffix
    ))
}

pub(crate) fn default_smb_username() -> Vec<u8> {
    // Match libsmb2 initialization. The bundled Windows and Android API 21 builds
    // use a getlogin_r compatibility stub, which causes libsmb2 to use Guest.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    {
        unsafe extern "C" {
            fn getlogin_r(buffer: *mut c_char, size: usize) -> c_int;
        }

        let mut buffer = [0; 1024];
        if unsafe { getlogin_r(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            if let Ok(username) = CStr::from_bytes_until_nul(&buffer) {
                return username.to_bytes().to_vec();
            }
        }
    }
    b"Guest".to_vec()
}

pub(crate) fn direct_url_userinfo(source: &str) -> Option<&str> {
    let (scheme, rest) = source.trim().split_once(':')?;
    if !scheme.eq_ignore_ascii_case("smb") {
        return None;
    }
    rest.strip_prefix("//")
        .and_then(|authority_and_path| authority_and_path.split(['/', '?', '#']).next())
        .and_then(|authority| authority.rsplit_once('@'))
        .map(|(userinfo, _)| userinfo)
}

pub(crate) fn direct_open_url(source: &str, url: &Url) -> String {
    let Some(raw_userinfo) = direct_url_userinfo(source) else {
        return url.to_string();
    };
    let (raw_username, has_password) = match raw_userinfo.split_once(':') {
        Some((username, _)) => (username, true),
        None => (raw_userinfo, false),
    };
    // Restore only the raw workgroup separator and explicit password delimiter.
    // All other userinfo is encoded before reaching the native SMB parser.
    let (domain, mut username) = if let Some((domain, username)) = raw_username.split_once(';') {
        (normalize_smb_userinfo(domain), normalize_smb_userinfo(username))
    } else {
        (String::new(), normalize_smb_userinfo(url.username()))
    };
    let password = normalize_smb_userinfo(url.password().unwrap_or_default());
    let suffix = &url[url::Position::BeforeHost..];
    if username.is_empty() && password.is_empty() {
        return format!("smb://{suffix}");
    }
    if username.is_empty() {
        username = percent_encode(&default_smb_username(), SMB_USERINFO_ENCODE_SET).to_string();
    }
    let mut userinfo = String::new();
    if !domain.is_empty() {
        userinfo.push_str(&domain);
        userinfo.push(';');
    }
    userinfo.push_str(&username);
    if has_password {
        userinfo.push(':');
        userinfo.push_str(&password);
    }
    format!("smb://{userinfo}@{suffix}")
}

fn normalize_smb_userinfo(value: &str) -> String {
    let value = value.replace(['\t', '\r', '\n'], "");
    let decoded = percent_decode_str(&value).collect::<Vec<_>>();
    percent_encode(&decoded, SMB_USERINFO_ENCODE_SET).to_string()
}

pub struct SmbReadRangeResult {
    pub data: Vec<u8>,
}

pub struct SmbPlaybackFile {
    file: *mut SoiaSmbFile,
    file_size: Option<u64>,
    max_read_size: Option<u32>,
}

unsafe impl Send for SmbPlaybackFile {}

impl SmbPlaybackFile {
    pub fn file_size(&self) -> Option<u64> {
        self.file_size
    }

    pub fn max_read_size(&self) -> Option<u32> {
        self.max_read_size
    }

    pub fn read_range(&mut self, offset: u64, length: usize) -> Result<SmbReadRangeResult, String> {
        if self.file.is_null() {
            return Err("SMB file is closed".to_string());
        }
        let mut result = SoiaSmbReadResult {
            data: std::ptr::null_mut(),
            data_len: 0,
            file_size: 0,
            has_file_size: 0,
            error: std::ptr::null_mut(),
        };
        let status = unsafe {
            soia_smb_file_read_at(self.file, offset, length, &mut result)
        };
        read_result_from_ffi(status, result)
    }

    pub fn read_pipeline(
        &mut self,
        requests: &[(u64, u32)],
    ) -> Result<SmbReadRangeResult, String> {
        if self.file.is_null() {
            return Err("SMB file is closed".to_string());
        }
        if requests.is_empty() {
            return Ok(SmbReadRangeResult { data: Vec::new() });
        }
        let ffi_requests: Vec<SoiaSmbPipelineRequest> = requests
            .iter()
            .map(|&(offset, length)| SoiaSmbPipelineRequest { offset, length })
            .collect();
        let mut result = SoiaSmbPipelineResult {
            data: std::ptr::null_mut(),
            data_len: 0,
            error: std::ptr::null_mut(),
        };
        let status = unsafe {
            soia_smb_file_read_pipeline(
                self.file,
                ffi_requests.as_ptr(),
                ffi_requests.len(),
                &mut result,
            )
        };
        if status != 0 {
            let error = c_string_lossy(result.error)
                .unwrap_or_else(|| "SMB pipeline read failed".to_string());
            unsafe {
                soia_smb_pipeline_result_free(&mut result);
            }
            return Err(error);
        }
        let data = if result.data.is_null() || result.data_len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(result.data, result.data_len).to_vec() }
        };
        unsafe {
            soia_smb_pipeline_result_free(&mut result);
        }
        Ok(SmbReadRangeResult { data })
    }
}

impl Drop for SmbPlaybackFile {
    fn drop(&mut self) {
        if !self.file.is_null() {
            unsafe {
                soia_smb_file_close(self.file);
            }
            self.file = std::ptr::null_mut();
        }
    }
}

pub async fn open_playback_url(playback_url: String) -> Result<SmbPlaybackFile, String> {
    tauri::async_runtime::spawn_blocking(move || open_playback_url_blocking(&playback_url))
        .await
        .map_err(|e| format!("SMB open task failed: {}", e))?
}

fn open_playback_url_blocking(playback_url: &str) -> Result<SmbPlaybackFile, String> {
    if Url::parse(playback_url).is_ok_and(|url| {
        url.scheme() == "smb" && url.username().is_empty() && url.password().is_none()
    }) {
        anonymous_auth::ensure_supported()?;
    }
    let uri = cstring("SMB URI", playback_url)?;
    let mut result = SoiaSmbOpenResult {
        file: std::ptr::null_mut(),
        file_size: 0,
        has_file_size: 0,
        max_read_size: 0,
        error: std::ptr::null_mut(),
    };
    let status = unsafe { soia_smb_file_open(uri.as_ptr(), &mut result) };
    if status != 0 || result.file.is_null() {
        let error = c_string_lossy(result.error).unwrap_or_else(|| "SMB open failed".to_string());
        unsafe {
            soia_smb_open_result_free(&mut result);
        }
        return Err(error);
    }
    let file = result.file;
    let file_size = (result.has_file_size != 0).then_some(result.file_size);
    let max_read_size = (result.max_read_size > 0).then_some(result.max_read_size);
    unsafe {
        soia_smb_open_result_free(&mut result);
    }
    Ok(SmbPlaybackFile {
        file,
        file_size,
        max_read_size,
    })
}

fn read_result_from_ffi(
    status: c_int,
    mut result: SoiaSmbReadResult,
) -> Result<SmbReadRangeResult, String> {
    if status != 0 {
        let error = c_string_lossy(result.error).unwrap_or_else(|| "SMB read failed".to_string());
        unsafe {
            soia_smb_read_result_free(&mut result);
        }
        return Err(error);
    }

    let data = if result.data.is_null() || result.data_len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(result.data, result.data_len).to_vec() }
    };
    unsafe {
        soia_smb_read_result_free(&mut result);
    }
    Ok(SmbReadRangeResult { data })
}

fn browse_directory_blocking(
    connection: ParsedSmbConnection,
    target: ResolvedSmbTarget,
) -> Result<SmbBrowseResult, String> {
    let server = cstring("SMB server", &connection.server)?;
    let share = cstring("SMB share", &target.share)?;
    let path = cstring("SMB path", &target.target_path)?;
    let domain = cstring("SMB domain", &connection.domain)?;
    let username = cstring("SMB username", &connection.username)?;
    let password = browse_password(&connection.username, &connection.password)?;
    if password.is_none() {
        anonymous_auth::ensure_supported()?;
    }

    let mut result = SoiaSmbBrowseResult {
        entries: std::ptr::null_mut(),
        entry_count: 0,
        error: std::ptr::null_mut(),
    };

    let status = unsafe {
        soia_smb_browse_directory(
            server.as_ptr(),
            share.as_ptr(),
            path.as_ptr(),
            domain.as_ptr(),
            username.as_ptr(),
            password.as_ref().map_or(std::ptr::null(), |value| value.as_ptr()),
            &mut result,
        )
    };

    if status != 0 {
        let error = c_string_lossy(result.error)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "SMB browse failed".to_string());
        unsafe {
            soia_smb_browse_result_free(&mut result);
        }
        return Err(error);
    }

    let entries = if result.entry_count == 0 {
        Vec::new()
    } else {
        unsafe {
            std::slice::from_raw_parts(result.entries, result.entry_count)
                .iter()
                .filter_map(|entry| smb_entry_from_ffi(&target.display_path, entry))
                .collect::<Vec<_>>()
        }
    };
    unsafe {
        soia_smb_browse_result_free(&mut result);
    }

    let mut entries = entries;
    entries.sort_by(|left, right| match (left.is_dir, right.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => left.name.to_lowercase().cmp(&right.name.to_lowercase()),
    });

    Ok(SmbBrowseResult {
        path: target.display_path,
        entries,
    })
}

fn browse_password(username: &str, password: &str) -> Result<Option<CString>, String> {
    // libsmb2 uses a null password for anonymous NTLM and an empty string for a named login.
    if username.is_empty() && password.is_empty() {
        return Ok(None);
    }
    cstring("SMB password", password).map(Some)
}

fn parse_smb_connection(
    connection: &NetworkConnectionRecord,
) -> Result<ParsedSmbConnection, String> {
    let url = Url::parse(connection.base_url.trim())
        .map_err(|e| format!("Invalid SMB URL: {}", e))?;
    if url.scheme() != "smb" {
        return Err("SMB URL must start with smb://".into());
    }

    let mut server = url
        .host_str()
        .ok_or_else(|| "SMB URL host is required".to_string())?
        .to_string();
    if let Some(port) = url.port() {
        server = format!("{}:{}", server, port);
    }

    let segments = url
        .path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(|segment| percent_decode_str(segment).decode_utf8_lossy().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let share = segments
        .first()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let root_path = if share.is_some() && segments.len() > 1 {
        normalize_path(&format!("/{}", segments[1..].join("/")))
    } else {
        "/".to_string()
    };

    let mut username = connection.username.trim().to_string();
    let mut password = connection.password.clone();
    if connection.smb_use_explicit_credentials != Some(true) {
        if username.is_empty() && !url.username().is_empty() {
            username = percent_decode_str(url.username()).decode_utf8_lossy().to_string();
        }
        if password.is_empty() {
            if let Some(url_password) = url.password() {
                password = percent_decode_str(url_password).decode_utf8_lossy().to_string();
            }
        }
    }
    let mut domain = String::new();
    if let Some((domain_part, user_part)) = username.split_once(';') {
        domain = domain_part.trim().to_string();
        username = user_part.trim().to_string();
    }

    Ok(ParsedSmbConnection {
        server,
        share,
        root_path,
        domain,
        username,
        password,
    })
}

fn resolve_smb_target(
    connection: &ParsedSmbConnection,
    path: &str,
) -> Result<ResolvedSmbTarget, String> {
    let normalized_path = normalize_path(path);
    if let Some(share) = &connection.share {
        let target_path = join_paths(&connection.root_path, &normalized_path);
        let display_path = normalize_path_without_root(&connection.root_path, &target_path);
        return Ok(ResolvedSmbTarget {
            share: share.clone(),
            target_path,
            display_path,
        });
    }

    if normalized_path == "/" {
        return Ok(ResolvedSmbTarget {
            share: String::new(),
            target_path: "/".to_string(),
            display_path: "/".to_string(),
        });
    }

    let mut segments = normalized_path
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty());
    let share = segments
        .next()
        .map(|segment| segment.to_string())
        .ok_or_else(|| "SMB share is required".to_string())?;
    let remaining = segments.collect::<Vec<_>>();
    let target_path = if remaining.is_empty() {
        "/".to_string()
    } else {
        normalize_path(&format!("/{}", remaining.join("/")))
    };

    Ok(ResolvedSmbTarget {
        share,
        target_path,
        display_path: normalized_path,
    })
}

fn smb_entry_from_ffi(current_path: &str, entry: &SoiaSmbBrowseEntry) -> Option<SmbBrowseEntry> {
    let name = c_string_lossy(entry.name)?.trim().to_string();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let path = child_path(current_path, &name);
    Some(SmbBrowseEntry {
        name,
        path,
        is_dir: entry.is_dir != 0,
        size: if entry.has_size != 0 {
            Some(entry.size)
        } else {
            None
        },
        modified_at: if entry.has_modified_at != 0 {
            DateTime::<Utc>::from_timestamp(entry.modified_at, 0).map(|time| time.to_rfc3339())
        } else {
            None
        },
    })
}

fn normalize_path(path: &str) -> String {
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

fn join_paths(root: &str, path: &str) -> String {
    let root = normalize_path(root);
    let path = normalize_path(path);
    if root == "/" {
        return path;
    }
    if path == "/" {
        return root;
    }
    format!("{}/{}", root.trim_end_matches('/'), path.trim_start_matches('/'))
}

fn child_path(parent: &str, name: &str) -> String {
    let parent = normalize_path(parent);
    if parent == "/" {
        format!("/{}", name)
    } else {
        format!("{}/{}", parent, name)
    }
}

fn normalize_path_without_root(root: &str, path: &str) -> String {
    let root = normalize_path(root);
    let path = normalize_path(path);
    if root == "/" {
        return path;
    }
    if path == root {
        return "/".to_string();
    }
    path.strip_prefix(root.trim_end_matches('/'))
        .map(normalize_path)
        .unwrap_or(path)
}

fn encode_smb_segment(value: &str) -> String {
    utf8_percent_encode(value, SMB_PATH_ENCODE_SET).to_string()
}

fn encode_smb_path(path: &str) -> String {
    normalize_path(path)
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(encode_smb_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_smb_userinfo(value: &str) -> String {
    utf8_percent_encode(value, SMB_USERINFO_ENCODE_SET).to_string()
}

fn cstring(label: &str, value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| format!("{} contains an embedded NUL byte", label))
}

fn c_string_lossy(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
}

async fn send_query(
    socket: &UdpSocket,
    target: SocketAddr,
    questions: &[(&str, u16)],
    request_unicast_response: bool,
) -> Result<(), String> {
    if questions.is_empty() {
        return Ok(());
    }
    let mut packet = Vec::with_capacity(512);
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&(questions.len() as u16).to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    for (name, record_type) in questions {
        encode_dns_name(name, &mut packet)?;
        packet.extend_from_slice(&record_type.to_be_bytes());
        let record_class = if request_unicast_response {
            DNS_CLASS_IN_QU
        } else {
            DNS_CLASS_IN
        };
        packet.extend_from_slice(&record_class.to_be_bytes());
    }
    socket
        .send_to(&packet, target)
        .await
        .map_err(|e| format!("Failed to send mDNS query: {}", e))?;
    Ok(())
}

async fn create_mdns_socket() -> Result<(UdpSocket, bool), String> {
    match create_multicast_mdns_socket() {
        Ok(socket) => return Ok((socket, true)),
        Err(error) => {
            log::debug!(
                "Failed to bind SMB mDNS multicast listener, falling back to unicast replies: {}",
                error
            );
        }
    }

    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| format!("Failed to bind fallback mDNS UDP socket: {}", e))?;
    Ok((socket, false))
}

fn create_multicast_mdns_socket() -> Result<UdpSocket, String> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| format!("Failed to create mDNS socket: {}", e))?;
    socket
        .set_reuse_address(true)
        .map_err(|e| format!("Failed to set mDNS SO_REUSEADDR: {}", e))?;
    #[cfg(unix)]
    socket
        .set_reuse_port(true)
        .map_err(|e| format!("Failed to set mDNS SO_REUSEPORT: {}", e))?;
    socket
        .bind(&SocketAddr::from(([0, 0, 0, 0], 5353)).into())
        .map_err(|e| format!("Failed to bind mDNS multicast port 5353: {}", e))?;
    socket
        .join_multicast_v4(&MDNS_MULTICAST_IPV4, &Ipv4Addr::UNSPECIFIED)
        .map_err(|e| format!("Failed to join mDNS multicast group: {}", e))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set mDNS socket nonblocking: {}", e))?;

    let std_socket: std::net::UdpSocket = socket.into();
    std_socket
        .set_multicast_loop_v4(true)
        .map_err(|e| format!("Failed to enable mDNS multicast loop: {}", e))?;
    std_socket
        .set_multicast_ttl_v4(255)
        .map_err(|e| format!("Failed to set mDNS multicast TTL: {}", e))?;
    UdpSocket::from_std(std_socket).map_err(|e| format!("Failed to wrap mDNS socket: {}", e))
}

fn parse_mdns_records(packet: &[u8]) -> Result<Vec<MdnsRecord>, String> {
    if packet.len() < 12 || packet[2] & 0x80 == 0 {
        return Ok(Vec::new());
    }
    let qdcount = read_u16(packet, 4)? as usize;
    let ancount = read_u16(packet, 6)? as usize;
    let nscount = read_u16(packet, 8)? as usize;
    let arcount = read_u16(packet, 10)? as usize;
    let mut offset = 12usize;

    for _ in 0..qdcount {
        let (_, next) = read_dns_name(packet, offset)?;
        offset = next.saturating_add(4);
        if offset > packet.len() {
            return Ok(Vec::new());
        }
    }

    let mut records = Vec::new();
    for _ in 0..(ancount + nscount + arcount) {
        let (name, next) = read_dns_name(packet, offset)?;
        offset = next;
        if offset + 10 > packet.len() {
            break;
        }
        let record_type = read_u16(packet, offset)?;
        offset += 2;
        let class = read_u16(packet, offset)?;
        offset += 2;
        let ttl = read_u32(packet, offset)?;
        offset += 4;
        let data_len = read_u16(packet, offset)? as usize;
        offset += 2;
        if offset + data_len > packet.len() {
            break;
        }
        let data_offset = offset;
        let data_end = offset + data_len;
        offset = data_end;
        if class & !DNS_CACHE_FLUSH != DNS_CLASS_IN {
            continue;
        }

        let data = match record_type {
            DNS_TYPE_PTR => {
                let (value, end) = read_dns_name(packet, data_offset)?;
                if end != data_end {
                    continue;
                }
                MdnsRecordData::Ptr(value)
            }
            DNS_TYPE_SRV => {
                if data_len < 7 {
                    MdnsRecordData::Other
                } else {
                    let (target, end) = read_dns_name(packet, data_offset + 6)?;
                    if end != data_end {
                        continue;
                    }
                    MdnsRecordData::Srv(MdnsSrvEndpoint {
                        priority: read_u16(packet, data_offset)?,
                        weight: read_u16(packet, data_offset + 2)?,
                        port: read_u16(packet, data_offset + 4)?,
                        target,
                    })
                }
            }
            DNS_TYPE_A => {
                if data_len == 4 {
                    MdnsRecordData::A(Ipv4Addr::new(
                        packet[data_offset],
                        packet[data_offset + 1],
                        packet[data_offset + 2],
                        packet[data_offset + 3],
                    ))
                } else {
                    MdnsRecordData::Other
                }
            }
            DNS_TYPE_AAAA => MdnsRecordData::Aaaa,
            _ => MdnsRecordData::Other,
        };
        records.push(MdnsRecord { name, data, cache_flush: class & DNS_CACHE_FLUSH != 0, ttl });
    }

    Ok(records)
}

fn is_smb_instance(normalized_name: &str) -> bool {
    normalized_name
        .strip_suffix(SMB_SERVICE_NAME)
        .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.') && dns_labels(prefix).len() == 1)
}

fn is_smb_srv(normalized_name: &str, endpoint: &MdnsSrvEndpoint) -> bool {
    let target = endpoint.target.trim_end_matches('.');
    is_smb_instance(normalized_name) && endpoint.port != 0 && !target.is_empty()
        && !target.contains('\\') && target.parse::<std::net::IpAddr>().is_err()
}

fn service_to_device(
    service: &SmbService,
    host_addresses: &MdnsIpv4Cache,
    phase: MdnsDiscoveryPhase,
    now: Instant,
) -> Option<SmbDevice> {
    let endpoint = service.resolved_srv(now)?;
    let target = trim_trailing_dot(&endpoint.target);
    let port = endpoint.port;
    let address = host_addresses.resolved_address(&target, phase, now);
    let host = if let Some(address) = address {
        address.to_string()
    } else if phase == MdnsDiscoveryPhase::Final {
        target.clone()
    } else {
        return None;
    };
    let location = if port == 445 {
        format!("smb://{}/", host)
    } else {
        format!("smb://{}:{}/", host, port)
    };
    let friendly_name = service_label(&service.instance_name);
    let smb_aliases = if address.is_some() {
        vec![DiscoveredSmbAlias {
            hostname: normalize_dns_name(&target),
            usn: normalize_dns_name(&service.instance_name),
        }]
    } else {
        Vec::new()
    };

    Some(SmbDevice {
        instance_name: service.instance_name.clone(),
        location,
        friendly_name,
        server: Some(target),
        service_type: SMB_SERVICE_NAME.to_string(),
        smb_aliases,
    })
}

fn service_label(instance_name: &str) -> Option<String> {
    let label = dns_labels(instance_name).into_iter().next()?;
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_string())
}

fn dns_labels(name: &str) -> Vec<String> {
    let mut labels = Vec::new();
    let mut label = String::new();
    let mut characters = name.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => label.push(characters.next().unwrap_or('\\')),
            '.' => labels.push(std::mem::take(&mut label)),
            _ => label.push(character),
        }
    }
    if !label.is_empty() {
        labels.push(label);
    }
    labels
}

fn encode_dns_name(name: &str, packet: &mut Vec<u8>) -> Result<(), String> {
    for label in dns_labels(name) {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(format!("Invalid mDNS label length: {}", bytes.len()));
        }
        packet.push(bytes.len() as u8);
        packet.extend_from_slice(bytes);
    }
    packet.push(0);
    Ok(())
}

fn read_dns_name(packet: &[u8], offset: usize) -> Result<(String, usize), String> {
    let mut labels = Vec::new();
    let mut cursor = offset;
    let mut next_offset = None;
    let mut jumps = 0usize;

    loop {
        if cursor >= packet.len() {
            return Err("Malformed mDNS packet: name exceeds packet".to_string());
        }
        let len = packet[cursor];
        if len & 0xC0 == 0xC0 {
            if cursor + 1 >= packet.len() {
                return Err("Malformed mDNS packet: truncated pointer".to_string());
            }
            let pointer = (((len & 0x3F) as usize) << 8) | packet[cursor + 1] as usize;
            if next_offset.is_none() {
                next_offset = Some(cursor + 2);
            }
            cursor = pointer;
            jumps += 1;
            if jumps > 16 {
                return Err("Malformed mDNS packet: pointer loop".to_string());
            }
            continue;
        }
        if len == 0 {
            let end = next_offset.unwrap_or(cursor + 1);
            return Ok((labels.join("."), end));
        }
        cursor += 1;
        let end = cursor + len as usize;
        if len > 63 || end > packet.len() {
            return Err("Malformed mDNS packet: truncated label".to_string());
        }
        let mut label = String::new();
        for character in String::from_utf8_lossy(&packet[cursor..end]).chars() {
            if matches!(character, '.' | '\\') {
                label.push('\\');
            }
            label.push(character);
        }
        labels.push(label);
        cursor = end;
    }
}

fn normalize_dns_name(value: &str) -> String {
    trim_trailing_dot(value).to_ascii_lowercase()
}

fn trim_trailing_dot(value: &str) -> String {
    value.trim_end_matches('.').to_string()
}

fn read_u16(packet: &[u8], offset: usize) -> Result<u16, String> {
    if offset + 2 > packet.len() {
        return Err("Malformed mDNS packet: expected u16".to_string());
    }
    Ok(u16::from_be_bytes([packet[offset], packet[offset + 1]]))
}

fn read_u32(packet: &[u8], offset: usize) -> Result<u32, String> {
    if offset + 4 > packet.len() {
        return Err("Malformed mDNS packet: expected u32".to_string());
    }
    Ok(u32::from_be_bytes([
        packet[offset],
        packet[offset + 1],
        packet[offset + 2],
        packet[offset + 3],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smb_browse_distinguishes_anonymous_from_a_named_empty_password() {
        assert!(browse_password("", "").unwrap().is_none());
        assert_eq!(browse_password("guest", "").unwrap().unwrap().as_bytes(), b"");
        assert_eq!(browse_password("guest", "example").unwrap().unwrap().as_bytes(), b"example");
    }

    #[test]
    fn smb_playback_preserves_effective_credentials_for_each_saved_connection() {
        let mut connection = NetworkConnectionRecord {
            id: "fixture".into(),
            label: "Test SMB connection".into(),
            protocol: "smb".into(),
            base_url: "smb://WORKGROUP%3Bfixture:embedded%20password@nas.test/share/".into(),
            username: String::new(),
            password: String::new(),
            smb_use_explicit_credentials: None,
            default_path: "/".into(),
            tls_certificate_der: None,
            added_order: None,
        };
        let url = build_playback_url(&connection, "/file.mkv").unwrap();
        assert_eq!(url, "smb://nas.test/share/file.mkv");
        assert_eq!(
            playback_open_url(&connection, &url).unwrap(),
            "smb://WORKGROUP;fixture:embedded%20password@nas.test/share/file.mkv",
        );

        connection.username = "other".into();
        connection.password = "saved@password".into();
        assert_eq!(
            playback_open_url(&connection, &url).unwrap(),
            "smb://other:saved%40password@nas.test/share/file.mkv",
        );

        connection.smb_use_explicit_credentials = Some(true);
        connection.password.clear();
        assert_eq!(
            playback_open_url(&connection, &url).unwrap(),
            "smb://other:@nas.test/share/file.mkv",
        );
        let parsed = parse_smb_connection(&connection).unwrap();
        assert_eq!(parsed.username, "other");
        assert_eq!(browse_password(&parsed.username, &parsed.password).unwrap().unwrap().as_bytes(), b"");

        connection.username.clear();
        assert_eq!(playback_open_url(&connection, &url).unwrap(), url);
        let parsed = parse_smb_connection(&connection).unwrap();
        assert!(browse_password(&parsed.username, &parsed.password).unwrap().is_none());

        connection.password = "password-only@".into();
        let open_url = Url::parse(&playback_open_url(&connection, &url).unwrap()).unwrap();
        assert_eq!(percent_decode_str(open_url.username()).collect::<Vec<_>>(), default_smb_username());
        assert_eq!(open_url.password(), Some("password-only%40"));
    }

    fn discovered_device(name: &str, location: &str, service_type: &str) -> SmbDevice {
        SmbDevice {
            instance_name: name.into(),
            location: location.into(),
            friendly_name: Some(name.into()),
            server: None,
            service_type: service_type.into(),
            smb_aliases: Vec::new(),
        }
    }

    fn mdns_address(host: &str, address: Ipv4Addr, cache_flush: bool) -> MdnsRecord {
        MdnsRecord { name: host.into(), data: MdnsRecordData::A(address), cache_flush, ttl: 120 }
    }

    fn mdns_ptr(instance: &str) -> MdnsRecord {
        MdnsRecord {
            name: SMB_SERVICE_NAME.into(), data: MdnsRecordData::Ptr(instance.into()),
            cache_flush: false, ttl: 120,
        }
    }

    fn mdns_srv(instance: &str, target: &str, port: u16, cache_flush: bool) -> MdnsRecord {
        MdnsRecord {
            name: instance.into(),
            data: MdnsRecordData::Srv(MdnsSrvEndpoint { priority: 0, weight: 0, port, target: target.into() }),
            cache_flush, ttl: 120,
        }
    }

    fn mdns_snapshot(cache: &MdnsDiscoveryCache, now: Instant) -> Vec<SmbDevice> {
        finish_mdns_discovery(cache, &HashSet::new(), now, |_| {})
    }

    #[test]
    fn discovery_prefers_mdns_for_the_same_endpoint_in_either_order() {
        let netbios = discovered_device("CAT", "smb://192.0.2.29/", "netbios");
        let mdns = discovered_device("cat.local", "smb://192.0.2.29:445/", SMB_SERVICE_NAME);

        for (first, second) in [(&netbios, &mdns), (&mdns, &netbios)] {
            let mut devices = HashMap::new();
            assert!(merge_discovered_device(&mut devices, first.clone()).is_some());
            assert_eq!(
                merge_discovered_device(&mut devices, second.clone()).is_some(),
                first.service_type == "netbios",
            );
            assert_eq!(devices.len(), 1);
            assert_eq!(devices.values().next().unwrap().instance_name, mdns.instance_name);
        }
    }

    #[test]
    fn discovery_keeps_all_verified_aliases_for_the_same_endpoint_in_either_order() {
        let mut primary = discovered_device("Primary", "smb://192.0.2.29/", SMB_SERVICE_NAME);
        primary.smb_aliases.push(DiscoveredSmbAlias {
            hostname: "primary.local".into(),
            usn: "primary._smb._tcp.local".into(),
        });
        let mut secondary = discovered_device("Secondary", "smb://192.0.2.29:445/", SMB_SERVICE_NAME);
        secondary.smb_aliases.push(DiscoveredSmbAlias {
            hostname: "secondary.local".into(),
            usn: "secondary._smb._tcp.local".into(),
        });
        let expected = [primary.smb_aliases[0].clone(), secondary.smb_aliases[0].clone()];
        for (first, second) in [(&primary, &secondary), (&secondary, &primary)] {
            let mut devices = HashMap::new();
            merge_discovered_device(&mut devices, first.clone()).unwrap();
            let merged = merge_discovered_device(&mut devices, second.clone()).unwrap();
            assert_eq!(merged.instance_name, primary.instance_name);
            assert_eq!(merged.smb_aliases, expected);
            assert!(merge_discovered_device(&mut devices, secondary.clone()).is_none());
            assert_eq!(devices.len(), 1);
        }
    }

    #[test]
    fn discovery_keeps_distinct_endpoints_with_the_same_name() {
        let mut devices = HashMap::new();
        for location in ["smb://192.0.2.29/", "smb://192.0.2.30/", "smb://192.0.2.29:1445/"] {
            let device = discovered_device("CAT", location, "netbios");
            assert!(merge_discovered_device(&mut devices, device).is_some());
        }
        assert_eq!(devices.len(), 3);
    }

    #[test]
    fn mdns_uses_only_advertised_smb_instances_and_retains_early_addresses() {
        assert!(is_smb_instance("cat._smb._tcp.local"));
        assert!(!is_smb_instance("cat.invalid._smb._tcp.local"));
        assert!(!is_smb_instance("cat._device-info._tcp.local"));
        assert!(!is_smb_instance("_smb._tcp.local"));

        let now = Instant::now();
        let instance = "CAT._smb._tcp.local";
        let mut cache = MdnsDiscoveryCache::default();
        cache.record_response(&[mdns_address("cat.local", Ipv4Addr::new(192, 0, 2, 29), false)], now);
        cache.record_response(&[mdns_srv(instance, "CAT.local.", 445, true)], now);
        assert!(mdns_snapshot(&cache, now).is_empty());

        cache.record_response(&[mdns_ptr(instance)], now);
        let service = &cache.services["cat._smb._tcp.local"];
        assert!(service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, now).is_none());
        let resolved = mdns_snapshot(&cache, now).pop().unwrap();
        assert_eq!(resolved.location, "smb://192.0.2.29/");
        assert_eq!(resolved.smb_aliases, [DiscoveredSmbAlias {
            hostname: "cat.local".into(), usn: "cat._smb._tcp.local".into(),
        }]);

        let empty_addresses = MdnsIpv4Cache::default();
        let sparse = service_to_device(service, &empty_addresses, MdnsDiscoveryPhase::Final, now).unwrap();
        assert_eq!(sparse.location, "smb://CAT.local/");
        assert_eq!(sparse.server.as_deref(), Some("CAT.local"));
        assert!(sparse.smb_aliases.is_empty());

        let mut ptr_only = MdnsDiscoveryCache::default();
        ptr_only.record_response(&[mdns_ptr(instance)], now);
        assert!(mdns_snapshot(&ptr_only, now).is_empty());
    }

    #[test]
    fn mdns_ptr_queries_preserve_literal_dots_in_instance_labels() {
        let owner = b"\x0aOffice.NAS\x04_smb\x04_tcp\x05local\0";
        let mut packet = vec![0; 12];
        packet[2] = 0x84;
        packet[7] = 1;
        encode_dns_name(SMB_SERVICE_NAME, &mut packet).unwrap();
        packet.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        packet.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        packet.extend_from_slice(&120u32.to_be_bytes());
        packet.extend_from_slice(&(owner.len() as u16).to_be_bytes());
        packet.extend_from_slice(owner);

        let mut cache = MdnsDiscoveryCache::default();
        let records = parse_mdns_records(&packet).unwrap();
        let (questions, _) = cache.record_response(&records, Instant::now());
        assert_eq!(questions, [(r"Office\.NAS._smb._tcp.local".into(), DNS_TYPE_SRV)]);
        let mut encoded_owner = Vec::new();
        encode_dns_name(&questions[0].0, &mut encoded_owner).unwrap();
        assert_eq!(encoded_owner, owner);
        assert_eq!(service_label(&questions[0].0).as_deref(), Some("Office.NAS"));
    }

    #[test]
    fn mdns_parser_preserves_ttl_and_cache_flush_bit() {
        let mut packet = vec![0; 12];
        packet[2] = 0x84;
        packet[7] = 3;
        for (class, ttl, last_octet) in [
            (DNS_CLASS_IN, 120u32, 29),
            (DNS_CLASS_IN | DNS_CACHE_FLUSH, 0, 30),
            (3 | DNS_CACHE_FLUSH, 120, 31),
        ] {
            encode_dns_name("cat.local", &mut packet).unwrap();
            packet.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
            packet.extend_from_slice(&class.to_be_bytes());
            packet.extend_from_slice(&ttl.to_be_bytes());
            packet.extend_from_slice(&4u16.to_be_bytes());
            packet.extend_from_slice(&[192, 0, 2, last_octet]);
        }

        let records = parse_mdns_records(&packet).unwrap();
        assert_eq!(records.len(), 2);
        assert!(!records[0].cache_flush);
        assert_eq!(records[0].ttl, 120);
        assert!(matches!(records[0].data, MdnsRecordData::A(ip) if ip == Ipv4Addr::new(192, 0, 2, 29)));
        assert!(records[1].cache_flush);
        assert_eq!(records[1].ttl, 0);
        assert!(matches!(records[1].data, MdnsRecordData::A(ip) if ip == Ipv4Addr::new(192, 0, 2, 30)));
    }

    #[test]
    fn mdns_address_cache_replaces_old_answers_without_losing_a_multi_address_set() {
        let host = "cat.local";
        let old = Ipv4Addr::new(192, 0, 2, 29);
        let primary = Ipv4Addr::new(192, 0, 2, 30);
        let secondary = Ipv4Addr::new(192, 0, 2, 31);
        let now = Instant::now();
        let refresh = now + Duration::from_millis(1100);
        let mut cache = MdnsIpv4Cache::default();
        cache.record_response(&[mdns_address(host, old, false)], now);
        assert_eq!(cache.resolved_address(host, MdnsDiscoveryPhase::Final, now), Some(old));

        cache.record_response(&[mdns_address(host, primary, true)], refresh);
        assert_eq!(cache.resolved_address(host, MdnsDiscoveryPhase::Final, refresh), Some(primary));
        let next = refresh + Duration::from_millis(100);
        cache.record_response(&[mdns_address(host, secondary, true)], next);
        assert_eq!(cache.resolved_address(host, MdnsDiscoveryPhase::Final, next), None);
        assert_eq!(cache.hosts[host].iter().filter(|entry| entry.flush_at.is_none()).count(), 2);

        let later = refresh + Duration::from_millis(1200);
        cache.record_response(&[
            mdns_address(host, secondary, true),
            mdns_address(host, primary, true),
        ], later);
        assert_eq!(cache.hosts[host].len(), 2);
        assert_eq!(cache.resolved_address(host, MdnsDiscoveryPhase::Final, later), None);

        cache.record_response(&[mdns_address(host, old, false)], later);
        cache.record_response(&[mdns_address(host, secondary, false)], later);
        assert_eq!(cache.resolved_address("CAT.local.", MdnsDiscoveryPhase::Final, later), None);
    }

    #[test]
    fn mdns_address_advertised_with_smb_srv_takes_precedence_over_an_early_address() {
        let host = "cat.local";
        let instance = "CAT._smb._tcp.local";
        let old = Ipv4Addr::new(192, 0, 2, 29);
        let current = Ipv4Addr::new(192, 0, 2, 30);
        let now = Instant::now();
        let mut cache = MdnsDiscoveryCache::default();
        cache.record_response(&[mdns_address(host, old, true)], now);
        assert_eq!(cache.host_addresses.resolved_address(host, MdnsDiscoveryPhase::Final, now), Some(old));

        let confirmed = now + Duration::from_millis(100);
        cache.record_response(&[
            mdns_address(host, current, true),
            mdns_ptr(instance),
            mdns_srv(instance, "CAT.local.", 445, true),
        ], confirmed);
        assert_eq!(cache.host_addresses.hosts[host].iter().filter(|entry| entry.flush_at.is_none()).count(), 2);
        assert_eq!(cache.host_addresses.resolved_address(host, MdnsDiscoveryPhase::Live, confirmed), Some(current));

        let repeated = now + Duration::from_millis(200);
        cache.record_response(&[mdns_address(host, old, false)], repeated);
        let service = &cache.services["cat._smb._tcp.local"];
        let live = service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, repeated).unwrap();
        assert_eq!(live.location, "smb://192.0.2.30/");
    }

    #[test]
    fn mdns_split_address_update_with_equal_evidence_uses_hostname_until_resolved() {
        let host = "cat.local";
        let instance = "CAT._smb._tcp.local";
        let old = Ipv4Addr::new(192, 0, 2, 29);
        let current = Ipv4Addr::new(192, 0, 2, 30);
        let now = Instant::now();
        let mut cache = MdnsDiscoveryCache::default();
        cache.record_response(&[mdns_ptr(instance), mdns_address(host, old, true)], now);

        let announced = now + Duration::from_millis(50);
        cache.record_response(&[mdns_srv(instance, host, 1445, true)], announced);
        let service = &cache.services["cat._smb._tcp.local"];
        assert!(service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, announced).is_none());

        let updated = now + Duration::from_millis(100);
        cache.record_response(&[mdns_address(host, current, true)], updated);
        let service = &cache.services["cat._smb._tcp.local"];
        assert!(service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, updated).is_none());
        let sparse = mdns_snapshot(&cache, updated).pop().unwrap();
        assert_eq!(sparse.location, "smb://cat.local:1445/");
        assert!(sparse.smb_aliases.is_empty());

        let confirmed = now + Duration::from_millis(1100);
        cache.record_response(&[mdns_address(host, current, true)], confirmed);
        let service = &cache.services["cat._smb._tcp.local"];
        assert!(service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, confirmed).is_none());
        let resolved = mdns_snapshot(&cache, confirmed).pop().unwrap();
        assert_eq!(resolved.location, "smb://192.0.2.30:1445/");
        assert_eq!(resolved.smb_aliases.len(), 1);
    }

    #[test]
    fn mdns_newer_standalone_flush_suspends_an_older_confirmed_address() {
        let host = "cat.local";
        let instance = "CAT._smb._tcp.local";
        let old = Ipv4Addr::new(192, 0, 2, 29);
        let current = Ipv4Addr::new(192, 0, 2, 30);
        let now = Instant::now();
        let srv = || mdns_srv(instance, host, 445, true);
        let mut cache = MdnsDiscoveryCache::default();
        cache.record_response(&[mdns_ptr(instance), srv(), mdns_address(host, old, true)], now);

        let repeated = now + Duration::from_millis(50);
        cache.record_response(&[mdns_address(host, old, true)], repeated);
        assert_eq!(cache.host_addresses.resolved_address(host, MdnsDiscoveryPhase::Live, repeated), Some(old));

        let conflicting = now + Duration::from_millis(100);
        cache.record_response(&[mdns_address(host, current, true)], conflicting);
        assert!(cache.host_addresses.resolved_address(host, MdnsDiscoveryPhase::Live, conflicting).is_none());
        let fallback = mdns_snapshot(&cache, conflicting).pop().unwrap();
        assert_eq!(fallback.location, "smb://cat.local/");
        assert!(fallback.smb_aliases.is_empty());

        let repeated = now + Duration::from_millis(150);
        cache.record_response(&[mdns_address(host, old, false)], repeated);
        assert_eq!(cache.host_addresses.resolved_address(host, MdnsDiscoveryPhase::Final, repeated), None);
        cache.record_response(&[srv(), mdns_address(host, current, true)], now + Duration::from_millis(200));
        let end = now + Duration::from_millis(250);
        cache.record_response(&[mdns_address(host, old, false)], end);
        assert_eq!(cache.host_addresses.hosts[host].iter().filter(|entry| entry.flush_at.is_none()).count(), 2);
        let resolved = mdns_snapshot(&cache, end).pop().unwrap();
        assert_eq!(resolved.location, "smb://192.0.2.30/");
        assert_eq!(resolved.smb_aliases.len(), 1);
    }

    #[test]
    fn mdns_final_snapshot_keeps_new_flush_srv_after_delayed_nonflush_answer() {
        let instance = "CAT._smb._tcp.local";
        let instance_key = "cat._smb._tcp.local";
        let old = Ipv4Addr::new(192, 0, 2, 29);
        let current = Ipv4Addr::new(192, 0, 2, 30);
        let now = Instant::now();
        let mut cache = MdnsDiscoveryCache::default();
        cache.record_response(&[
            mdns_ptr(instance), mdns_srv(instance, "old.local", 445, true), mdns_address("old.local", old, true),
        ], now);
        let service = &cache.services[instance_key];
        let live = service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, now).unwrap();
        assert_eq!(live.location, "smb://192.0.2.29/");

        cache.record_response(&[
            mdns_srv(instance, "new.local", 1445, true), mdns_address("new.local", current, true),
        ], now + Duration::from_millis(1100));
        cache.record_response(&[mdns_srv(instance, "old.local", 445, false)], now + Duration::from_millis(1200));
        let end = now + Duration::from_millis(2200);
        cache.record_response(&[mdns_srv(instance, "old.local", 445, false)], end);

        let emitted_instances = HashSet::from([instance_key.to_string()]);
        let devices = finish_mdns_discovery(&cache, &emitted_instances, end, |_| {
            panic!("already emitted instances should not emit another live event");
        });
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].instance_name, live.instance_name);
        assert_eq!(devices[0].location, "smb://192.0.2.30:1445/");
        assert_eq!(devices[0].smb_aliases[0].hostname, "new.local");

        let mut merged = HashMap::new();
        merge_discovered_device(&mut merged, discovered_device("CAT", "smb://192.0.2.29/", "netbios"));
        merge_discovered_device(&mut merged, devices.into_iter().next().unwrap());
        assert_eq!(merged.len(), 2);
        let netbios = &merged[&("192.0.2.29".to_string(), 445)];
        assert_eq!(netbios.service_type, "netbios");
        assert!(netbios.smb_aliases.is_empty());
    }

    #[test]
    fn mdns_conflicting_srv_records_produce_no_endpoint() {
        let instance = "CAT._smb._tcp.local";
        let now = Instant::now();
        let conflicting = now + Duration::from_millis(200);
        for cache_flush in [false, true] {
            let mut cache = MdnsDiscoveryCache::default();
            cache.record_response(&[
                mdns_ptr(instance), mdns_srv(instance, "cat.local", 445, true),
                mdns_address("cat.local", Ipv4Addr::new(192, 0, 2, 29), true),
            ], now);
            cache.record_response(&[mdns_srv(instance, "cat.local", 1445, cache_flush)], conflicting);
            let service = &cache.services["cat._smb._tcp.local"];
            assert!(service_to_device(service, &cache.host_addresses, MdnsDiscoveryPhase::Live, conflicting).is_none());
            assert!(mdns_snapshot(&cache, conflicting).is_empty());
        }
    }

    #[test]
    fn mdns_goodbyes_expire_matching_records_after_one_second_and_allow_rescue() {
        let instance = "CAT._smb._tcp.local";
        let host = "cat.local";
        let ip = Ipv4Addr::new(192, 0, 2, 29);
        let initial_records = || [mdns_ptr(instance), mdns_srv(instance, host, 445, true), mdns_address(host, ip, true)];
        let now = Instant::now();
        let withdrawn = now + Duration::from_millis(200);
        let end = withdrawn + MDNS_GOODBYE_GRACE;
        let netbios = discovered_device("CAT", "smb://192.0.2.29/", "netbios");

        for index in 0..3 {
            for rescue in [false, true] {
                let mut cache = MdnsDiscoveryCache::default();
                cache.record_response(&initial_records(), now);

                let mut goodbye = initial_records().into_iter().nth(index).unwrap();
                goodbye.ttl = 0;
                let withdrew_address = matches!(goodbye.data, MdnsRecordData::A(_));
                cache.record_response(&[goodbye], withdrawn);
                let just_before_expiry = end - Duration::from_millis(1);
                let during_grace = mdns_snapshot(&cache, just_before_expiry).pop().unwrap();
                assert_eq!(during_grace.location, "smb://192.0.2.29/");

                if rescue {
                    let positive = initial_records().into_iter().nth(index).unwrap();
                    cache.record_response(&[positive], just_before_expiry);
                    let rescued = mdns_snapshot(&cache, end).pop().unwrap();
                    assert_eq!(rescued.location, "smb://192.0.2.29/");
                    assert_eq!(rescued.smb_aliases.len(), 1);
                    continue;
                }

                let devices = mdns_snapshot(&cache, end);
                if withdrew_address {
                    assert_eq!(devices.len(), 1);
                    assert_eq!(devices[0].location, "smb://cat.local/");
                    assert!(devices[0].smb_aliases.is_empty());
                } else {
                    assert!(devices.is_empty());
                }
                let mut merged = HashMap::new();
                merge_discovered_device(&mut merged, netbios.clone());
                for device in devices {
                    merge_discovered_device(&mut merged, device);
                }
                let independent = &merged[&("192.0.2.29".to_string(), 445)];
                assert_eq!(independent.service_type, "netbios");
                assert!(independent.smb_aliases.is_empty());
            }
        }
    }
}
