use crate::store::{json_io, media_db, storage_paths};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

const CONNECTIONS_FILE_NAME: &str = "network_connections.json";
static CONNECTIONS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock_connections() -> Result<MutexGuard<'static, ()>, String> {
    CONNECTIONS_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|error| error.to_string())
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConnectionRecord {
    pub id: String,
    pub label: String,
    pub protocol: String,
    pub base_url: String,
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smb_use_explicit_credentials: Option<bool>,
    pub default_path: String,
    #[serde(default)]
    pub tls_certificate_der: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_order: Option<i64>,
}

fn connections_file_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let data_dir = storage_paths::app_data_dir(app)?;
    Ok(data_dir.join(CONNECTIONS_FILE_NAME))
}

fn read_connections(path: &Path) -> Result<Vec<NetworkConnectionRecord>, String> {
    let mut connections: Vec<NetworkConnectionRecord> = json_io::read_json_or_default(path)?;
    // The store appended legacy connections in order of creation.
    for (index, connection) in connections.iter_mut().enumerate() {
        connection.added_order.get_or_insert(index as i64);
    }
    Ok(connections)
}

fn next_added_order(connections: &[NetworkConnectionRecord], now: i64) -> Result<i64, String> {
    let latest_order = connections.iter().filter_map(|connection| connection.added_order).max();
    match latest_order {
        Some(order) if order >= now => order
            .checked_add(1)
            .ok_or_else(|| "Network connection order is exhausted".to_string()),
        _ => Ok(now),
    }
}

fn normalize_connection(
    connection: &NetworkConnectionRecord,
) -> Result<NetworkConnectionRecord, String> {
    let id = connection.id.trim();
    if id.is_empty() {
        return Err("Connection id is required".into());
    }

    let label = connection.label.trim();
    if label.is_empty() {
        return Err("Connection name is required".into());
    }

    let base_url = connection.base_url.trim();
    if base_url.is_empty() {
        return Err("Server URL is required".into());
    }

    let protocol = if connection.protocol.trim().is_empty() {
        "webdav".to_string()
    } else {
        connection.protocol.trim().to_string()
    };

    let is_dlna =
        protocol.eq_ignore_ascii_case("http-dlna") || protocol.eq_ignore_ascii_case("dlna");
    let is_http_based = is_dlna || protocol.eq_ignore_ascii_case("webdav");
    let is_smb = crate::network::service::protocol_from_str(&protocol)
        == Some(crate::network::service::BrowseProtocol::Smb);
    let smb_use_explicit_credentials = connection.smb_use_explicit_credentials
        .filter(|enabled| is_smb && *enabled);
    // Keep the stored URL parseable so browsing, playback and the connection list all agree,
    // even when the user typed `host:port/path` without a scheme.
    let base_url = if is_http_based {
        crate::network::protocols::normalize_http_base_url(base_url)
    } else {
        base_url.to_string()
    };

    let default_path = {
        let value = connection.default_path.trim();
        if is_dlna {
            let object_id = value.trim_start_matches('/');
            if object_id.is_empty() {
                "0".to_string()
            } else {
                object_id.to_string()
            }
        } else if value.is_empty() {
            "/".to_string()
        } else if value.starts_with('/') {
            value.to_string()
        } else {
            format!("/{}", value)
        }
    };

    Ok(NetworkConnectionRecord {
        id: id.to_string(),
        label: label.to_string(),
        protocol,
        base_url,
        username: connection.username.trim().to_string(),
        password: connection.password.clone(),
        smb_use_explicit_credentials,
        default_path,
        tls_certificate_der: connection
            .tls_certificate_der
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string),
        added_order: connection.added_order,
    })
}

pub fn list_network_connections(
    app: &tauri::AppHandle,
) -> Result<Vec<NetworkConnectionRecord>, String> {
    let _guard = lock_connections()?;
    let path = connections_file_path(app)?;
    read_connections(&path)
}

pub fn save_network_connection(
    app: &tauri::AppHandle,
    connection: NetworkConnectionRecord,
) -> Result<Vec<NetworkConnectionRecord>, String> {
    let _guard = lock_connections()?;
    let path = connections_file_path(app)?;
    let mut normalized = normalize_connection(&connection)?;
    // The certificate is managed by the TLS probe, never by a frontend copy of the record.
    normalized.tls_certificate_der = None;
    let mut connections = read_connections(&path)?;

    if let Some(index) = connections.iter().position(|item| item.id == normalized.id) {
        let previous = &connections[index];
        normalized.added_order = previous.added_order;
        if normalized.base_url == previous.base_url {
            normalized.tls_certificate_der = previous.tls_certificate_der.clone();
        }
        if previous.smb_use_explicit_credentials == Some(true)
            && normalized.smb_use_explicit_credentials.is_none()
            && crate::network::service::protocol_from_str(&normalized.protocol)
                == Some(crate::network::service::BrowseProtocol::Smb)
        {
            // Older clients can update the connection without sending this SMB preference.
            normalized.smb_use_explicit_credentials = Some(true);
        }
        connections[index] = normalized;
    } else {
        if normalized.added_order.is_none() {
            normalized.added_order = Some(next_added_order(&connections, media_db::now_millis())?);
        }
        connections.push(normalized);
    }

    json_io::write_json(&path, &connections)?;
    Ok(connections)
}

