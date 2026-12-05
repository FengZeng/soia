use crate::network::types::{DiscoveredNetworkConnection, NetworkBrowseEntry, NetworkBrowseResult};
use crate::store::network_connection_store::NetworkConnectionRecord;
use serde::Serialize;
use std::borrow::Cow;
use std::time::Duration;
use tauri::Emitter;
use tokio::time::Instant;

const NETWORK_DISCOVERY_FOUND_EVENT: &str = "network-discovery-found";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkDiscoveryFoundPayload {
    scan_id: Option<String>,
    connection: DiscoveredNetworkConnection,
}

fn emit_discovered_connection(
    app: &tauri::AppHandle,
    scan_id: Option<&str>,
    connection: DiscoveredNetworkConnection,
) {
    let payload = NetworkDiscoveryFoundPayload {
        scan_id: scan_id.map(ToString::to_string),
        connection,
    };
    if let Err(error) = app.emit(NETWORK_DISCOVERY_FOUND_EVENT, payload) {
        log::debug!("Failed to emit network discovery item: {}", error);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BrowseProtocol {
    Webdav,
    Dlna,
    Smb,
}

fn ensure_protocol(connection: &NetworkConnectionRecord, expected: &[&str]) -> Result<(), String> {
    let protocol = connection.protocol.trim().to_ascii_lowercase();
    if expected
        .iter()
        .any(|item| protocol == item.to_ascii_lowercase())
    {
        return Ok(());
    }
    Err(format!(
        "Connection {} protocol {} does not match required protocol",
        connection.id, connection.protocol
    ))
}

pub(crate) fn protocol_from_str(value: &str) -> Option<BrowseProtocol> {
    match value.trim().to_ascii_lowercase().as_str() {
        "webdav" => Some(BrowseProtocol::Webdav),
        "http-dlna" | "dlna" => Some(BrowseProtocol::Dlna),
        "smb" | "samba" => Some(BrowseProtocol::Smb),
        _ => None,
    }
}

pub(crate) fn protocol_from_connection(
    connection: &NetworkConnectionRecord,
) -> Result<BrowseProtocol, String> {
    protocol_from_str(&connection.protocol).ok_or_else(|| {
        format!(
            "Unsupported protocol {} for connection {}",
            connection.protocol, connection.id
        )
    })
}

pub(crate) fn resolve_protocol_with_hint(
    connection: &NetworkConnectionRecord,
    protocol_hint: Option<&str>,
) -> Result<BrowseProtocol, String> {
    let connection_protocol = protocol_from_connection(connection)?;
    if let Some(value) = protocol_hint {
        let requested = protocol_from_str(value)
            .ok_or_else(|| format!("Unsupported protocol hint: {}", value))?;
        if requested != connection_protocol {
            return Err(format!(
                "Protocol mismatch: connection={} requested={}",
                connection.protocol, value
            ));
        }
    }
    Ok(connection_protocol)
}

pub(crate) fn validate_mode(mode: &str) -> Result<(), String> {
    // `connect` means "initial browse using the shared default path or root".
    // `browse` means "navigate to caller-provided path (or protocol fallback)".
    match mode.trim().to_ascii_lowercase().as_str() {
        "connect" | "browse" => Ok(()),
        other => Err(format!("Unsupported browse mode: {}", other)),
    }
}

pub(crate) fn resolve_browse_path(
    app: &tauri::AppHandle,
    connection: &NetworkConnectionRecord,
    protocol: BrowseProtocol,
    path: Option<String>,
    mode: &str,
) -> String {
    let is_connect = mode.trim().eq_ignore_ascii_case("connect");
    if is_connect {
        if should_start_network_at_root(app) {
            return root_browse_path(protocol);
        }
        return path.unwrap_or_else(|| default_browse_path(connection, protocol));
    }
    normalize_input_path(path, protocol)
}

const NETWORK_START_AT_ROOT_SETTING_LABEL: &str = "NETWORK_START_AT_ROOT";

fn should_start_network_at_root(app: &tauri::AppHandle) -> bool {
    crate::store::ui_state_store::load_setting_value(
        app,
        NETWORK_START_AT_ROOT_SETTING_LABEL,
    )
    .ok()
    .flatten()
    .as_deref()
        == Some("On")
}

fn create_network_playback_key(
    connection_id: &str,
    protocol: BrowseProtocol,
    file_path: &str,
    parent_path: &str,
) -> String {
    match protocol {
        BrowseProtocol::Webdav => {
            crate::playback_source::create_webdav_playback_key(connection_id, file_path)
        }
        BrowseProtocol::Dlna => crate::playback_source::create_dlna_playback_key(
            connection_id,
            file_path,
            Some(parent_path),
        ),
        BrowseProtocol::Smb => {
            crate::playback_source::create_smb_playback_key(connection_id, file_path)
        }
    }
}

struct NetworkBrowseEntryInput {
    name: String,
    path: String,
    is_dir: bool,
    size: Option<u64>,
    modified_at: Option<String>,
    created_at: Option<String>,
}

impl NetworkBrowseEntryInput {
    fn new(
        name: String,
        path: String,
        is_dir: bool,
        size: Option<u64>,
        modified_at: Option<String>,
        created_at: Option<String>,
    ) -> Self {
        Self {
            name,
            path,
            is_dir,
            size,
            modified_at,
            created_at,
        }
    }
}

fn network_browse_entry(
    connection_id: &str,
    protocol: BrowseProtocol,
    parent_path: &str,
    input: NetworkBrowseEntryInput,
) -> NetworkBrowseEntry {
    let playback_key = (!input.is_dir).then(|| {
        create_network_playback_key(connection_id, protocol, &input.path, parent_path)
    });
    NetworkBrowseEntry {
        name: input.name,
        path: input.path,
        entry_type: if input.is_dir { "dir".into() } else { "file".into() },
        playback_key,
        size: input.size,
        modified_at: input.modified_at,
        created_at: input.created_at,
    }
}

pub(crate) async fn browse_connection(
    app: &tauri::AppHandle,
    connection: &NetworkConnectionRecord,
    path: &str,
    protocol: BrowseProtocol,
) -> Result<NetworkBrowseResult, String> {
    match protocol {
        BrowseProtocol::Webdav => {
            ensure_protocol(connection, &["webdav"])?;
            let result =
                crate::network::protocols::webdav::list_directory(app, connection, path).await?;
            let parent_path = result.path.clone();
            Ok(NetworkBrowseResult {
                path: result.path,
                entries: result
                    .entries
                    .into_iter()
                    .map(|entry| {
                        network_browse_entry(
                            &connection.id,
                            protocol,
                            &parent_path,
                            NetworkBrowseEntryInput::new(
                                entry.name,
                                entry.path,
                                entry.is_dir,
                                entry.size,
                                entry.modified_at,
                                entry.created_at,
                            ),
                        )
                    })
                    .collect(),
            })
        }
        BrowseProtocol::Dlna => {
            ensure_protocol(connection, &["http-dlna", "dlna"])?;
            let result =
                crate::network::protocols::dlna::browse_directory(app, connection, path).await?;
            let parent_path = result.path.clone();
            Ok(NetworkBrowseResult {
                path: result.path,
                entries: result
                    .entries
                    .into_iter()
                    .map(|entry| {
                        network_browse_entry(
                            &connection.id,
                            protocol,
                            &parent_path,
                            NetworkBrowseEntryInput::new(
                                entry.name,
                                entry.path,
                                entry.is_dir,
                                entry.size,
                                entry.modified_at,
                                None,
                            ),
                        )
                    })
                    .collect(),
            })
        }
        BrowseProtocol::Smb => {
            ensure_protocol(connection, &["smb", "samba"])?;
            let result = crate::network::protocols::smb::list_directory(connection, path).await?;
            let parent_path = result.path.clone();
            Ok(NetworkBrowseResult {
                path: result.path,
                entries: result
                    .entries
                    .into_iter()
                    .map(|entry| {
                        network_browse_entry(
                            &connection.id,
                            protocol,
                            &parent_path,
                            NetworkBrowseEntryInput::new(
                                entry.name,
                                entry.path,
                                entry.is_dir,
                                entry.size,
                                entry.modified_at,
                                None,
                            ),
                        )
                    })
                    .collect(),
            })
        }
    }
}

pub(crate) async fn discover_connections(
    app: &tauri::AppHandle,
    protocol: Option<&str>,
    timeout_secs: Option<u64>,
    scan_id: Option<&str>,
) -> Result<Vec<DiscoveredNetworkConnection>, String> {
    use crate::network::protocols::{dlna, smb};

    let protocol = protocol
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "all".to_string());
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(timeout_secs.unwrap_or(3).max(1)))
        .ok_or_else(|| "Network scan timeout is too large".to_string())?;

    let scan_dlna = async {
        if !matches!(protocol.as_str(), "all" | "http-dlna" | "dlna") {
            return None;
        }
        let to_connection = |item: dlna::DlnaDevice| DiscoveredNetworkConnection {
            protocol: "http-dlna".to_string(),
            usn: Some(item.usn),
            location: item.location,
            friendly_name: item.friendly_name,
            server: item.server,
            st: Some(item.st),
            smb_aliases: Vec::new(),
        };
        let result = dlna::discover_devices_with_callback(app, deadline, |item| {
            emit_discovered_connection(app, scan_id, to_connection(item));
        })
        .await;
        Some(result.map(|devices| devices.into_iter().map(to_connection).collect()))
    };
    let scan_smb = async {
        if !matches!(protocol.as_str(), "all" | "smb" | "samba") {
            return None;
        }
        let to_connection = |item: smb::SmbDevice| DiscoveredNetworkConnection {
            protocol: "smb".to_string(),
            usn: Some(item.instance_name),
            location: item.location,
            friendly_name: item.friendly_name,
            server: item.server,
            st: Some(item.service_type),
            smb_aliases: item.smb_aliases,
        };
        let result = smb::discover_devices_with_callback(deadline, |item| {
            emit_discovered_connection(app, scan_id, to_connection(item));
        })
        .await;
        Some(result.map(|devices| devices.into_iter().map(to_connection).collect()))
    };

    let (dlna, smb) = tokio::join!(scan_dlna, scan_smb);
    combine_discovery_results(dlna, smb)
}

