use super::auth::{authorize, remote_session_from_cookie};
use super::state::{
    authorize_playlist_mutation, cache_playlist_mutation, cached_playlist_mutation,
    is_connection_active, CachedPlaylistMutation, RemoteControlState,
};
use crate::protocol::{
    BrowseNetworkConnectionDto, CommandEnvelopeDto, CommandResultDto, CoreErrorDto, DeletePlaylistDto, GetPlaylistEntriesPageDto, ImportPlaylistFromSourceDto, NetworkBrowseEntryDto, NetworkBrowseResultDto, NetworkConnectionSummaryDto, PlayPlaylistEntryDto, PlaybackCommandDto, PlaybackSnapshotDto, PlaylistEntriesPageDto, PlaylistEntryDto, PlaylistSummaryDto, SaveNetworkConnectionDto, PROTOCOL_VERSION,
};
use crate::AppState;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use log::warn;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tauri::{Emitter, Manager};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum WebSocketClientMessage {
    Command { envelope: CommandEnvelopeDto },
    Navigation { id: Option<String>, action: String },
    PlaylistSummaries { id: Option<String> },
    PlaylistSnapshot { id: Option<String> },
    PlaylistEntriesPage { id: Option<String>, request: GetPlaylistEntriesPageDto },
    PlayPlaylistEntry { request: PlayPlaylistEntryDto },
    DeletePlaylist { id: Option<String>, request: DeletePlaylistDto },
    ImportPlaylistFromSource { id: Option<String>, request: ImportPlaylistFromSourceDto },
    NetworkConnections { id: Option<String> },
    SaveNetworkConnection { id: Option<String>, request: SaveNetworkConnectionDto },
    BrowseNetworkConnection { id: Option<String>, request: BrowseNetworkConnectionDto },
    Ping { id: Option<String> },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
#[allow(dead_code)]
enum WebSocketServerMessage {
    Hello { protocol_version: u32 },
    State { state: PlaybackSnapshotDto },
    Pong { id: Option<String> },
    CommandResult { result: CommandResultDto },
    NavigationResult { id: Option<String>, ok: bool },
    PlaylistSummaries { id: Option<String>, playlists: Vec<PlaylistSummaryDto> },
    PlaylistSnapshot { id: Option<String>, snapshot: crate::protocol::PlaylistSnapshotDto },
    PlaylistEntriesPage { id: Option<String>, page: PlaylistEntriesPageDto },
    PlaylistDeleted { id: Option<String>, playlist_id: String, collection_revision: u64 },
    PlaylistImported { id: Option<String>, playlist: PlaylistSummaryDto, collection_revision: u64 },
    NetworkConnections { id: Option<String>, connections: Vec<NetworkConnectionSummaryDto> },
    NetworkBrowseResult { id: Option<String>, result: NetworkBrowseResultDto },
    Error { id: Option<String>, error: CoreErrorDto },
}

pub(super) async fn websocket(
    State(state): State<RemoteControlState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let session = headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(remote_session_from_cookie)
        .map(str::to_owned);
    match authorize(&state, &headers, query.get("token").map(String::as_str)) {
        Ok(()) => upgrade
            .on_upgrade(move |socket| handle_websocket(socket, state, session))
            .into_response(),
        Err(error) => error.into_response(),
    }
}

async fn handle_websocket(
    socket: WebSocket,
    state: RemoteControlState,
    session: Option<String>,
) {
    let (mut sender, mut receiver) = socket.split();
    let legacy_client_id = format!("remote-legacy-{}", uuid::Uuid::now_v7());
    let hello = WebSocketServerMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
    };
    if send_ws_json(&mut sender, &hello).await.is_err() {
        return;
    }

    let mut playback_state = {
        let app_state: tauri::State<'_, AppState> = state.app_handle.state();
        app_state.playback_state.subscribe()
    };
    let mut playlist_snapshots = {
        let app_state: tauri::State<'_, AppState> = state.app_handle.state();
        app_state.playlist_service.subscribe()
    };
    let initial_state = playback_state.borrow().clone();
    if send_ws_json(
        &mut sender,
        &WebSocketServerMessage::State {
            state: initial_state,
        },
    )
    .await
    .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            changed = playback_state.changed() => {
                if changed.is_err() {
                    return;
                }
                if !is_connection_active(&state, session.as_deref()) {
                    return;
                }
                let next_state = playback_state.borrow().clone();
                if send_ws_json(&mut sender, &WebSocketServerMessage::State { state: next_state }).await.is_err() {
                    return;
                }
            }
            changed = playlist_snapshots.changed() => {
                if changed.is_err() {
                    return;
                }
                if !is_connection_active(&state, session.as_deref()) {
                    return;
                }
                let Some(snapshot) = playlist_snapshots.borrow().clone() else {
                    continue;
                };
                if send_ws_json(&mut sender, &WebSocketServerMessage::PlaylistSnapshot { id: None, snapshot }).await.is_err() {
                    return;
                }
            }
            message = receiver.next() => {
                let Some(message) = message else {
                    return;
                };
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        warn!("Websocket receive failed: {error}");
                        return;
                    }
                };

                match message {
                    Message::Text(text) => {
                        if !is_connection_active(&state, session.as_deref()) {
                            return;
                        }
                        let response = handle_websocket_text(
                            &state,
                            &text,
                            &legacy_client_id,
                            session.as_deref(),
                        ).await;
                        if send_ws_json(&mut sender, &response).await.is_err() {
                            return;
                        }
                    }
                    Message::Close(_) => return,
                    Message::Ping(payload) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn handle_websocket_text(
    state: &RemoteControlState,
    text: &str,
    legacy_client_id: &str,
    session: Option<&str>,
) -> WebSocketServerMessage {
    match serde_json::from_str::<WebSocketClientMessage>(text) {
        Ok(WebSocketClientMessage::Ping { id }) => WebSocketServerMessage::Pong { id },
        Ok(WebSocketClientMessage::PlaylistSummaries { id }) => {
            let app_state: tauri::State<'_, AppState> = state.app_handle.state();
            match app_state.playlist_service.list_summaries(&state.app_handle) {
                Ok(playlists) => WebSocketServerMessage::PlaylistSummaries {
                    id,
                    playlists: playlists.into_iter().map(|playlist| PlaylistSummaryDto {
                        id: playlist.id, name: playlist.name, created_at: playlist.created_at,
                        order_index: playlist.order_index, revision: playlist.revision.max(0) as u64,
                        entry_count: playlist.entry_count, is_protected: playlist.is_protected,
                    }).collect(),
                },
                Err(message) => WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message } },
            }
        }
        Ok(WebSocketClientMessage::PlaylistSnapshot { id }) => {
            let app_state: tauri::State<'_, AppState> = state.app_handle.state();
            match app_state.playlist_service.snapshot(&state.app_handle) {
                Ok(snapshot) => WebSocketServerMessage::PlaylistSnapshot { id, snapshot },
                Err(message) => WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message } },
            }
        }
        Ok(WebSocketClientMessage::NetworkConnections { id }) => {
            match crate::store::network_connection_store::list_network_connections(&state.app_handle) {
                Ok(connections) => WebSocketServerMessage::NetworkConnections { id, connections: connections.into_iter().map(|item| NetworkConnectionSummaryDto { id: item.id, label: item.label, protocol: item.protocol }).collect() },
                Err(_) => WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message: "network connections are unavailable".to_string() } },
            }
        }
        Ok(WebSocketClientMessage::SaveNetworkConnection { id, request }) => {
            let connection = crate::store::network_connection_store::NetworkConnectionRecord {
                id: request.id,
                label: request.label,
                protocol: request.protocol,
                base_url: request.base_url,
                username: request.username,
                password: request.password,
                smb_use_explicit_credentials: request.smb_use_explicit_credentials,
                default_path: request.default_path,
                tls_certificate_der: None,
                added_order: None,
            };
            match crate::store::network_connection_store::save_network_connection(&state.app_handle, connection) {
                Ok(connections) => WebSocketServerMessage::NetworkConnections { id, connections: connections.into_iter().map(|item| NetworkConnectionSummaryDto { id: item.id, label: item.label, protocol: item.protocol }).collect() },
                Err(message) => WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message } },
            }
        }
        Ok(WebSocketClientMessage::BrowseNetworkConnection { id, request }) => {
            let result = async {
                let connection = crate::store::network_connection_store::find_network_connection(&state.app_handle, &request.connection_id)?;
                let protocol = crate::network::service::protocol_from_connection(&connection)?;
                // A remote client omits the path only for its initial connection.
                // Resolve that request through the same default-path logic as the
                // desktop browser; explicit paths remain normal navigation.
                let mode = if request.path.is_some() { "browse" } else { "connect" };
                let path = crate::network::service::resolve_browse_path(&state.app_handle, &connection, protocol, request.path, mode);
                crate::network::service::browse_connection(&state.app_handle, &connection, &path, protocol).await
            }.await;
            match result {
                Ok(result) => WebSocketServerMessage::NetworkBrowseResult { id, result: NetworkBrowseResultDto { path: result.path, entries: result.entries.into_iter().map(|entry| NetworkBrowseEntryDto { name: entry.name, path: entry.path, entry_type: entry.entry_type, playback_key: entry.playback_key }).collect() } },
                Err(_) => { log::warn!("remote network browse failed"); WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message: "network browse failed".to_string() } } }
            }
        }
        Ok(WebSocketClientMessage::PlaylistEntriesPage { id, request }) => {
            let app_state: tauri::State<'_, AppState> = state.app_handle.state();
            let result = (|| {
                let page = app_state.playlist_service.list_entries(&state.app_handle, &request.playlist_id, request.offset, request.limit)?;
                Ok::<_, String>(PlaylistEntriesPageDto {
                    playlist_id: page.playlist_id,
                    playlist_revision: u64::try_from(page.playlist_revision)
                        .map_err(|_| "invalid negative playlist revision".to_string())?,
                    total: page.total,
                    offset: page.offset,
                    entries: page.entries.into_iter().map(|entry| PlaylistEntryDto {
                        id: entry.id, playback_key: entry.path, title: entry.title,
                        artwork_ref: entry.artwork_ref, added_at: entry.added_at,
                        order_index: entry.order_index, revision: entry.revision.max(0) as u64,
                    }).collect(),
                })
            })();
            match result {
                Ok(page) => WebSocketServerMessage::PlaylistEntriesPage { id, page },
                Err(message) => WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message } },
            }
        }
        Ok(WebSocketClientMessage::PlayPlaylistEntry { request }) => {
            let id = Some(request.command_id.clone());
            let app_state: tauri::State<'_, AppState> = state.app_handle.state();
            let entry = app_state.playlist_service.get_entry(&state.app_handle, &request.playlist_id, &request.entry_id);
            match entry {
                Ok(Some(entry)) => {
                    app_state.navigation_service.set_playback_playlist_id(Some(request.playlist_id));
                    let envelope = CommandEnvelopeDto { command_id: request.command_id, client_id: request.client_id, playback_session_id: None, command: PlaybackCommandDto::PlaySource { key: entry.path, title: entry.title } };
                    match crate::commands::navigation::execute_navigation_envelope(&state.app_handle, &app_state, envelope).await {
                        Ok(result) => WebSocketServerMessage::CommandResult { result },
                        Err(error) => WebSocketServerMessage::Error { id, error },
                    }
                }
                Ok(None) => WebSocketServerMessage::Error { id, error: CoreErrorDto::PlaylistNotFound { message: "playlist entry not found".into(), playlist_id: request.playlist_id } },
                Err(message) => WebSocketServerMessage::Error { id, error: CoreErrorDto::ExecutionFailed { message } },
            }
        }
        Ok(WebSocketClientMessage::DeletePlaylist { id, request }) => {
            execute_playlist_mutation(state, id, session, |app_state| {
                let summary = app_state.playlist_service.get_summary(&state.app_handle, &request.playlist_id)
                    .map_err(|message| CoreErrorDto::ExecutionFailed { message })?
                    .ok_or_else(|| CoreErrorDto::PlaylistNotFound {
                        message: "playlist not found".to_string(),
                        playlist_id: request.playlist_id.clone(),
                    })?;
                if summary.is_protected {
                    return Err(CoreErrorDto::ProtectedPlaylist {
                        message: "protected playlist cannot be deleted".to_string(),
                        playlist_id: summary.id,
                    });
                }
                let current_revision = summary.revision.max(0) as u64;
                if current_revision != request.expected_playlist_revision {
                    return Err(CoreErrorDto::PlaylistVersionConflict {
                        message: "playlist changed before deletion".to_string(),
                        entity_type: "playlist".to_string(),
                        entity_id: Some(summary.id),
                        expected_revision: request.expected_playlist_revision,
                        current_revision,
                    });
                }
                app_state.playlist_service.delete_playlist(
                    &state.app_handle,
                    &request.playlist_id,
                    request.expected_playlist_revision as i64,
                ).map_err(|message| CoreErrorDto::ExecutionFailed { message })?;
                let snapshot = publish_playlist_snapshot(&state.app_handle, app_state)
                    .map_err(|message| CoreErrorDto::ExecutionFailed { message })?;
                Ok(CachedPlaylistMutation::Deleted {
                    playlist_id: request.playlist_id.clone(),
                    collection_revision: snapshot.collection_revision,
                })
            })
        }
        Ok(WebSocketClientMessage::ImportPlaylistFromSource { id, request }) => {
            execute_playlist_mutation(state, id, session, |app_state| {
                let prepared = crate::commands::playback::prepare_playlist_import(
                    &state.app_handle,
                    &request.source,
                ).map_err(|message| CoreErrorDto::ExecutionFailed { message })?;
                let playlist = app_state.playlist_service.import_prepared_playlist(
                    &state.app_handle,
                    prepared,
                ).map_err(|message| CoreErrorDto::ExecutionFailed { message })?;
                let snapshot = publish_playlist_snapshot(&state.app_handle, app_state)
                    .map_err(|message| CoreErrorDto::ExecutionFailed { message })?;
                Ok(CachedPlaylistMutation::Imported {
                    playlist: PlaylistSummaryDto {
                        id: playlist.id,
                        name: playlist.name,
                        created_at: playlist.created_at,
                        order_index: playlist.order_index,
                        revision: playlist.revision.max(0) as u64,
                        entry_count: playlist.entry_count,
                        is_protected: playlist.is_protected,
                    },
                    collection_revision: snapshot.collection_revision,
                })
            })
        }
        Ok(WebSocketClientMessage::Command { envelope }) => {
            let id = Some(envelope.command_id.clone());
            if crate::core::playback_service::PlaybackService::is_navigation_command(
                &envelope.command,
            ) {
                let app_state: tauri::State<'_, AppState> = state.app_handle.state();
                match crate::commands::navigation::execute_navigation_envelope(
                    &state.app_handle,
                    &app_state,
                    envelope,
                )
                .await
                {
                    Ok(result) => WebSocketServerMessage::CommandResult { result },
                    Err(error) => WebSocketServerMessage::Error { id, error },
                }
            } else {
                let app_state: tauri::State<'_, AppState> = state.app_handle.state();
                let is_seek = matches!(
                    &envelope.command,
                    crate::protocol::PlaybackCommandDto::SeekAbsolute { .. }
                        | crate::protocol::PlaybackCommandDto::SeekRelative { .. }
                );
                if is_seek {
                    if let Err(error) = state.app_handle.emit("remote-seek-started", ()) {
                        warn!("Failed to emit seek start: {error}");
                    }
                }
                match app_state.playback_service.execute(&state.app_handle, &app_state, envelope).await {
                    Ok(result) => WebSocketServerMessage::CommandResult { result },
                    Err(error) => {
                        if is_seek {
                            if let Err(emit_error) = state.app_handle.emit("remote-seek-failed", ()) {
                                warn!("Failed to emit seek failure: {emit_error}");
                            }
                        }
                        WebSocketServerMessage::Error { id, error }
                    }
                }
            }
        }
        Ok(WebSocketClientMessage::Navigation { id, action }) => {
            let envelope = navigation_action_to_envelope(&action, id.as_deref(), legacy_client_id);
            match envelope {
                Ok(mut envelope) => {
                    let command_id = Some(envelope.command_id.clone());
                    let app_state: tauri::State<'_, AppState> = state.app_handle.state();
                    // Legacy navigation carries no session. Bind it before waiting for admission.
                    envelope.playback_session_id = app_state.playback_state.current().playback_session_id;
                    match crate::commands::navigation::execute_navigation_envelope(
                        &state.app_handle,
                        &app_state,
                        envelope,
                    )
                    .await
                    {
                        Ok(result) => WebSocketServerMessage::CommandResult { result },
                        Err(error) => WebSocketServerMessage::Error {
                            id: command_id,
                            error,
                        },
                    }
                }
                Err(error) => WebSocketServerMessage::Error {
                    id,
                    error: CoreErrorDto::InvalidCommand { message: error },
                },
            }
        }
        Err(error) => WebSocketServerMessage::Error {
            id: None,
            error: CoreErrorDto::InvalidCommand {
                message: format!("invalid websocket message: {error}"),
            },
        },
    }
}