pub(crate) fn save_tls_certificate(
    app: &tauri::AppHandle,
    connection_id: &str,
    expected_base_url: &str,
    certificate_der: &str,
) -> Result<(), String> {
    let _guard = lock_connections()?;
    let path = connections_file_path(app)?;
    let mut connections = read_connections(&path)?;
    let connection = connections
        .iter_mut()
        .find(|connection| connection.id == connection_id)
        .ok_or_else(|| format!("Connection {connection_id} not found"))?;
    if connection.base_url != expected_base_url {
        return Err(
            "WebDAV connection changed while its certificate was being inspected".to_string(),
        );
    }
    if let Some(existing) = connection.tls_certificate_der.as_deref() {
        if existing == certificate_der {
            return Ok(());
        }
        return Err("WebDAV server certificate changed; connection was stopped".to_string());
    }
    connection.tls_certificate_der = Some(certificate_der.to_string());
    json_io::write_json(&path, &connections)
}

pub fn delete_network_connection(
    app: &tauri::AppHandle,
    connection_id: &str,
) -> Result<Vec<NetworkConnectionRecord>, String> {
    let _guard = lock_connections()?;
    let path = connections_file_path(app)?;
    let mut connections = read_connections(&path)?;
    connections.retain(|item| item.id != connection_id);
    json_io::write_json(&path, &connections)?;
    Ok(connections)
}

pub fn find_network_connection(
    app: &tauri::AppHandle,
    connection_id: &str,
) -> Result<NetworkConnectionRecord, String> {
    let connection = list_network_connections(app)?
        .into_iter()
        .find(|item| item.id == connection_id);
    connection.ok_or_else(|| format!("Connection {} not found", connection_id))
}

pub fn clear_network_connections(app: &tauri::AppHandle) -> Result<(), String> {
    let _guard = lock_connections()?;
    let path = connections_file_path(app)?;
    let empty_connections: Vec<NetworkConnectionRecord> = Vec::new();
    json_io::write_json(&path, &empty_connections)
}

#[cfg(test)]
mod tests {
    use super::{next_added_order, normalize_connection, NetworkConnectionRecord};

    fn record(protocol: &str, base_url: &str) -> NetworkConnectionRecord {
        NetworkConnectionRecord {
            id: "connection".to_string(),
            label: "Server".to_string(),
            protocol: protocol.to_string(),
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
    fn new_connections_get_a_later_order_when_the_clock_stalls_or_moves_back() {
        let mut newest = record("webdav", "http://nas/first");
        newest.added_order = Some(100);
        let mut older = record("webdav", "http://nas/older");
        older.added_order = Some(99);
        let mut connections = vec![newest, older];

        let mut added = record("webdav", "http://nas/next");
        added.added_order = Some(next_added_order(&connections, 100).unwrap());
        assert_eq!(added.added_order, Some(101));
        connections.push(added);

        assert_eq!(next_added_order(&connections, 90).unwrap(), 102);
        assert_eq!(next_added_order(&connections, 110).unwrap(), 110);
        assert_eq!(next_added_order(&[], 100).unwrap(), 100);
    }

    #[test]
    fn adds_the_default_scheme_to_http_based_urls() {
        let webdav = normalize_connection(&record("webdav", " 192.168.31.25:5244/dav ")).unwrap();
        assert_eq!(webdav.base_url, "http://192.168.31.25:5244/dav");

        let dlna = normalize_connection(&record("http-dlna", "nas:8200/MediaServer")).unwrap();
        assert_eq!(dlna.base_url, "http://nas:8200/MediaServer");
    }

    #[test]
    fn leaves_other_protocols_untouched() {
        let smb = normalize_connection(&record("smb", "smb://nas/media")).unwrap();
        assert_eq!(smb.base_url, "smb://nas/media");

        let ftp = normalize_connection(&record("ftp", "ftp://nas:2121")).unwrap();
        assert_eq!(ftp.base_url, "ftp://nas:2121");
    }

    #[test]
    fn saves_explicit_smb_credential_preference_without_altering_legacy_url() {
        let mut smb = record("samba", "smb://fixture:legacy@nas/media/subdir");
        let legacy = serde_json::to_value(&smb).unwrap();
        assert!(legacy.get("smbUseExplicitCredentials").is_none());
        assert_eq!(
            serde_json::from_value::<NetworkConnectionRecord>(legacy)
                .unwrap()
                .smb_use_explicit_credentials,
            None,
        );

        smb.smb_use_explicit_credentials = Some(true);
        let normalized = normalize_connection(&smb).unwrap();
        assert_eq!(normalized.base_url, smb.base_url);
        let saved = serde_json::to_value(&normalized).unwrap();
        assert_eq!(saved["smbUseExplicitCredentials"], serde_json::json!(true));
        assert_eq!(
            serde_json::from_value::<NetworkConnectionRecord>(saved)
                .unwrap()
                .smb_use_explicit_credentials,
            Some(true),
        );
    }
}
