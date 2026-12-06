use serde::Serialize;
use tauri::Manager;
use url::Url;

use super::direct_smb::{parse_direct_url, public_url, DirectSmbSources};
use super::display::{display_path_for_smb, display_path_for_webdav};
use super::key::{
    create_dlna_playback_key, create_smb_playback_key, create_webdav_playback_key,
    decode_url_component, parse_playback_source, PlaybackSource,
};

use crate::store::network_connection_store::{list_network_connections, NetworkConnectionRecord};

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum ResolvedPlaybackSourceResult {
    Local {
        playback_key: String,
        display_path: String,
        file_path: String,
    },
    Webdav {
        playback_key: String,
        display_path: String,
        connection_id: String,
        file_path: String,
    },
    Dlna {
        playback_key: String,
        display_path: String,
        connection_id: String,
        resource_url: String,
        parent_path: Option<String>,
    },
    Smb {
        playback_key: String,
        display_path: String,
        connection_id: String,
        file_path: String,
    },
    DirectSmb {
        playback_key: String,
        display_path: String,
        resource_url: String,
        #[serde(skip)]
        open_url: String,
    },
}

impl ResolvedPlaybackSourceResult {
    pub(crate) fn playback_key(&self) -> &str {
        match self {
            Self::Local { playback_key, .. }
            | Self::Webdav { playback_key, .. }
            | Self::Dlna { playback_key, .. }
            | Self::Smb { playback_key, .. }
            | Self::DirectSmb { playback_key, .. } => playback_key,
        }
    }
}

fn is_smb_protocol(protocol: &str) -> bool {
    let normalized = protocol.trim().to_ascii_lowercase();
    normalized == "smb" || normalized == "samba"
}

fn url_host_key(url: &url::Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

fn decoded_url_path_segments(url: &url::Url) -> Vec<String> {
    url.path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(decode_url_component)
        .collect()
}

fn normalized_path_from_segments(segments: &[String]) -> String {
    if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    }
}

fn resolve_matching_smb_playback_source(
    url: &Url,
    connections: Vec<NetworkConnectionRecord>,
) -> Option<ResolvedPlaybackSourceResult> {
    let url_host = url_host_key(url)?;
    let url_segments = decoded_url_path_segments(url);
    let mut best_match: Option<(String, String, usize)> = None;
    for connection in connections {
        if !is_smb_protocol(&connection.protocol) {
            continue;
        }
        let Ok(base_url) = url::Url::parse(connection.base_url.trim()) else {
            continue;
        };
        if !base_url.scheme().eq_ignore_ascii_case("smb") {
            continue;
        }
        if url_host_key(&base_url).as_deref() != Some(url_host.as_str()) {
            continue;
        }

        let base_segments = decoded_url_path_segments(&base_url);
        let is_prefix = base_segments
            .iter()
            .enumerate()
            .all(|(index, segment)| url_segments.get(index) == Some(segment));
        if !is_prefix {
            continue;
        }

        let score = base_segments.len();
        if best_match
            .as_ref()
            .map(|(_, _, best_score)| score > *best_score)
            .unwrap_or(true)
        {
            let file_path = normalized_path_from_segments(&url_segments[base_segments.len()..]);
            best_match = Some((connection.id, file_path, score));
        }
    }

    best_match.map(|(connection_id, file_path, _)| {
        let playback_key = create_smb_playback_key(&connection_id, &file_path);
        ResolvedPlaybackSourceResult::Smb {
            display_path: display_path_for_smb(Some(&connection_id), Some(&file_path)),
            connection_id,
            file_path,
            playback_key,
        }
    })
}

fn resolve_direct_smb(
    direct_sources: &DirectSmbSources,
    raw: &str,
    load_saved: impl FnOnce() -> Result<Vec<NetworkConnectionRecord>, String>,
) -> Result<ResolvedPlaybackSourceResult, String> {
    let playback_key = direct_sources.protect_key(raw)?.into_owned();
    let url = parse_direct_url(&playback_key)?;
    let open_url = match direct_sources.lookup(&url)? {
        Some(open_url) => open_url,
        None => {
            if let Some(source) = resolve_matching_smb_playback_source(&url, load_saved()?) {
                return Ok(source);
            }
            url.to_string()
        }
    };
    let resource_url = public_url(url);
    Ok(ResolvedPlaybackSourceResult::DirectSmb {
        playback_key,
        display_path: resource_url.clone(),
        resource_url,
        open_url,
    })
}