fn combine_discovery_results(
    dlna: Option<Result<Vec<DiscoveredNetworkConnection>, String>>,
    smb: Option<Result<Vec<DiscoveredNetworkConnection>, String>>,
) -> Result<Vec<DiscoveredNetworkConnection>, String> {
    match (dlna, smb) {
        (Some(Ok(mut dlna)), Some(Ok(smb))) => {
            dlna.extend(smb);
            Ok(dlna)
        }
        (Some(Err(dlna)), Some(Err(smb))) => Err(format!("DLNA discovery: {dlna}; SMB discovery: {smb}")),
        (Some(Err(error)), Some(Ok(devices))) => {
            log::warn!("DLNA discovery failed: {error}");
            Ok(devices)
        }
        (Some(Ok(devices)), Some(Err(error))) => {
            log::warn!("SMB discovery failed: {error}");
            Ok(devices)
        }
        (Some(result), None) | (None, Some(result)) => result,
        (None, None) => Ok(Vec::new()),
    }
}

pub(crate) fn resolve_network_playback_url(
    connection: &NetworkConnectionRecord,
    protocol_hint: Option<&str>,
    file_path: &str,
) -> Result<String, String> {
    let protocol = resolve_protocol_with_hint(connection, protocol_hint)?;

    match protocol {
        BrowseProtocol::Webdav => {
            ensure_protocol(connection, &["webdav"])?;
            crate::network::protocols::webdav::build_playback_url(connection, file_path)
        }
        BrowseProtocol::Smb => {
            ensure_protocol(connection, &["smb", "samba"])?;
            crate::network::protocols::smb::build_playback_url(connection, file_path)
        }
        BrowseProtocol::Dlna => Err(format!(
            "network playback URL resolution does not support DLNA connection {}",
            connection.protocol
        )),
    }
}

