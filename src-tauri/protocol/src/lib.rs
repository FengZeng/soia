use serde::{Deserialize, Serialize};
use std::path::Path;
use ts_rs::TS;

pub const PROTOCOL_VERSION: u32 = 7;

/// Playback ordering mode owned by the playlist domain.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub enum PlaylistLoopModeDto {
    List,
    Shuffle,
}

/// Display ordering mode owned by the playlist domain.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub enum PlaylistSortModeDto {
    Name,
    Added,
}

/// A client-safe summary of one playlist in the Core-owned collection.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSummaryDto {
    pub id: String,
    pub name: String,
    #[ts(type = "number")]
    pub created_at: i64,
    #[ts(type = "number")]
    pub order_index: i64,
    #[ts(type = "number")]
    pub revision: u64,
    #[ts(type = "number")]
    pub entry_count: i64,
    pub is_protected: bool,
}

/// A playlist entry that clients may display and target in a mutation.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntryDto {
    pub id: String,
    pub playback_key: String,
    pub title: Option<String>,
    pub artwork_ref: Option<String>,
    #[ts(type = "number")]
    pub added_at: i64,
    #[ts(type = "number")]
    pub order_index: i64,
    #[ts(type = "number")]
    pub revision: u64,
}

/// Full client-safe representation of a playlist.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistDto {
    pub summary: PlaylistSummaryDto,
    pub entries: Vec<PlaylistEntryDto>,
}

/// Bounded entry-page request. Clients must not request a full collection snapshot.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct GetPlaylistEntriesPageDto {
    pub playlist_id: String,
    #[ts(type = "number")]
    pub offset: u32,
    #[ts(type = "number")]
    pub limit: u32,
}

/// One bounded page of entries from a single playlist.
#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntriesPageDto {
    pub playlist_id: String,
    #[ts(type = "number")]
    pub playlist_revision: u64,
    #[ts(type = "number")]
    pub total: i64,
    #[ts(type = "number")]
    pub offset: u32,
    pub entries: Vec<PlaylistEntryDto>,
}

/// Requests playback of an existing entry without exposing an arbitrary mutation surface.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlayPlaylistEntryDto {
    pub command_id: String,
    pub client_id: String,
    pub playlist_id: String,
    pub entry_id: String,
}

/// Requests an atomic playlist import from a supported source. Source recognition and parsing are
/// intentionally outside PlaylistService; adapters prepare entries before calling the service.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct ImportPlaylistFromSourceDto {
    pub source: String,
}

#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConnectionSummaryDto { pub id: String, pub label: String, pub protocol: String }

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct SaveNetworkConnectionDto {
    pub id: String,
    pub label: String,
    pub protocol: String,
    pub base_url: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    #[ts(optional)]
    pub smb_use_explicit_credentials: Option<bool>,
    pub default_path: String,
}

#[derive(Clone, Debug, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct BrowseNetworkConnectionDto { pub connection_id: String, pub path: Option<String> }

#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct NetworkBrowseEntryDto { pub name: String, pub path: String, pub entry_type: String, pub playback_key: Option<String> }

#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct NetworkBrowseResultDto { pub path: String, pub entries: Vec<NetworkBrowseEntryDto> }

/// Starts a Core-owned playlist-source operation. The client supplies only the source selection;
/// parsed entries remain in Core until the client returns its confirmation decision.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PreparePlaylistSourceOperationDto {
    pub client_id: String,
    pub sources: Vec<String>,
    pub preferred_title: Option<String>,
}

/// Presentation-safe data needed for a client-local playlist creation confirmation dialog.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSourceClientActionDto {
    pub operation_id: String,
    pub suggested_name: String,
    #[ts(type = "number")]
    pub item_count: u32,
    pub source_label: Option<String>,
}