pub(crate) async fn resolve(
    app: &tauri::AppHandle,
    key_or_url: &str,
) -> Result<ResolvedPlaybackSourceResult, String> {
    let raw = key_or_url;
    let trimmed = raw.trim();
    match parse_playback_source(raw) {
        PlaybackSource::Local { path } => {
            let playback_key = path.clone();
            Ok(ResolvedPlaybackSourceResult::Local {
                display_path: path.clone(),
                file_path: path,
                playback_key,
            })
        }
        PlaybackSource::Webdav {
            connection_id,
            file_path,
        } => {
            let playback_key = create_webdav_playback_key(&connection_id, &file_path);
            Ok(ResolvedPlaybackSourceResult::Webdav {
                playback_key,
                display_path: display_path_for_webdav(&connection_id, &file_path),
                connection_id,
                file_path,
            })
        }
        PlaybackSource::Dlna {
            connection_id,
            resource_url,
            parent_path,
        } => {
            let playback_key =
                create_dlna_playback_key(&connection_id, &resource_url, parent_path.as_deref());
            Ok(ResolvedPlaybackSourceResult::Dlna {
                playback_key,
                display_path: resource_url.clone(),
                connection_id,
                resource_url,
                parent_path,
            })
        }
        PlaybackSource::Smb {
            connection_id: Some(connection_id),
            file_path: Some(file_path),
        } => {
            let playback_key = create_smb_playback_key(&connection_id, &file_path);
            Ok(ResolvedPlaybackSourceResult::Smb {
                playback_key,
                display_path: display_path_for_smb(Some(&connection_id), Some(&file_path)),
                connection_id,
                file_path,
            })
        }
        PlaybackSource::DirectSmbUrl => {
            let state = app.state::<crate::AppState>();
            resolve_direct_smb(&state.direct_smb_sources, trimmed, || list_network_connections(app))
        }
        PlaybackSource::Smb { .. } => Err("Invalid SMB playback source".to_string()),
    }
}

#[tauri::command]
pub(crate) async fn resolve_playback_source(
    app: tauri::AppHandle,
    key_or_url: String,
) -> Result<ResolvedPlaybackSourceResult, String> {
    resolve(&app, &key_or_url).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_smb_respects_explicit_authentication_and_keeps_saved_matching_for_bare_urls() {
        let direct_sources = DirectSmbSources::default();
        let bare = "smb://nas.test/share/file.mkv";
        let load_saved = || Ok(vec![NetworkConnectionRecord {
            id: "smb-saved".to_string(),
            label: "Saved connection".to_string(),
            protocol: "samba".to_string(),
            base_url: "smb://nas.test/share/".to_string(),
            username: "saved".to_string(),
            password: "saved-password".to_string(),
            smb_use_explicit_credentials: None,
            default_path: "/".to_string(),
            tls_certificate_der: None,
            added_order: None,
        }]);
        assert!(matches!(resolve_direct_smb(&direct_sources, bare, load_saved).unwrap(),
            ResolvedPlaybackSourceResult::Smb { connection_id, .. } if connection_id == "smb-saved"));
        for (source, expected_open_url) in [
            ("SMB://WORKGROUP;fixture:p;@%25@nas.test/share/file.mkv", "smb://WORKGROUP;fixture:p%3B%40%25@nas.test/share/file.mkv"),
            ("smb://:@nas.test/share/file.mkv", bare),
        ] {
            let source = resolve_direct_smb(&direct_sources, source, load_saved).unwrap();
            let ResolvedPlaybackSourceResult::DirectSmb { open_url, .. } = &source else {
                panic!("an explicit link must keep its own authentication");
            };
            assert_eq!(open_url, expected_open_url);
            let serialized = serde_json::to_value(&source).unwrap();
            assert_eq!(serialized["displayPath"], bare);
            assert_eq!(serialized["resourceUrl"], bare);
            assert!(!serialized.to_string().contains('@'));
            assert!(serialized.get("openUrl").is_none());
            assert!(matches!(resolve_direct_smb(&direct_sources, source.playback_key(), load_saved).unwrap(),
                ResolvedPlaybackSourceResult::DirectSmb { open_url, .. } if open_url == expected_open_url));
        }
    }
}