fn execute_playlist_mutation(
    state: &RemoteControlState,
    id: Option<String>,
    session: Option<&str>,
    mutation: impl FnOnce(&AppState) -> Result<CachedPlaylistMutation, CoreErrorDto>,
) -> WebSocketServerMessage {
    let request_id = match id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => id.to_string(),
        None => {
            return WebSocketServerMessage::Error {
                id,
                error: CoreErrorDto::InvalidCommand {
                    message: "playlist mutation requests require an id".to_string(),
                },
            };
        }
    };
    let session = match authorize_playlist_mutation(state, session) {
        Ok(session) => session,
        Err(error) => return WebSocketServerMessage::Error { id, error },
    };
    if let Some(result) = cached_playlist_mutation(state, &session, &request_id) {
        return playlist_mutation_response(Some(request_id), result);
    }

    let app_state: tauri::State<'_, AppState> = state.app_handle.state();
    let result = match mutation(&app_state) {
        Ok(result) => result,
        Err(error) => CachedPlaylistMutation::Error(error),
    };
    cache_playlist_mutation(state, &session, &request_id, result.clone());
    playlist_mutation_response(Some(request_id), result)
}

fn playlist_mutation_response(
    id: Option<String>,
    result: CachedPlaylistMutation,
) -> WebSocketServerMessage {
    match result {
        CachedPlaylistMutation::Deleted {
            playlist_id,
            collection_revision,
        } => WebSocketServerMessage::PlaylistDeleted {
            id,
            playlist_id,
            collection_revision,
        },
        CachedPlaylistMutation::Imported {
            playlist,
            collection_revision,
        } => WebSocketServerMessage::PlaylistImported {
            id,
            playlist,
            collection_revision,
        },
        CachedPlaylistMutation::Error(error) => WebSocketServerMessage::Error { id, error },
    }
}