/// Result of source preparation. Core either completes direct playback or asks the client for
/// the only UI-owned decision: whether to persist the prepared playlist and under what name.
#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PreparePlaylistSourceOperationResultDto {
    Completed {
        result: PlaylistSourceContinuationResultDto,
        #[ts(type = "number | null")]
        #[ts(rename = "playlistEntryCount")]
        #[serde(rename = "playlistEntryCount")]
        playlist_entry_count: Option<u32>,
    },
    ClientActionRequired {
        action: PlaylistSourceClientActionDto,
        #[ts(rename = "isLivePlayback")]
        #[serde(rename = "isLivePlayback")]
        is_live_playback: Option<bool>,
        #[ts(type = "number | null")]
        #[ts(rename = "playlistEntryCount")]
        #[serde(rename = "playlistEntryCount")]
        playlist_entry_count: Option<u32>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct ContinuePlaylistSourceOperationDto {
    pub client_id: String,
    pub operation_id: String,
    pub create_playlist: bool,
    pub playlist_name: Option<String>,
}

/// Result of a completed Core-owned playlist-source continuation.
#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSourceContinuationResultDto {
    pub playlist_id: Option<String>,
    pub playback_key: Option<String>,
    pub title: Option<String>,
    pub is_live_playback: bool,
    pub superseded: bool,
}

/// Remote-safe whole-playlist deletion input. Entry edits and metadata edits use distinct Desktop
/// DTOs and are deliberately not represented here.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct DeletePlaylistDto {
    pub playlist_id: String,
    #[ts(type = "number")]
    pub expected_playlist_revision: u64,
}

/// Authoritative playlist-domain state. Its revision changes only for collection
/// structure, not for unrelated playback progress updates.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistSnapshotDto {
    #[ts(type = "number")]
    pub collection_revision: u64,
    pub playlists: Vec<PlaylistSummaryDto>,
    pub playback_playlist_id: Option<String>,
    pub loop_mode: PlaylistLoopModeDto,
    pub sort_mode: PlaylistSortModeDto,
    pub is_loop_one: bool,
}

/// Input for adding an entry to a playlist. Playback keys and artwork references
/// are opaque client-safe values; adapters must not substitute host file paths.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CreatePlaylistEntryDto {
    pub playback_key: String,
    pub title: Option<String>,
    pub artwork_ref: Option<String>,
}

/// Creation validates the collection revision because it changes collection
/// structure rather than an existing playlist entity.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CreatePlaylistDto {
    pub name: String,
    #[ts(type = "number")]
    pub expected_collection_revision: u64,
}

/// A structural playlist mutation. Each variant declares the smallest relevant
/// revision scope so playback-progress updates cannot cause false conflicts.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PlaylistMutationDto {
    Rename {
        playlist_id: String,
        name: String,
        #[ts(type = "number")]
        expected_playlist_revision: u64,
    },
    Delete {
        playlist_id: String,
        #[ts(type = "number")]
        expected_playlist_revision: u64,
        #[ts(type = "number")]
        expected_collection_revision: u64,
    },
    AddEntries {
        playlist_id: String,
        entries: Vec<CreatePlaylistEntryDto>,
        #[ts(type = "number")]
        expected_playlist_revision: u64,
    },
    RemoveEntries {
        playlist_id: String,
        entry_ids: Vec<String>,
        #[ts(type = "number")]
        expected_playlist_revision: u64,
    },
    Clear {
        playlist_id: String,
        #[ts(type = "number")]
        expected_playlist_revision: u64,
    },
    MoveEntry {
        playlist_id: String,
        entry_id: String,
        #[ts(type = "number")]
        to_index: i64,
        #[ts(type = "number")]
        expected_playlist_revision: u64,
    },
    ReorderPlaylists {
        playlist_ids: Vec<String>,
        #[ts(type = "number")]
        expected_collection_revision: u64,
    },
    SetPlaybackPlaylist {
        playlist_id: Option<String>,
    },
    SetLoopMode {
        loop_mode: PlaylistLoopModeDto,
    },
    SetSortMode {
        sort_mode: PlaylistSortModeDto,
    },
    SetLoopOne {
        is_loop_one: bool,
    },
}

#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistMutationResultDto {
    pub playlist: Option<PlaylistDto>,
    #[ts(type = "number")]
    pub collection_revision: u64,
}

#[derive(Clone, Debug, Default, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct MediaTrackDto {
    #[ts(type = "number")]
    pub id: i64,
    pub track_type: String,
    pub title: String,
    pub lang: String,
    pub selected: bool,
    pub codec: Option<String>,
    pub codec_desc: Option<String>,
    pub decoder_desc: Option<String>,
    #[ts(type = "number | null")]
    pub demux_w: Option<i64>,
    #[ts(type = "number | null")]
    pub demux_h: Option<i64>,
    pub demux_fps: Option<f64>,
    #[ts(type = "number | null")]
    pub demux_bitrate: Option<i64>,
    #[ts(type = "number | null")]
    pub demux_samplerate: Option<i64>,
    pub demux_channels: Option<String>,
    #[ts(type = "number | null")]
    pub demux_channel_count: Option<i64>,
    pub fps: Option<f64>,
    #[ts(type = "number | null")]
    pub w: Option<i64>,
    #[ts(type = "number | null")]
    pub h: Option<i64>,
    pub is_default: Option<bool>,
    pub forced: Option<bool>,
    pub external: Option<bool>,
    pub external_filename: Option<String>,
}