fn default_browse_path(connection: &NetworkConnectionRecord, protocol: BrowseProtocol) -> String {
    let value = connection.default_path.trim();
    if !value.is_empty() {
        return match protocol {
            // Older saved connection files may contain `/0`; DLNA object IDs
            // are not slash-delimited paths, so keep the canonical ID form.
            BrowseProtocol::Dlna => {
                let object_id = value.trim_start_matches('/');
                if object_id.is_empty() {
                    "0".to_string()
                } else {
                    object_id.to_string()
                }
            }
            _ => value.to_string(),
        };
    }
    match protocol {
        BrowseProtocol::Webdav => "/".to_string(),
        BrowseProtocol::Dlna => "0".to_string(),
        BrowseProtocol::Smb => "/".to_string(),
    }
}

fn root_browse_path(protocol: BrowseProtocol) -> String {
    match protocol {
        BrowseProtocol::Webdav | BrowseProtocol::Smb => "/".to_string(),
        BrowseProtocol::Dlna => "0".to_string(),
    }
}

fn normalize_input_path(path: Option<String>, protocol: BrowseProtocol) -> String {
    let fallback: Cow<'static, str> = match protocol {
        BrowseProtocol::Webdav => Cow::Borrowed("/"),
        BrowseProtocol::Dlna => Cow::Borrowed("0"),
        BrowseProtocol::Smb => Cow::Borrowed("/"),
    };

    let value = path.unwrap_or_else(|| fallback.to_string());
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{combine_discovery_results, DiscoveredNetworkConnection};

    #[test]
    fn discovery_keeps_devices_when_one_protocol_fails() {
        let smb = DiscoveredNetworkConnection {
            protocol: "smb".into(),
            location: "smb://nas.test".into(),
            usn: None,
            friendly_name: None,
            server: None,
            st: None,
            smb_aliases: Vec::new(),
        };
        let devices = combine_discovery_results(
            Some(Err("DLNA unavailable".into())),
            Some(Ok(vec![smb])),
        ).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].protocol, "smb");
    }
}