fn publish_playlist_snapshot(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<crate::protocol::PlaylistSnapshotDto, String> {
    let snapshot = state.playlist_service.publish_snapshot(app)?;
    app.emit("playlist-snapshot", &snapshot)
        .map_err(|error| error.to_string())?;
    Ok(snapshot)
}

fn navigation_action_to_envelope(
    action: &str,
    id: Option<&str>,
    client_id: &str,
) -> Result<CommandEnvelopeDto, String> {
    let command = match action {
        "previous" => crate::protocol::PlaybackCommandDto::Previous,
        "next" => crate::protocol::PlaybackCommandDto::Next,
        _ => return Err(format!("unsupported navigation action: {action}")),
    };
    Ok(CommandEnvelopeDto {
        command_id: id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
        client_id: client_id.to_string(),
        playback_session_id: None,
        command,
    })
}

async fn send_ws_json(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &WebSocketServerMessage,
) -> Result<(), String> {
    let text = serde_json::to_string(message).map_err(|error| error.to_string())?;
    sender
        .send(Message::Text(text))
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{navigation_action_to_envelope, WebSocketClientMessage, WebSocketServerMessage};
    use crate::protocol::{PlaybackCommandDto, PROTOCOL_VERSION};

    #[test]
    fn legacy_navigation_preserves_connection_and_request_identity() {
        let envelope = navigation_action_to_envelope(
            "next",
            Some("request-42"),
            "legacy-connection-7",
        )
        .expect("legacy navigation should map to a command envelope");

        assert_eq!(envelope.command_id, "request-42");
        assert_eq!(envelope.client_id, "legacy-connection-7");
        assert!(matches!(envelope.command, PlaybackCommandDto::Next));
    }

    #[test]
    fn hello_uses_the_current_protocol_version() {
        let message = serde_json::to_value(WebSocketServerMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .expect("hello message should serialize");

        assert_eq!(message["type"], "hello");
        assert_eq!(message["protocol_version"], PROTOCOL_VERSION);
    }

    #[test]
    fn save_network_connection_message_accepts_camel_case_fields() {
        let message = serde_json::from_str::<WebSocketClientMessage>(
            r#"{
                "type":"saveNetworkConnection",
                "id":"request-1",
                "request":{
                    "id":"webdav-1",
                    "label":"NAS",
                    "protocol":"webdav",
                    "baseUrl":"http://nas.local/dav",
                    "username":"media",
                    "password":"secret",
                    "defaultPath":"/Movies"
                }
            }"#,
        )
        .expect("save network connection message should deserialize");

        match message {
            WebSocketClientMessage::SaveNetworkConnection { id, request } => {
                assert_eq!(id.as_deref(), Some("request-1"));
                assert_eq!(request.id, "webdav-1");
                assert_eq!(request.base_url, "http://nas.local/dav");
                assert_eq!(request.smb_use_explicit_credentials, None);
                assert_eq!(request.default_path, "/Movies");
            }
            _ => panic!("unexpected websocket message"),
        }
    }

    #[test]
    fn save_network_connection_message_can_mark_smb_credentials_explicit() {
        let message = serde_json::from_value::<WebSocketClientMessage>(serde_json::json!({
            "type": "saveNetworkConnection",
            "request": {
                "id": "smb-1",
                "label": "NAS",
                "protocol": "smb",
                "baseUrl": "smb://fixture:legacy@nas.test/share/",
                "username": "",
                "password": "",
                "smbUseExplicitCredentials": true,
                "defaultPath": "/"
            }
        }))
        .expect("explicit SMB save should deserialize");

        let WebSocketClientMessage::SaveNetworkConnection { request, .. } = message else {
            panic!("unexpected websocket message");
        };
        assert_eq!(request.smb_use_explicit_credentials, Some(true));
        assert!(request.username.is_empty());
        assert!(request.password.is_empty());
    }
}