/// Stable, transport-safe playback state sent to Tauri and WebSocket clients.
#[derive(Clone, Debug, Default, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackSnapshotDto {
    pub protocol_version: u32,
    #[ts(type = "number")]
    pub revision: u64,
    pub playback_session_id: Option<String>,
    pub playback_key: Option<String>,
    pub receiver_can_next: bool,
    pub playback_playlist_id: Option<String>,
    pub title: Option<String>,
    pub duration: f64,
    pub position: f64,
    pub buffered_position: f64,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub download_speed_bps: f64,
    pub source_loading: bool,
    pub source_loading_key: Option<String>,
    pub source_load_error: Option<String>,
    pub speed: f64,
    pub volume: f64,
    pub muted: bool,
    pub tracks: Vec<MediaTrackDto>,
    #[ts(type = "number")]
    pub playlist_position: i64,
    #[ts(type = "number")]
    pub playlist_count: i64,
}

/// Protocol-neutral receiver family. Protocol-specific transport details stay in Core adapters.
#[derive(Clone, Debug, Deserialize, Serialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub enum CastProtocolDto {
    Dlna,
    Chromecast,
}

/// Operations a receiver reports as safe to expose through the shared playback controls.
#[derive(Clone, Debug, Default, Deserialize, Serialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CastCapabilitiesDto {
    pub play: bool,
    pub pause: bool,
    pub seek: bool,
    pub stop: bool,
    pub volume: bool,
}

/// A discovered receiver. `id` is protocol-stable (UDN for DLNA, UUID for Chromecast), never an IP address.
#[derive(Clone, Debug, Deserialize, Serialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CastDeviceDto {
    pub id: String,
    pub protocol: CastProtocolDto,
    pub name: String,
    pub model_name: Option<String>,
    pub address: String,
    pub capabilities: CastCapabilitiesDto,
    #[ts(type = "number")]
    pub last_seen_at: u64,
}

/// Lifecycle state shared by all receiver adapters.
#[derive(Clone, Debug, Deserialize, Serialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub enum CastPhaseDto {
    Idle,
    Discovering,
    Connecting,
    Loading,
    Playing,
    Paused,
    Buffering,
    Stopped,
    Disconnected,
    Error,
}

/// User-safe error category. Adapter diagnostics must not expose URLs, credentials, or protocol frames.
#[derive(Clone, Debug, Deserialize, Serialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub enum CastErrorCodeDto {
    DiscoveryFailed,
    ConnectionFailed,
    LoadFailed,
    DeviceUnsupported,
    MediaUnavailable,
    DeviceDisconnected,
    CommandFailed,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS, PartialEq, Eq)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CastErrorDto {
    pub code: CastErrorCodeDto,
    pub message: String,
    pub device_id: Option<String>,
}

/// Transport-safe state for the active casting session. Receiver state is authoritative while a session is active.
#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CastSnapshotDto {
    #[ts(type = "number")]
    pub revision: u64,
    pub phase: CastPhaseDto,
    pub session_id: Option<String>,
    pub device: Option<CastDeviceDto>,
    pub media_title: Option<String>,
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    pub seekable: bool,
    pub last_error: Option<CastErrorDto>,
}

impl Default for CastSnapshotDto {
    fn default() -> Self {
        Self {
            revision: 0,
            phase: CastPhaseDto::Idle,
            session_id: None,
            device: None,
            media_title: None,
            position: 0.0,
            duration: 0.0,
            volume: 100.0,
            muted: false,
            seekable: false,
            last_error: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolVersionDto {
    pub version: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PlaybackCommandDto {
    SetPaused { paused: bool },
    SeekAbsolute { position: f64 },
    SeekRelative { seconds: f64 },
    SetVolume { volume: f64 },
    SetMuted { muted: bool },
    SetSpeed { speed: f64 },
    SelectAudioTrack {
        #[ts(type = "number")]
        #[serde(rename = "trackId")]
        track_id: i64,
    },
    SelectSubtitleTrack {
        #[ts(type = "number")]
        #[serde(rename = "trackId")]
        track_id: i64,
    },
    DisableSubtitles,
    Stop,
    Previous,
    Next,
    PlaySource {
        key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CommandEnvelopeDto {
    pub command_id: String,
    pub client_id: String,
    pub playback_session_id: Option<String>,
    pub command: PlaybackCommandDto,
}

#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CommandResultDto {
    pub command_id: String,
    #[ts(type = "number")]
    pub applied_snapshot_revision: u64,
}

#[derive(Clone, Debug, Serialize, TS)]
#[ts(export)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CoreErrorDto {
    InvalidCommand { message: String },
    ExecutionFailed { message: String },
    NavigationFailed { message: String },
    StalePlaybackSession {
        message: String,
        #[serde(rename = "requestedPlaybackSessionId")]
        requested_playback_session_id: Option<String>,
        #[serde(rename = "currentPlaybackSessionId")]
        current_playback_session_id: Option<String>,
    },
    PlaylistNotFound {
        message: String,
        playlist_id: String,
    },
    InvalidPlaylistMutation {
        message: String,
    },
    ProtectedPlaylist {
        message: String,
        playlist_id: String,
    },
    PlaylistVersionConflict {
        message: String,
        entity_type: String,
        entity_id: Option<String>,
        #[ts(type = "number")]
        expected_revision: u64,
        #[ts(type = "number")]
        current_revision: u64,
    },
    RemotePermissionDenied { message: String },
}

pub fn export_types(path: impl AsRef<Path>) -> Result<(), String> {
    let path = path.as_ref();
    std::fs::create_dir_all(path).map_err(|error| error.to_string())?;
    PlaylistLoopModeDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistSortModeDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistSummaryDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistEntryDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistDto::export_all_to(path).map_err(|error| error.to_string())?;
    GetPlaylistEntriesPageDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistEntriesPageDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlayPlaylistEntryDto::export_all_to(path).map_err(|error| error.to_string())?;
    ImportPlaylistFromSourceDto::export_all_to(path).map_err(|error| error.to_string())?;
    NetworkConnectionSummaryDto::export_all_to(path).map_err(|error| error.to_string())?;
    SaveNetworkConnectionDto::export_all_to(path).map_err(|error| error.to_string())?;
    BrowseNetworkConnectionDto::export_all_to(path).map_err(|error| error.to_string())?;
    NetworkBrowseEntryDto::export_all_to(path).map_err(|error| error.to_string())?;
    NetworkBrowseResultDto::export_all_to(path).map_err(|error| error.to_string())?;
    PreparePlaylistSourceOperationDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistSourceClientActionDto::export_all_to(path).map_err(|error| error.to_string())?;
    PreparePlaylistSourceOperationResultDto::export_all_to(path).map_err(|error| error.to_string())?;
    ContinuePlaylistSourceOperationDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistSourceContinuationResultDto::export_all_to(path).map_err(|error| error.to_string())?;
    DeletePlaylistDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistSnapshotDto::export_all_to(path).map_err(|error| error.to_string())?;
    CreatePlaylistEntryDto::export_all_to(path).map_err(|error| error.to_string())?;
    CreatePlaylistDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistMutationDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaylistMutationResultDto::export_all_to(path).map_err(|error| error.to_string())?;
    MediaTrackDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaybackSnapshotDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastProtocolDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastCapabilitiesDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastDeviceDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastPhaseDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastErrorCodeDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastErrorDto::export_all_to(path).map_err(|error| error.to_string())?;
    CastSnapshotDto::export_all_to(path).map_err(|error| error.to_string())?;
    ProtocolVersionDto::export_all_to(path).map_err(|error| error.to_string())?;
    PlaybackCommandDto::export_all_to(path).map_err(|error| error.to_string())?;
    CommandEnvelopeDto::export_all_to(path).map_err(|error| error.to_string())?;
    CommandResultDto::export_all_to(path).map_err(|error| error.to_string())?;
    CoreErrorDto::export_all_to(path).map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CastCapabilitiesDto, CastDeviceDto, CastPhaseDto, CastProtocolDto, CoreErrorDto,
        GetPlaylistEntriesPageDto, MediaTrackDto, PlaybackCommandDto, PlaybackSnapshotDto,
        PlaylistLoopModeDto, PlaylistMutationDto,
    };

    #[test]
    fn serializes_playback_session_fields_in_camel_case() {
        let snapshot = PlaybackSnapshotDto {
            playback_session_id: Some("session-b".to_string()),
            receiver_can_next: true,
            ..PlaybackSnapshotDto::default()
        };
        let snapshot_json = serde_json::to_value(snapshot).unwrap();
        assert_eq!(snapshot_json["playbackSessionId"], "session-b");
        assert_eq!(snapshot_json["receiverCanNext"], true);

        let error = CoreErrorDto::StalePlaybackSession {
            message: "playback session has changed".to_string(),
            requested_playback_session_id: Some("session-a".to_string()),
            current_playback_session_id: Some("session-b".to_string()),
        };
        let error_json = serde_json::to_value(error).unwrap();
        assert_eq!(error_json["type"], "stalePlaybackSession");
        assert_eq!(error_json["requestedPlaybackSessionId"], "session-a");
        assert_eq!(error_json["currentPlaybackSessionId"], "session-b");
    }

    #[test]
    fn serializes_track_state_and_selection_commands_in_camel_case() {
        let snapshot = PlaybackSnapshotDto {
            tracks: vec![MediaTrackDto {
                id: 7,
                track_type: "audio".to_string(),
                title: "English".to_string(),
                selected: true,
                ..MediaTrackDto::default()
            }],
            ..PlaybackSnapshotDto::default()
        };
        let snapshot_json = serde_json::to_value(snapshot).unwrap();
        assert_eq!(snapshot_json["tracks"][0]["trackType"], "audio");
        assert_eq!(snapshot_json["tracks"][0]["selected"], true);

        let command = PlaybackCommandDto::SelectSubtitleTrack { track_id: 12 };
        let command_json = serde_json::to_value(command).unwrap();
        assert_eq!(command_json["type"], "selectSubtitleTrack");
        assert_eq!(command_json["trackId"], 12);
    }

    #[test]
    fn serializes_protocol_neutral_casting_device_fields() {
        let device = CastDeviceDto {
            id: "uuid:renderer-1".to_string(),
            protocol: CastProtocolDto::Dlna,
            name: "Living Room TV".to_string(),
            model_name: Some("Example TV".to_string()),
            address: "192.0.2.20".to_string(),
            capabilities: CastCapabilitiesDto {
                play: true,
                pause: true,
                seek: true,
                stop: true,
                volume: true,
            },
            last_seen_at: 1_234,
        };
        let json = serde_json::to_value(device).unwrap();

        assert_eq!(json["protocol"], "dlna");
        assert_eq!(json["modelName"], "Example TV");
        assert_eq!(json["lastSeenAt"], 1_234);
        assert_eq!(serde_json::to_value(CastPhaseDto::Disconnected).unwrap(), "disconnected");
    }

    #[test]
    fn serializes_playlist_mutation_revisions_and_conflicts_in_camel_case() {
        let mutation = PlaylistMutationDto::ReorderPlaylists {
            playlist_ids: vec!["favorites".to_string(), "pl-1".to_string()],
            expected_collection_revision: 9,
        };
        let mutation_json = serde_json::to_value(mutation).unwrap();
        assert_eq!(mutation_json["type"], "reorderPlaylists");
        assert_eq!(mutation_json["playlistIds"][1], "pl-1");
        assert_eq!(mutation_json["expectedCollectionRevision"], 9);

        let loop_mode = serde_json::to_value(PlaylistLoopModeDto::Shuffle).unwrap();
        assert_eq!(loop_mode, "shuffle");

        let error = CoreErrorDto::PlaylistVersionConflict {
            message: "playlist changed".to_string(),
            entity_type: "playlist".to_string(),
            entity_id: Some("pl-1".to_string()),
            expected_revision: 4,
            current_revision: 5,
        };
        let error_json = serde_json::to_value(error).unwrap();
        assert_eq!(error_json["type"], "playlistVersionConflict");
        assert_eq!(error_json["entityType"], "playlist");
        assert_eq!(error_json["expectedRevision"], 4);
        assert_eq!(error_json["currentRevision"], 5);
    }

    #[test]
    fn serializes_bounded_playlist_entry_page_requests_in_camel_case() {
        let request = GetPlaylistEntriesPageDto {
            playlist_id: "pl-1".to_string(),
            offset: 20,
            limit: 50,
        };
        let json = serde_json::to_value(request).expect("serialize entry-page request");
        assert_eq!(json["playlistId"], "pl-1");
        assert_eq!(json["offset"], 20);
        assert_eq!(json["limit"], 50);
    }
}
